//! 内置插件“下载任务分类与标签”（工单 #99，原插件 `DownloadSiteTag` 3.3.1）。
//!
//! 给 qBittorrent 任务补站点标签、剧名标签与分类。标识、配置键与 `MediaTitleCacheV2` 数据和原插件相同，切换后接着用，
//! 也能退回 Python 版。
//!
//! | 触发 | 内容 | Python |
//! | --- | --- | --- |
//! | `DownloadAdded` 事件 | 给刚添加的任务打标签、设分类 | `download_added` |
//! | 定时服务 `DownloadSiteTag`、“补全”一次性任务 | 扫描全部任务，补上缺的标签与分类 | `_complemented_history` |
//! | 定时服务 `DeleteUnusedTags`（5 分钟） | 发现有任务被删除时，清理用不到的标签 | `_task_del_unused_tags` |
//!
//! # 只动哪些标签与分类
//!
//! 给同样会改标签的插件（#102 下载器助手）核对用。本插件写的标签只有两种：
//!
//! - 站点标签：`站点标签前缀 + 站点名`，站点名来自下载历史、站点资源或事件里的 `site_name`；
//! - 剧名标签：`剧名标签前缀 + 剧名`，剧名来自下载历史、按资源名识别的结果或事件里的媒体标题。
//!
//! 会改掉已有内容的只有下面三处，条件要同时满足：
//!
//! | 操作 | 条件 |
//! | --- | --- |
//! | 从任务移除一个标签（`removeTags`） | 只在补全时；对应的开关打开；配置了前缀；标签与该任务的站点名或剧名完全相同（不带前缀的旧形式）；带前缀的新标签已在任务上或刚添加成功；不是系统标签；不是本次要写的另一个标签 |
//! | 删除一个标签的定义（`deleteTags`） | 打开“自动删除未使用标签”；没有任何任务在用；等于当前前缀加已知站点名（站点资源或下载历史里的），或当前前缀加已知剧名（下载历史或识别缓存里的），且对应的开关打开；不是系统标签 |
//! | 设置分类（`setCategory`） | 打开“自动设置分类”；任务当时没有分类；类型是电影或电视剧 |
//!
//! 系统标签是设置里 `TORRENT_TAG` 的各项（默认 `MOVIEPILOT`）与“已整理”。其余标签一律当作用户或别的插件的，不移除也不删除，
//! 包括只是以站点名结尾的（如“刷流-站点名”）。查询不到任务、有任务缺标签信息或读不到站点时，不删除任何标签。
//!
//! 下载器助手默认写“站点/站点名”。它会移除同前缀、同站点的其他写法，所以两个插件给站点标签配同一个前缀时才会碰到同一批标签；
//! 前缀不同就互不影响，两边都不会移除对方的标签。
//!
//! # 分类与自动种子管理
//!
//! 任务开着自动种子管理时，改分类会让 qBittorrent 按分类的保存路径移动文件。原插件补全时只给没有分类的任务设置，但处理添加事件时
//! 不看有没有分类就覆盖。这里两处都只在没有分类时设置，补全时设置之前还会再查一次。没有分类、又开着自动管理的任务仍会设置
//! （与原插件相同，会移动文件），日志里会写明。
//!
//! # 与原插件有意不同
//!
//! 避免丢标签、误改分类：
//!
//! - 添加事件不覆盖已有分类。原插件会盖掉主程序按媒体分类设置的和用户改过的；事件还会因重复投递、续传再来一次。
//! - 清理未使用标签只删本插件写法的，原插件删掉全部未使用的标签，包括用户预先建好的和其他插件的。前缀改过、历史清掉之后，
//!   旧标签会留在下载器里，不影响使用。
//! - 换成带前缀的新标签时先加后删，加失败就不删；对应开关关着时不删。原插件先删后加，开关关着也删。
//! - 历史里的类型是“系列”“未知”时不设分类，原插件归到电视；类型不认识时原插件整个任务都不处理，这里照常打标签。
//! - TMDB 查询失败时这一次不设分类，原插件会把动漫永久归到电视。
//! - 读取下载历史失败时跳过这些任务，不当作没有历史。
//!
//! 可靠性：
//!
//! - 识别服务暂时出错时不缓存，下次再试；原插件会永久记成无法识别。确认查无此片仍然缓存。
//! - 构造时不联网：标签清理的初始编号由延迟任务读取。
//! - 固定间隔至少 1 小时或 5 分钟，原插件填 0 小时会每秒执行；cron 写错时只少这一个服务，原插件整个定时登记都会失败。
//! - Tracker 条目的层级不是数字时只跳过这一条，原插件会丢掉全部。
//! - 站点名或剧名里有逗号时，qBittorrent 会拆成几个标签；各部分都在就算已有，不再每轮重写。
//! - 历史每 200 个任务查一次；一次补全最多识别 500 个新资源名；每 100 个任务停一下；一个下载器连续 5 个任务写入失败就不再处理；
//!   同一时刻只跑一轮补全。
//!
//! 只支持 qBittorrent，原插件的 Transmission 分支去掉，配置页也只列 qBittorrent。
//!
//! 照搬的原有行为：Tracker 映射按“地址里包含关键字”匹配；任务上已有任意站点的标签时不再添加；辅种沿用同名同大小的先添加任务的
//! 剧名与类型；设置分类失败一律先新建分类再试。

