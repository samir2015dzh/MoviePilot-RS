//! 内置插件“TMDB 剧集组刮削”（工单 #103，原插件 `EpisodeGroupMeta` 3.2.5）。
//!
//! 整理完成一部剧后，按 TMDB 剧集组改写 Emby 里各集的标题、简介、评分与分集图。标识、配置键与数据（`tmdb:<编号>`，内容是
//! `episode_groups` 与 `mediainfo_dict`）和原插件相同，切换后接着用，也能退回 Python 版；数据里多出的 `image_state`、
//! `selected_group` 原插件会忽略。只支持 Emby，媒体目录只支持本地存储；旧配置里的别的取值能读，不会让插件加载失败。
//!
//! # 流程
//!
//! 1. `TransferComplete`（只看有 TMDB 身份的电视剧、白名单里的剧名）：查剧集组，写入待处理数据。
//! 2. 自动模式：同一部剧等 `delay` 秒没有新的入库、或从第一次入库算起到 `debounce_max` 分钟，就执行一次；执行中又有入库的，
//!    完成后再等一轮补跑一次。手动模式只提醒，由用户在数据页选剧集组。
//! 3. 每个连着的 Emby：找剧、取分集列表、取剧集组内容、决定写什么，再逐集“现取条目、改写、换图”。
//!
//! # 写入条件
//!
//! 会改所有者 Emby 里的数据，下面全部满足才写，拿不准就不写并记日志。“对拍”指 `tests/contract.rs` 的场景，其余是测试函数名。
//!
//! ## 改写条目
//!
//! | 条件 | 不满足时 | 测试 |
//! | --- | --- | --- |
//! | 插件启用；是电视剧、有 TMDB 身份、在白名单里 | 整部不写 | 对拍“没有启用”“电影”“没有 TMDB 身份”“不在白名单里”，反面“在白名单里”；`incomplete_input_does_nothing` |
//! | Emby 已连接 | 跳过这个 Emby | 对拍“没有连接的 Emby” |
//! | 搜索与查询条目都成功 | 这个 Emby 上整部不写 | 对拍“找剧：搜索失败”“找剧：条目查询失败” |
//! | 条目的 TMDB 编号一致（标题不同也算） | 不是这部剧 | 对拍“找剧：编号不一致”“找剧：编号一致但标题不同”“找剧：两部同名……” |
//! | 条目没有 TMDB 编号时：标题与年份都一致、只有一个、搜索结果取全 | 整部不写 | 对拍“找剧：没有编号……”“找剧：两部同名，都没有编号”；`anything_unsure_leaves_the_series_alone` |
//! | 分集列表有总数、而且取全 | 整部不写 | 对拍“分集列表没有取全”“分集列表查询失败”；`anything_unsure_leaves_the_series_alone` |
//! | 要用的剧集组都取到（自动匹配要比较全部剧集组） | 整部不写 | 对拍“自动：一个剧集组查询失败” |
//! | 集号对得上，规则见下 | 这一季或这一集不写 | 对拍“自动：……”“手动：……”；`plan` 的单元测试 |
//! | 现取的条目是分集，`LockedFields` 是列表 | 跳过这一集 | `unexpected_items_are_skipped` |
//! | 没有锁定，或打开了“锁定的剧集也刮削” | 不改写 | 对拍“锁定……”“只锁定……”“手动：全部锁定” |
//! | 标题、简介不是空的（逐项判断） | 空的那一项不写、也不锁定；都空则不写 | 对拍“简介是空的”“标题与简介是空的”；`empty_texts_never_clear_what_is_there` |
//! | 标题、简介、季集号或锁定状态有变化（不看空白的差别） | 不写 | 对拍“重复入库”“手动：重复执行”；`unchanged_content_is_not_written_again` |
//! | 插件没有在停止 | 后面的都不写 | `stopping_ends_before_the_next_episode` |
//!
//! ## 换分集图
//!
//! | 条件 | 不满足时 | 测试 |
//! | --- | --- | --- |
//! | 剧集组里这一集有图，路径是单个文件名 | 不下载 | 对拍“没有评分与图片”；`odd_picture_addresses_are_never_requested` |
//! | 需要改写条目时，改写已经成功 | 不传图 | 对拍“一集写入失败” |
//! | 条目没有图；或这一次改写了内容而且上次传的不是同一张；或上次没有传完、图也没有换过 | 保留现在的图 | 对拍“重复入库：所有者换过图”“锁定且有图”“锁定但没有图”；`existing_images_are_kept_unless_the_episode_changed`、`the_next_run_continues_where_the_last_one_failed`、`an_unfinished_upload_does_not_replace_a_new_picture` |
//! | 从设置里的 TMDB 图片域名下载，不跟随重定向，不超过 20 MB，内容确实是 JPEG、PNG 或 WebP（转成 PNG） | 不传图 | `only_real_pictures_are_used` |
//!
//! ## 图片写进媒体目录（“优先写入媒体目录”“只写入媒体目录”）
//!
//! 除上一张表以外还要满足：
//!
//! | 条件 | 测试（正反都在里面） |
//! | --- | --- |
//! | 存储是本地的 | `pictures_go_next_to_a_visible_video_only` |
//! | 路径按整段换算（最长的一条映射），换算后是绝对路径、没有 `.` 与 `..` | 同上；对拍“目录：映射按整段匹配”“目录：映射里有上级目录”；`local` 的单元测试 |
//! | 看得见这个视频，后缀是设置里的媒体后缀；目录由视频得到，从不新建 | 同上；对拍“目录：……看不见视频” |
//! | 解开符号链接后，目录还在映射的目录里 | `links_do_not_lead_out_of_the_mapped_folder` |
//! | 没有同名图片，或打开了“覆盖已有分集图”而且格式相同 | 同上；对拍“目录：已有同名图”“目录：覆盖同名图” |
//!
//! 先写临时文件，再由本地存储用“临时文件加改名”放进去。写不成时，“优先”改为写 Emby，“只写”不写。
//!
//! # 对应规则
//!
//! 季按剧集组的 `order` 对应，集按集号对应，从不按排序位置：
//!
//! - 自动：库里这一季的集号从 0 或 1 开始、中间不缺、集数与剧集组相等。几个剧集组都对得上而分集不同的，不写。
//! - 手动：缺的集跳过，其余不错位，剧集组里没有的集不动。库里没有第 0 集时从 1 数；有第 0 集时，集号齐全则从 0 数，
//!   最后一集正好是剧集组的集数则把第 0 集当作另外的特别篇，再对不上就不写。
//! - 库里的季集号以文件名为准，没有时用 Emby 记录的，与原插件相同；几集在一个文件里的只占位、不写。
//! - 剧集组里季号重复、分集次序对不上、同一集分在两季的，不写。
//! - 手动选过的剧集组记在数据里，以后入库自动匹配时只用它。
//!
//! # 锁定且已有图的单集
//!
//! 不动它的图：条目锁定说明所有者或本插件已经定下内容，图也多半是定下的，换掉就找不回来。没有图的仍然补上，与原插件相同。
//!
//! 刮削成功的单集会被锁定（原插件也是），所以换一个剧集组重新刮削要先打开“锁定的剧集也刮削”；没有打开时手动执行报告失败，
//! 日志里写明原因。
//!
//! # 中途失败与重复执行
//!
//! 单集失败只跳过这一集；一个 Emby 连续三集失败就不再继续，别的 Emby 照常；图片连续三次下载失败后这一次不再下载。写之前先记下
//! 要传哪张图，传完再记一次；每集都现取现比，所以再执行一次只做没做完的，已经写好的不会重写，重复投递的事件也一样。
//!
//! 停用与停机时，在途的刮削做完手上的一步就停，等着的去抖任务取消；改配置时等着的取消，已经在执行的按原配置做完。被取消的写进日志，
//! 待处理数据还在，补法是在数据页选剧集组，或在主程序里重新整理其中任意一集。TMDB 查询失败、没有写成待处理数据的，也用重新整理来补。
//!
//! # 提交给 Emby 的内容
//!
//! 现取的整个条目改了几项之后原样带回，只去掉 `UserData`、`MediaSources`、`MediaStreams`、`Chapters`（观看记录与媒体流，不是条目的
//! 元数据）。原插件只挑一部分字段，丢掉的里面 Emby 编辑接口会写回数据库、因此可能被清空的有 `EndDate`、`ProductionLocations`、
//! `AirsBeforeSeasonNumber`、`AirsAfterSeasonNumber`、`AirsBeforeEpisodeNumber`、`IndexNumberEnd`。这份名单来自字段含义与公开的
//! 旧版代码，没有在真实的 Emby 上确认过。
//!
//! # 与原插件有意不同
//!
//! 上面各条里，按集号对应、空的不写、找剧的条件、整个条目带回、没有变化不写、锁定且有图的不动、列表不全不写、目录的检查，都是修正。
//! 另外：
//!
//! - 两个接口要超级管理员，原插件只要登录。
//! - `start_rt` 在后台执行，最多等一小会儿；没有做完就先应答，结果看系统消息。同一部剧正在刮削时拒绝，不排队。
//! - 手动执行有一集失败、或者全部因为锁定没有写，就报告失败；原插件写成一集就报告成功。没有这个剧集组时直接拒绝。
//! - 自动执行没有写入任何内容时不通知。
//! - 图片按真实类型上传（原插件一律写 `image/png`），下载走设置里的代理。
//! - 季集号写成数字，原插件写成文字。
//! - 搜索取 50 条（原插件 10 条），带上 `ProviderIds`，标题作为参数转义。
//! - 表单里“落盘存储标识”的说明改为只支持 `local`。
//!
//! 照搬的原有行为：评分变了不单独写；TMDB 没有译名时的“第 5 集”一类占位标题照样写入；事件里查询剧集组失败不重试；手动模式的
//! 提醒记录在改配置或重启后重新开始。

