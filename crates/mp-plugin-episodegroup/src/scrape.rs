//! 刮削一部剧：逐个 Emby 找到这部剧，按剧集组改写分集的标题与简介，再换上分集图。

use std::collections::HashMap;
use std::sync::Arc;

use mp_downloader::pyfmt::py_str;
use mp_mediaserver::emby::Emby;
use mp_plugin::{PluginContext, PluginResult};
use serde_json::{Map, Value, json};
use tracing::{error, info, warn};

use crate::Shared;
use crate::config::{Config, ImageMode};
use crate::host::HostSettings;
use crate::image::{self, Image, Placed};
use crate::plan::{Assignment, Group, plan};
use crate::record::{self, Media};
use crate::{item, local, series};

/// 一个 Emby 连续失败这么多次就不再继续，多半是连不上了。
const MAX_FAILURES: u32 = 3;

/// 一次刮削的结果，按条目计。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// 写了标题、简介或图片。
    pub written: usize,
    /// 已经是要写的内容。
    pub unchanged: usize,
    /// 锁定了，内容与剧集组的不同。
    pub locked: usize,
    /// 没有写成，或者没有查到。
    pub failed: usize,
}

impl Report {
    /// 手动执行是否成功：没有失败的，而且至少有一集现在就是剧集组的内容。
    #[must_use]
    pub fn is_success(self) -> bool {
        self.failed == 0 && self.written + self.unchanged > 0
    }
}

/// 一次刮削的材料。
pub struct Scraper {
    pub shared: Arc<Shared>,
    pub ctx: PluginContext,
    pub config: Arc<Config>,
}

/// 一个条目的处理结果。
enum Done {
    Written,
    Unchanged,
    Locked,
}

/// 一集没有写成的原因。
enum Fault {
    /// Emby 没有应答或拒绝。
    Emby(String),
    /// 图片下载不到。
    Download(String),
    /// 只与这一集有关。
    Other(String),
}

impl Fault {
    fn reason(&self) -> &str {
        match self {
            Self::Emby(reason) | Self::Download(reason) | Self::Other(reason) => reason,
        }
    }
}

/// 连续失败了多少集，按原因分开数。
#[derive(Default)]
struct Streak {
    emby: u32,
    download: u32,
}

impl Streak {
    fn count(&mut self, fault: &Fault) {
        match fault {
            Fault::Emby(_) => self.emby += 1,
            Fault::Download(_) => {
                self.emby = 0;
                self.download += 1;
            }
            Fault::Other(_) => self.emby = 0,
        }
    }
}

/// 从 TMDB 取来的各个剧集组，取一次给全部 Emby 用。
type Fetched = Option<Result<Vec<Group>, String>>;

/// 一个 Emby 上要处理的条目共用的材料。
struct Server<'a> {
    name: &'a str,
    emby: &'a Emby,
    media: &'a Media,
    settings: &'a HostSettings,
}

impl Scraper {
    /// 刮削一部剧。`chosen` 是用户指定的剧集组；为空时在 `groups` 里自动匹配。调用方要先拿到这部剧的锁。
    pub async fn run(&self, media: &Media, groups: &[Value], chosen: Option<&str>) -> Report {
        let mut report = Report::default();
        let name = media.name();
        let servers = self.servers();
        if servers.is_empty() {
            warn!("{name} 无可用的媒体服务器");
            report.failed += 1;
            return report;
        }
        let settings = (self.shared.settings)();
        let mut fetched: Fetched = None;
        for (server, emby) in &servers {
            if self.ctx.is_stopping() {
                break;
            }
            let server = Server {
                name: server,
                emby,
                media,
                settings: &settings,
            };
            info!("正在查询媒体服务器: (emby){}", server.name);
            if let Err(reason) = self
                .scrape(&server, groups, chosen, &mut fetched, &mut report)
                .await
            {
                error!("{name} 在 (emby){} 没有处理：{reason}", server.name);
                report.failed += 1;
            }
        }
        info!(
            "{name} 已经运行完毕了..写入 {}，没有变化 {}，锁定 {}，失败 {}",
            report.written, report.unchanged, report.locked, report.failed
        );
        report
    }