mod backfill;
mod cleanup;
pub mod config;
mod form;
pub mod host;
mod schedule;
mod titles;
mod torrent;

use std::sync::Arc;
use std::time::Duration;

use mp_downloader::qbittorrent::{Qbittorrent, TextOrList};
use mp_meta::MediaType;
use mp_plugin::{
    Form, Manifest, Plugin, PluginContext, PluginResult, Registration, Service, Subscription,
};
use mp_runtime::event::{BoxFuture, Event, EventType};
use serde_json::{Map, Value};
use sqlx::PgPool;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

pub use form::form;
pub use schedule::services;

use config::{Config, DEFAULT_TRACKER_MAPPINGS};
use host::{Downloaders, HostSettings, Media, Sites};
use schedule::{BACKFILL_NAME, CLEAN_SERVICE};
use torrent::{Change, text};

/// 登记信息，照抄原插件。
pub static MANIFEST: Manifest = Manifest {
    desc: "自动给下载任务分类与打站点标签、剧集名称标签",
    icon: "Youtube-dl_B.png",
    author: "叮叮当",
    author_url: "https://github.com/cikezhu",
    order: 2,
    auth_level: 1,
    events: &[Subscription {
        event: EventType::DownloadAdded,
        method: "download_added",
    }],
    ..Manifest::new("DownloadSiteTag", "下载任务分类与标签", "3.3.1")
};

/// 保存配置后过多久执行一次性补全。
const ONCE_DELAY: Duration = Duration::from_secs(3);

/// 插件的业务依赖。
#[derive(Clone)]
pub struct Deps {
    /// 主库连接池，读下载历史。
    pub pool: PgPool,
    /// 下载器。
    pub downloaders: Arc<dyn Downloaders>,
    /// 站点资源。
    pub sites: Arc<dyn Sites>,
    /// 媒体识别。
    pub media: Arc<dyn Media>,
    /// 主程序设置，用到时才读，改了就生效。
    pub settings: Arc<dyn Fn() -> HostSettings + Send + Sync>,
}

impl std::fmt::Debug for Deps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Deps")
    }
}

/// 各次构造的插件对象共用的依赖与锁。
struct Shared {
    pool: PgPool,
    downloaders: Arc<dyn Downloaders>,
    sites: Arc<dyn Sites>,
    media: Arc<dyn Media>,
    settings: Arc<dyn Fn() -> HostSettings + Send + Sync>,
    /// 正在补全。
    running: Mutex<()>,
    /// 正在改标签，见 [`torrent::clean_unused`]。
    writing: Mutex<()>,
}

/// 登记本插件。
#[must_use]
pub fn registration(deps: Deps) -> Registration {
    let shared = Arc::new(Shared {
        pool: deps.pool,
        downloaders: deps.downloaders,
        sites: deps.sites,
        media: deps.media,
        settings: deps.settings,
        running: Mutex::default(),
        writing: Mutex::default(),
    });
    Registration::new(&MANIFEST, move |ctx, config| {
        create(Arc::clone(&shared), ctx, config)
    })
}

struct DownloadTag(Arc<Inner>);

struct Inner {
    shared: Arc<Shared>,
    ctx: PluginContext,
    config: Config,
    sync_ids: cleanup::SyncIds,
}

/// 按配置构造（Python `init_plugin`）。
async fn create(
    shared: Arc<Shared>,
    ctx: PluginContext,
    mut saved: Map<String, Value>,
) -> PluginResult<Arc<dyn Plugin>> {
    let config = Config::from_map(&saved);
    let mut changed = false;
    if !saved.is_empty() && !saved.contains_key("tracker_mappings_str") {
        // 旧版没有这一项：写回默认规则，配置页上能看到格式说明。
        saved.insert(
            "tracker_mappings_str".to_owned(),
            DEFAULT_TRACKER_MAPPINGS.into(),
        );
        changed = true;
    }
    if config.onlyonce {
        saved.insert("onlyonce".to_owned(), false.into());
        changed = true;
    }
    if changed && let Err(cause) = ctx.save_config(&saved).await {
        error!("写回配置失败：{cause}");
    }
    let inner = Arc::new(Inner {
        shared,
        ctx,
        config,
        sync_ids: cleanup::SyncIds::default(),
    });
    if inner.config.enabled && inner.config.clean_tags {
        let first = Arc::clone(&inner);
        inner
            .ctx
            .later("记录任务同步编号", Duration::ZERO, async move {
                first.clean().await
            });
    }
    if inner.config.onlyonce {
        // 与原插件相同：插件没有启用也执行。
        let once = Arc::clone(&inner);
        inner.ctx.later(
            BACKFILL_NAME,
            ONCE_DELAY,
            async move { once.backfill().await },
        );
    }
    Ok(Arc::new(DownloadTag(inner)))
}