mod config;
mod debounce;
mod form;
pub mod host;
mod image;
mod item;
mod local;
mod page;
mod plan;
mod record;
mod scrape;
mod series;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mp_downloader::pyfmt::py_str;
use mp_message::Message;
use mp_message::message::MTYPE_MANUAL;
use mp_meta::MediaType;
use mp_plugin::{
    Api, ApiAuth, ApiReply, ApiRequest, Form, Manifest, Plugin, PluginContext, PluginResult,
    Registration, Subscription,
};
use mp_runtime::event::{BoxFuture, Event, EventType};
use mp_scrape::ScrapeStorage;
use serde_json::{Map, Value, json};
use tokio::sync::{OwnedMutexGuard, oneshot};
use tokio::time::Instant;
use tracing::{error, info, warn};

pub use config::{Config, ImageMode};
pub use form::form;
pub use page::page;

use debounce::{Debounce, Due};
use host::{EpisodeGroups, HostSettings, MediaServers};
use record::{CHOSEN, GROUPS, MEDIA, Media};
use scrape::{Report, Scraper};

/// 登记信息，照抄原插件。
pub static MANIFEST: Manifest = Manifest {
    desc: "从TMDB剧集组刮削季集的实际顺序。",
    icon: "Element_A.png",
    author: "叮叮当",
    author_url: "https://github.com/cikezhu",
    order: 29,
    auth_level: 1,
    has_page: true,
    events: &[Subscription {
        event: EventType::TransferComplete,
        method: "scrap_rt",
    }],
    apis: &[
        Api {
            path: DELETE,
            auth: ApiAuth::Superuser,
        },
        Api {
            path: START,
            auth: ApiAuth::Superuser,
        },
    ],
    ..Manifest::new("EpisodeGroupMeta", "TMDB剧集组刮削", "3.2.5")
};