    /// 已连接的 Emby（Python `service_infos`）。
    fn servers(&self) -> Vec<(String, Arc<Emby>)> {
        let mut servers = self.shared.servers.instances();
        if servers.is_empty() {
            warn!("获取媒体服务器实例失败，请检查配置");
            return servers;
        }
        servers.retain(|(name, emby)| {
            if emby.is_inactive() {
                warn!("媒体服务器 {name} 未连接，请检查配置");
            }
            !emby.is_inactive()
        });
        if servers.is_empty() {
            warn!("没有已连接的媒体服务器，请检查配置");
        }
        servers
    }

    /// 处理一个 Emby；出错时这个 Emby 上还没有写任何东西。
    async fn scrape(
        &self,
        server: &Server<'_>,
        groups: &[Value],
        chosen: Option<&str>,
        fetched: &mut Fetched,
        report: &mut Report,
    ) -> Result<(), String> {
        let name = server.media.name();
        let found = series::find(server.emby, server.media).await?;
        if found.is_empty() {
            warn!("{name} 在 (emby){} 媒体服务器中不存在", server.name);
            return Ok(());
        }
        let mut libraries = Vec::new();
        for id in &found {
            let library = series::episodes(server.emby, id).await?;
            if library.is_empty() {
                warn!("{name} 在 (emby){} 媒体服务器中没有数据", server.name);
            } else if !libraries.contains(&library) {
                libraries.push(library);
            }
        }
        if libraries.is_empty() {
            return Ok(());
        }
        if fetched.is_none() {
            *fetched = Some(self.fetch(server.media, groups, chosen).await);
        }
        let groups = match fetched {
            Some(Ok(groups)) => groups,
            Some(Err(reason)) => return Err(reason.clone()),
            None => return Ok(()),
        };
        let mut writes = Vec::new();
        for library in &libraries {
            let plan = plan(library, groups, chosen.is_some());
            for note in &plan.notes {
                info!("{name}：{note}");
            }
            writes.extend(plan.writes);
        }
        if writes.is_empty() {
            info!("{name} 没有对得上的分集");
            return Ok(());
        }
        self.write(server, &writes, report).await;
        Ok(())
    }

    /// 取剧集组的内容。自动匹配要比较全部剧集组，有一个取不到就不能确定，整部剧不写。
    async fn fetch(
        &self,
        media: &Media,
        groups: &[Value],
        chosen: Option<&str>,
    ) -> Result<Vec<Group>, String> {
        let mut wanted = chosen.map(str::to_owned);
        if wanted.is_none() {
            // 手动选过的，以后只用它，免得又被别的剧集组盖掉。
            let saved = self.ctx.data(&media.key()).await;
            let saved = saved.map_err(|error| format!("读取待处理数据失败：{error}"))?;
            wanted = saved
                .as_ref()
                .and_then(record::decode)
                .and_then(|saved| saved.get(record::CHOSEN)?.as_str().map(str::to_owned));
            wanted = wanted.filter(|id| {
                groups
                    .iter()
                    .any(|group| record::group_id(group).as_ref() == Some(id))
            });
        }
        let mut found = Vec::new();
        for group in groups {
            let Some(id) = record::group_id(group) else {
                continue;
            };
            if wanted.as_ref().is_some_and(|wanted| *wanted != id) {
                continue;
            }
            let title = group.get("name").map(py_str).unwrap_or_default();
            info!("正在匹配剧集组: {title}, {id}");
            let seasons = self.shared.groups.seasons(&id).await;
            let seasons = seasons.map_err(|error| format!("查询剧集组 {title} 失败：{error}"))?;
            found.push(Group::new(&title, &seasons));
        }
        Ok(found)
    }