impl Inner {
    /// 配置里选中、而且已连接的下载器（Python `service_infos`）。
    fn clients(&self) -> Vec<(String, Arc<Qbittorrent>)> {
        if self.config.downloaders.is_empty() {
            warn!("尚未配置下载器，请检查配置");
            return Vec::new();
        }
        let mut clients = self.shared.downloaders.instances();
        clients.retain(|(name, client)| {
            if !self.config.downloaders.contains(name) {
                return false;
            }
            if client.is_inactive() {
                warn!("下载器 {name} 未连接，请检查配置");
                return false;
            }
            true
        });
        if clients.is_empty() {
            warn!("没有已连接的下载器，请检查配置");
        }
        clients
    }

    async fn backfill(&self) -> PluginResult<()> {
        let clients = self.clients();
        if clients.is_empty() {
            return Ok(());
        }
        backfill::run(&self.ctx, &self.shared, &self.config, clients).await
    }

    async fn clean(&self) -> PluginResult<()> {
        let clients = self.clients();
        cleanup::run(
            &self.ctx,
            &self.shared,
            &self.config,
            &self.sync_ids,
            clients,
        )
        .await
    }

    /// 给刚添加的任务打标签、设分类。同一事件重复投递时结果不变。
    async fn added(&self, event: &Value) {
        let config = &self.config;
        let downloader = text(event, "downloader");
        if downloader.is_empty() {
            info!("添加下载事件没有下载器信息，跳过");
            return;
        }
        if !config.downloaders.contains(&downloader) {
            info!("没有选择下载器 {downloader}，跳过");
            return;
        }
        let hash = text(event, "hash");
        let context = event.get("context").unwrap_or(&Value::Null);
        let torrent = context.get("torrent_info").unwrap_or(&Value::Null);
        let media = context.get("media_info").unwrap_or(&Value::Null);
        let (site, title) = (text(torrent, "site_name"), text(media, "title"));
        let mut change = Change::default();
        if config.site_tag && !site.is_empty() {
            change.add.push(config.site_tag_of(&site));
        }
        if config.media_tag && !title.is_empty() {
            let tag = config.media_tag_of(&title);
            if !change.add.contains(&tag) {
                change.add.push(tag);
            }
        }
        if config.category
            && let Some(kind) = MediaType::from_zh(&text(media, "type"))
        {
            let genres = host::genre_ids(media.get("genre_ids"));
            let anime = (self.shared.settings)().anime_genres;
            change.category = backfill::category_of(config, kind, &genres, &anime);
        }
        if hash.is_empty() || change.is_empty() {
            return;
        }
        let clients = self.clients();
        let Some((_, client)) = clients.iter().find(|(name, _)| *name == downloader) else {
            return;
        };
        let _writing = self.shared.writing.lock().await;
        let ids = TextOrList::Text(hash.clone());
        let (found, failed) = client.get_torrents(Some(&ids), None, None).await;
        let Some(current) = found.first().filter(|_| !failed) else {
            error!("下载器 {downloader} 查询不到任务 {hash}，标签与分类留给定时补全");
            return;
        };
        if !text(current, "category").is_empty() {
            change.category = None;
        }
        if change.category.is_some() {
            torrent::note_moving(current, &hash);
        }
        if !change.is_empty() {
            torrent::apply(client, &downloader, &hash, &change, false).await;
        }
    }
}

impl Plugin for DownloadTag {
    fn enabled(&self) -> bool {
        self.0.config.enabled
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        let names = self.0.shared.downloaders.names();
        Box::pin(async move { Ok(form(&names)) })
    }

    fn services(&self) -> Vec<Service> {
        services(&self.0.config, self.0.ctx.timezone())
    }

    fn run_service<'a>(&'a self, id: &'a str) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async move {
            match id {
                CLEAN_SERVICE => self.0.clean().await,
                _ => self.0.backfill().await,
            }
        })
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            // 失败只记日志：重试没有把握，定时补全会补上。
            self.0.added(&event.event_data).await;
            Ok(())
        })
    }
}