const DELETE: &str = "/delete_media_database";
const START: &str = "/start_rt";
/// 系统消息的标题。
const ALERT_TITLE: &str = "剧集组刮削";
const DONE: &str = "刮削剧集组, 执行成功!";
const AUTOMATIC: &str = "【已自动匹配的剧集组】";
const BUSY: &str = "正在刮削中，请稍等!";

/// 插件的业务依赖。
#[derive(Clone)]
pub struct Deps {
    /// TMDB 剧集组。
    pub groups: Arc<dyn EpisodeGroups>,
    /// 媒体服务器。
    pub servers: Arc<dyn MediaServers>,
    /// 媒体目录所在的存储；登记插件时可能还没有就绪，用到时才取。
    pub storage: Arc<dyn Fn() -> Arc<dyn ScrapeStorage> + Send + Sync>,
    /// 主程序设置，用到时才读，改了就生效。
    pub settings: Arc<dyn Fn() -> HostSettings + Send + Sync>,
    /// 图片先写到这个目录再移过去。
    pub temp_dir: PathBuf,
    /// 手动执行时接口最多等多久；还没有做完就先应答，结果看系统消息。
    pub reply_within: Duration,
}

impl std::fmt::Debug for Deps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Deps")
    }
}

/// 各次构造的插件对象共用的依赖与锁。
struct Shared {
    groups: Arc<dyn EpisodeGroups>,
    servers: Arc<dyn MediaServers>,
    storage: Arc<dyn Fn() -> Arc<dyn ScrapeStorage> + Send + Sync>,
    settings: Arc<dyn Fn() -> HostSettings + Send + Sync>,
    temp_dir: PathBuf,
    reply_within: Duration,
    /// 各部剧的锁：同一部剧同时只有一个在刮削，改了配置也一样。
    running: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// 改写一条数据要先读再写，期间不能有别人写。
    records: tokio::sync::Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// 一部剧的锁；没有人用的顺便清掉。
    fn running(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut running = lock(&self.running);
        running.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(running.entry(key.to_owned()).or_default())
    }