    /// 逐集写入。单集失败只跳过它，Emby 连续失败时停下；写过的下次不会重复写，再执行一次就能接着做完。
    async fn write(&self, server: &Server<'_>, writes: &[Assignment], report: &mut Report) {
        let mut images = match self.images(server).await {
            Ok(images) => images,
            Err(error) => {
                error!("读取待处理数据失败：{error}");
                report.failed += 1;
                return;
            }
        };
        let mut streak = Streak::default();
        for (index, wanted) in writes.iter().enumerate() {
            if self.ctx.is_stopping() {
                warn!("插件正在停止，还有 {} 集没有处理", writes.len() - index);
                break;
            }
            let place = format!(
                "itemid: {},  第 {} 季,  第 {} 集",
                wanted.item, wanted.season, wanted.number
            );
            let mut wrote = false;
            let done = self
                .episode(server, wanted, &place, &mut images, &streak, &mut wrote)
                .await;
            if wrote {
                report.written += 1;
            }
            match done {
                Ok(done) => {
                    match done {
                        Done::Written => {}
                        Done::Unchanged => report.unchanged += 1,
                        Done::Locked => report.locked += 1,
                    }
                    streak = Streak {
                        emby: 0,
                        // 没有传图的不说明图床又通了。
                        download: if wrote { 0 } else { streak.download },
                    };
                }
                Err(fault) => {
                    error!("{} - {place}", fault.reason());
                    report.failed += 1;
                    streak.count(&fault);
                }
            }
            if streak.emby >= MAX_FAILURES {
                error!(
                    "(emby){} 连续 {MAX_FAILURES} 集失败，不再继续，还有 {} 集没有处理",
                    server.name,
                    writes.len() - index - 1
                );
                break;
            }
        }
    }

    /// 处理一集：现取条目，内容有变化才改写，然后换图。改写或换图成功时 `wrote` 为真，即使后一步失败。
    async fn episode(
        &self,
        server: &Server<'_>,
        wanted: &Assignment,
        place: &str,
        images: &mut HashMap<String, Placed>,
        streak: &Streak,
        wrote: &mut bool,
    ) -> Result<Done, Fault> {
        let current = server.emby.raw_item(&wanted.item).await;
        let current = current.map_err(|error| Fault::Emby(format!("查询媒体项失败：{error}")))?;
        let new = item::rewrite(&current, wanted)
            .map_err(|reason| Fault::Other(format!("媒体项{reason}，不改写")))?;
        let locked = !self.config.ignore_lock && item::is_locked(&current);
        let moved = new.moved && !locked;
        let tag = item::image_tag(&current);
        let still = wanted
            .episode
            .still
            .as_deref()
            .filter(|still| image::wanted(still, tag, images.get(&wanted.item), moved));
        // 先记下要传图：改写之后条目就锁定了，中途停下时靠这一条接着传。
        if let Some(still) = still {
            let placed = Placed {
                still: still.to_owned(),
                pending: Some(tag.unwrap_or_default().to_owned()),
            };
            self.remember(server, &wanted.item, placed, images).await?;
        }
        if !locked && let Some(item) = &new.item {
            let sent = server.emby.update_item(&wanted.item, item).await;
            sent.map_err(|error| Fault::Emby(format!("更新Emby媒体项详情失败：{error}")))?;
            info!("已修改剧集 - {place}");
            *wrote = true;
        }
        if let Some(still) = still {
            if streak.download >= MAX_FAILURES {
                let reason = "图片连续下载失败，这一次不再下载，下次再传";
                return Err(Fault::Other(reason.to_owned()));
            }
            self.place(server, &wanted.item, &current, still).await?;
            info!("已更新分集图 - {place}");
            *wrote = true;
            let placed = Placed {
                still: still.to_owned(),
                pending: None,
            };
            self.remember(server, &wanted.item, placed, images).await?;
        }
        if *wrote {
            return Ok(Done::Written);
        }
        if locked && new.moved {
            warn!("已锁定媒体项 - {place}, 如果需要刮削请打开设置中的“锁定的剧集也刮削”选项");
            return Ok(Done::Locked);
        }
        Ok(Done::Unchanged)
    }