    /// 改写一部剧的数据；已经删掉的不重建。
    async fn edit_record(
        &self,
        ctx: &PluginContext,
        media: &Media,
        edit: impl FnOnce(&mut Map<String, Value>) + Send,
    ) -> PluginResult<()> {
        let _guard = self.records.lock().await;
        let key = media.key();
        let saved = ctx.data(&key).await?;
        let Some(mut saved) = saved.as_ref().and_then(record::decode) else {
            return Ok(());
        };
        edit(&mut saved);
        ctx.save_data(&key, &saved.into()).await
    }
}

/// 登记本插件。
#[must_use]
pub fn registration(deps: Deps) -> Registration {
    let shared = Arc::new(Shared {
        groups: deps.groups,
        servers: deps.servers,
        storage: deps.storage,
        settings: deps.settings,
        temp_dir: deps.temp_dir,
        reply_within: deps.reply_within,
        running: Mutex::default(),
        records: tokio::sync::Mutex::default(),
    });
    Registration::new(&MANIFEST, move |ctx, config| {
        create(Arc::clone(&shared), ctx, config)
    })
}

/// 一部待刮削的剧。
#[derive(Clone)]
struct Task {
    media: Media,
    groups: Vec<Value>,
}

struct EpisodeGroupMeta(Arc<Inner>);

struct Inner {
    shared: Arc<Shared>,
    ctx: PluginContext,
    config: Arc<Config>,
    /// 等着执行的剧；改配置后重新开始，与原插件相同。
    debounce: Mutex<Debounce<Task>>,
    /// 手动模式下提醒过的剧集组。
    notified: Mutex<HashMap<String, String>>,
    /// 插件日志的归属。
    span: tracing::Span,
}

/// 按配置构造（Python `init_plugin`）。
async fn create(
    shared: Arc<Shared>,
    ctx: PluginContext,
    saved: Map<String, Value>,
) -> PluginResult<Arc<dyn Plugin>> {
    let config = Config::from_map(&saved);
    if let Err(cause) = migrate(&shared, &ctx).await {
        warn!("迁移待处理媒体身份失败：{cause}");
    }
    let debounce = Debounce::new(config.delay, config.max_wait);
    let inner = Inner {
        shared,
        ctx,
        config: Arc::new(config),
        debounce: Mutex::new(debounce),
        notified: Mutex::default(),
        span: tracing::Span::current(),
    };
    Ok(Arc::new(EpisodeGroupMeta(Arc::new(inner))))
}

/// 旧数据换成统一的媒体身份；新键已有数据时只删掉旧的。
async fn migrate(shared: &Shared, ctx: &PluginContext) -> PluginResult<()> {
    let _guard = shared.records.lock().await;
    let records = ctx.all_data().await?;
    for (key, value) in &records {
        let Some((new_key, value)) = record::migrate(key, value) else {
            continue;
        };
        if new_key == *key || !records.contains_key(&new_key) {
            ctx.save_data(&new_key, &value).await?;
        }
        if new_key != *key {
            ctx.delete_data(key).await?;
        }
    }
    Ok(())
}

/// 还没有执行完就中断（出错、停用）时丢掉状态，后面的入库才能重新开始。
struct Running<'a> {
    inner: &'a Inner,
    key: &'a str,
    finished: bool,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if !self.finished {
            lock(&self.inner.debounce).discard(self.key);
        }
    }
}

impl Inner {
    fn scraper(&self) -> Scraper {
        Scraper {
            shared: Arc::clone(&self.shared),
            ctx: self.ctx.clone(),
            config: Arc::clone(&self.config),
        }
    }

    async fn notify(&self, title: &str, task: &Task, more: &str) {
        if !self.config.notify {
            return;
        }
        let year = Some(task.media.year.as_str()).filter(|year| !year.is_empty());
        let text = format!(
            "媒体名称：{}\n发行年份: {}\n剧集组数: {}{more}",
            task.media.title,
            year.unwrap_or("None"),
            task.groups.len()
        );
        let message = Message {
            mtype: Some(MTYPE_MANUAL.into()),
            title: Some(title.into()),
            text: Some(text),
            ..Message::default()
        };
        self.ctx.notify(message).await;
    }

    /// 整理完成（Python `scrap_rt`）：记下剧集组，自动模式等入库告一段落再刮削。重复投递只是多等一会儿。
    async fn transferred(self: &Arc<Self>, event: &Value) {
        let fields = event.get("mediainfo").and_then(Value::as_object);
        let meta = event.get("meta").is_some_and(|meta| !meta.is_null());
        let Some(fields) = fields.filter(|_| meta) else {
            return;
        };
        let title = Media::new("", fields).title;
        let kind = fields.get("type").and_then(Value::as_str);
        if kind.and_then(MediaType::from_zh) != Some(MediaType::Tv) {
            warn!("{title} 非TV类型, 无需处理");
            return;
        }
        let Some(id) = record::tmdb_id(fields) else {
            warn!("{title} 没有有效的 TMDB 媒体身份, 无需处理");
            return;
        };
        if !self.config.allowlist.is_empty() && !self.config.allowlist.contains(&title) {
            warn!("{title} 不在白名单, 无需处理");
            return;
        }
        let Ok(number) = id.parse() else {
            error!("{title} 的 TMDB 编号不是数字");
            return;
        };
        let groups = match self.shared.groups.groups(number).await {
            Ok(groups) if groups.is_empty() => {
                warn!("{title} 没有剧集组, 无需处理");
                return;
            }
            Ok(groups) => groups,
            Err(reason) => {
                error!("{title} 查询剧集组失败：{reason}");
                return;
            }
        };
        let media = Media::new(&id, fields);
        info!("{} 剧集组数量: {}", media.name(), groups.len());
        let task = Task { media, groups };
        if let Err(cause) = self.save(&task, fields).await {
            error!("{title} 写入待处理数据失败：{cause}");
            return;
        }
        info!("写入待处理数据 - ok");
        if !self.config.autorun {
            warn!("{title} 未勾选自动刮削, 无需处理");
            if self.config.notify && self.is_new(&task) {
                self.notify("【待手动处理的剧集组】", &task, "").await;
            }
            return;
        }
        let key = task.media.key();
        if self.config.delay.is_zero() {
            let report = self.scrape(&key, &task).await;
            if report.written > 0 {
                self.notify(AUTOMATIC, &task, "").await;
            }
            return;
        }
        let added = lock(&self.debounce).submit(&key, task, Instant::now());
        if added {
            warn!(
                "{title} 将在 {} 秒后开始处理..",
                self.config.delay.as_secs()
            );
            self.schedule(&key, self.config.delay);
        } else {
            info!("{title} 的新事件已合并到待处理任务，执行时间顺延");
        }
    }