    /// 按配置把图写到媒体目录或 Emby（Python `apply_episode_image`）。
    async fn place(
        &self,
        server: &Server<'_>,
        id: &str,
        current: &Map<String, Value>,
        still: &str,
    ) -> Result<(), Fault> {
        let mut image: Option<Image> = None;
        if self.config.image_mode != ImageMode::Server {
            let path = current.get("Path").and_then(Value::as_str);
            match self.place_local(server, path, still, &mut image).await {
                Ok(()) => return Ok(()),
                // 下载不到时换个地方写也没有用。
                Err(fault @ Fault::Download(_)) => return Err(fault),
                Err(fault) if self.config.image_mode == ImageMode::LocalOnly => {
                    let reason = fault.reason();
                    return Err(Fault::Other(format!(
                        "分集图没有写入媒体目录，按配置不写媒体服务器：{reason}"
                    )));
                }
                Err(fault) => {
                    let reason = fault.reason();
                    warn!("分集图没有写入媒体目录，改为写入媒体服务器：{reason}");
                }
            }
        }
        let image = match image {
            Some(image) => image,
            None => Self::download(server, still).await?,
        };
        let sent = server
            .emby
            .upload_primary_image(id, image.mime(), &image.bytes);
        sent.await
            .map_err(|error| Fault::Emby(format!("更新Emby媒体项图片失败：{error}")))
    }

    async fn download(server: &Server<'_>, still: &str) -> Result<Image, Fault> {
        let image = image::download(server.settings, still).await;
        image.map_err(|reason| Fault::Download(format!("分集图{reason}")))
    }

    async fn place_local(
        &self,
        server: &Server<'_>,
        path: Option<&str>,
        still: &str,
        image: &mut Option<Image>,
    ) -> Result<(), Fault> {
        let storage = (self.shared.storage)();
        let storage = storage.as_ref();
        let extensions = &server.settings.video_extensions;
        let target = local::locate(storage, &self.config, extensions, path).await;
        let target = target.map_err(Fault::Other)?;
        if target.is_taken(self.config.overwrite) {
            info!("分集图已存在，跳过本地写入");
            return Ok(());
        }
        let image = image.insert(Self::download(server, still).await?);
        let written = target.write(storage, &self.shared.temp_dir, image).await;
        written.map_err(Fault::Other)
    }

    /// 这个 Emby 上传过的图。
    async fn images(&self, server: &Server<'_>) -> PluginResult<HashMap<String, Placed>> {
        let saved = self.ctx.data(&server.media.key()).await?;
        let saved = saved.as_ref().and_then(record::decode);
        let items = saved
            .as_ref()
            .and_then(|saved| saved.get(record::IMAGES)?.get(server.name)?.as_object());
        let items = items.into_iter().flatten();
        Ok(items
            .filter_map(|(id, value)| Some((id.clone(), Placed::from_value(value)?)))
            .collect())
    }

    /// 记下给条目传的图。这部剧的数据已被删除时只记在内存里，不重建。
    async fn remember(
        &self,
        server: &Server<'_>,
        id: &str,
        placed: Placed,
        images: &mut HashMap<String, Placed>,
    ) -> Result<(), Fault> {
        let value = placed.to_value();
        self.shared
            .edit_record(&self.ctx, server.media, |saved| {
                let images = saved.entry(record::IMAGES).or_insert_with(|| json!({}));
                if !images.is_object() {
                    *images = json!({});
                }
                if !images[server.name].is_object() {
                    images[server.name] = json!({});
                }
                images[server.name][id] = value;
            })
            .await
            .map_err(|error| Fault::Other(format!("保存分集图记录失败：{error}")))?;
        images.insert(id.to_owned(), placed);
        Ok(())
    }
}