    /// 写入待处理数据；分集图的记录与手动选过的剧集组接着用。
    async fn save(&self, task: &Task, fields: &Map<String, Value>) -> PluginResult<()> {
        let _guard = self.shared.records.lock().await;
        let key = task.media.key();
        let old = self.ctx.data(&key).await?;
        let mut saved = old.as_ref().and_then(record::decode).unwrap_or_default();
        saved.insert(GROUPS.into(), task.groups.clone().into());
        let fields = record::sanitize(fields, &task.media.id);
        saved.insert(MEDIA.into(), fields.into());
        self.ctx.save_data(&key, &saved.into()).await
    }

    /// 手动模式下，同一部剧的剧集组没有变化时只提醒一次。
    fn is_new(&self, task: &Task) -> bool {
        let ids: Vec<String> = task
            .groups
            .iter()
            .filter_map(Value::as_object)
            .map(|group| py_str(group.get("id").unwrap_or(&Value::Null)))
            .collect();
        let ids = ids.join(",");
        let mut notified = lock(&self.notified);
        if notified.get(&task.media.id) == Some(&ids) {
            info!("待处理提醒已发送, 跳过重复提醒: {}", task.media.id);
            return false;
        }
        notified.insert(task.media.id.clone(), ids);
        true
    }

    /// 安排一次查看；改配置、停用或停机后不再执行。
    fn schedule(self: &Arc<Self>, key: &str, wait: Duration) {
        let (inner, key) = (Arc::clone(self), key.to_owned());
        self.ctx
            .later(&format!("自动刮削 {key}"), wait, async move {
                inner.automatic(&key).await;
                Ok(())
            });
    }

    /// 等够了就刮削（Python `__debounce_worker`）。
    async fn automatic(self: &Arc<Self>, key: &str) {
        let due = lock(&self.debounce).due(key, Instant::now());
        let task = match due {
            Due::Run(task) => task,
            Due::Wait(wait) => return self.schedule(key, wait),
            Due::Nothing => return,
        };
        let mut running = Running {
            inner: self,
            key,
            finished: false,
        };
        let report = self.scrape(key, &task).await;
        let again = lock(&self.debounce).finish(key, Instant::now());
        running.finished = true;
        drop(running);
        if again {
            // 等最后一轮再通知，一批入库只提示一次。
            self.schedule(key, self.config.delay);
        } else if report.written > 0 {
            self.notify(AUTOMATIC, &task, "").await;
        }
    }

    /// 自动匹配并刮削；同一部剧正在刮削时等它做完。
    async fn scrape(&self, key: &str, task: &Task) -> Report {
        let _turn = self.shared.running(key).lock_owned().await;
        self.scraper().run(&task.media, &task.groups, None).await
    }

    /// 手动刮削的准备：参数、数据与锁；不能执行时返回应答。
    async fn prepare(
        &self,
        id: &str,
        group: &str,
    ) -> Result<(Task, OwnedMutexGuard<()>), &'static str> {
        let key = record::media_key(id);
        let saved = self.ctx.data(&key).await.map_err(|cause| {
            error!("读取待处理数据失败：{cause}");
            "读取待处理数据失败，请查看插件日志"
        })?;
        let saved = saved.ok_or("未找到待处理数据")?;
        let saved = record::decode(&saved).ok_or("解析媒体信息失败")?;
        let fields = saved.get(MEDIA).and_then(Value::as_object);
        let groups = saved.get(GROUPS).and_then(Value::as_array);
        let (Some(fields), Some(groups)) = (fields, groups) else {
            return Err("解析媒体信息失败");
        };
        let known = groups
            .iter()
            .any(|known| record::group_id(known).as_deref() == Some(group));
        if !known {
            return Err("待处理数据里没有这个剧集组，请刷新页面后再试");
        }
        let turn = self.shared.running(&key).try_lock_owned();
        let turn = turn.map_err(|_| BUSY)?;
        let task = Task {
            media: Media::new(id, fields),
            groups: groups.clone(),
        };
        Ok((task, turn))
    }

    /// 按用户选的剧集组刮削，结果发系统消息与通知（Python `go_start_rt`）。
    async fn manual(&self, task: &Task, group: &str) -> Report {
        self.ctx.alert(ALERT_TITLE, BUSY);
        let media = &task.media;
        let report = self.scraper().run(media, &task.groups, Some(group)).await;
        if report.written + report.unchanged > 0 {
            let chosen = json!(group);
            let saved = self
                .shared
                .edit_record(&self.ctx, media, |saved| {
                    saved.insert(CHOSEN.into(), chosen);
                })
                .await;
            if let Err(cause) = saved {
                error!("保存选择的剧集组失败：{cause}");
            }
        }
        if report.is_success() {
            info!("{DONE}");
            self.ctx.alert(ALERT_TITLE, DONE);
            lock(&self.notified).remove(&media.id);
            self.notify("【剧集组处理结果: 成功】", task, "").await;
        } else {
            error!("执行失败, 请查看插件日志！");
            self.ctx.alert(ALERT_TITLE, "执行失败, 请查看插件日志！");
            let more = "\n注意: 失败原因请查看日志..";
            self.notify("【剧集组处理结果: 失败】", task, more).await;
        }
        report
    }

    async fn start(self: &Arc<Self>, id: &str, group: &str) -> ApiReply {
        let (task, turn) = match self.prepare(id, group).await {
            Ok(ready) => ready,
            Err(reason) => return ApiReply::fail(reason),
        };
        info!("开始刮削: {}", task.media.name());
        let (done, finished) = oneshot::channel();
        let (inner, group) = (Arc::clone(self), group.to_owned());
        let name = format!("手动刮削 {}", task.media.key());
        // 放到后台：请求断开或等不及都不影响它做完。
        self.ctx.later(&name, Duration::ZERO, async move {
            let report = inner.manual(&task, &group).await;
            drop(turn);
            let _ = done.send(report);
            Ok(())
        });
        match tokio::time::timeout(self.shared.reply_within, finished).await {
            Ok(Ok(report)) if report.is_success() => ApiReply::ok(DONE),
            Ok(_) => ApiReply::fail("执行失败, 请查看插件日志"),
            Err(_) => ApiReply::ok("已在后台刮削，完成后会有系统消息"),
        }
    }

    async fn delete(&self, id: &str) -> PluginResult<ApiReply> {
        let _guard = self.shared.records.lock().await;
        self.ctx.delete_data(&record::media_key(id)).await?;
        lock(&self.notified).remove(id);
        Ok(ApiReply::ok("删除成功"))
    }
}

impl Plugin for EpisodeGroupMeta {
    fn enabled(&self) -> bool {
        self.0.config.enabled
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        Box::pin(async { Ok(form()) })
    }

    fn page(&self) -> BoxFuture<'_, PluginResult<Vec<Value>>> {
        Box::pin(async {
            let records = self.0.ctx.all_data().await?;
            Ok(page(records.iter()))
        })
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            // 失败只记日志，与原插件相同；重新整理任意一集会再来一次。
            self.0.transferred(&event.event_data).await;
            Ok(())
        })
    }

    fn call_api<'a>(&'a self, request: &'a ApiRequest) -> BoxFuture<'a, PluginResult<ApiReply>> {
        Box::pin(async {
            let Some(source) = request.get("media_source") else {
                return Ok(ApiReply::Missing("media_source"));
            };
            let Some(id) = request.get("media_id") else {
                return Ok(ApiReply::Missing("media_id"));
            };
            let id = record::requested_id(source, id);
            if request.path == DELETE {
                return match id {
                    Some(id) => self.0.delete(&id).await,
                    None => Ok(ApiReply::fail("缺少有效的 TMDB 媒体身份")),
                };
            }
            let Some(group) = request.get("group_id") else {
                return Ok(ApiReply::Missing("group_id"));
            };
            match id.filter(|_| !group.is_empty()) {
                Some(id) => Ok(self.0.start(&id, group).await),
                None => Ok(ApiReply::fail("缺少重要参数")),
            }
        })
    }
}

/// 停用、停机或换上新配置时，等着的不再执行，说明是哪些、怎么补。
impl Drop for EpisodeGroupMeta {
    fn drop(&mut self) {
        let debounce = lock(&self.0.debounce);
        let names: Vec<String> = debounce.waiting().map(|task| task.media.name()).collect();
        if names.is_empty() {
            return;
        }
        self.0.span.in_scope(|| {
            warn!(
                "还有 {} 部剧等着刮削，不再执行，请到数据页手动选择剧集组，或重新整理其中一集：{}",
                names.len(),
                names.join("、")
            );
        });
    }
}
