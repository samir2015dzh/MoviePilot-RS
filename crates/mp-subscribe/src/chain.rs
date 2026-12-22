//! 订阅链的依赖与共用步骤（Python `app/chain/subscribe/` 的 `SubscribeChain` 装配部分）。
//!
//! [`SubscribeChain`] 把订阅写命令、媒体识别、身份投影、事件总线与通知组合起来；新增见 [`crate::create`]，元数据
//! 刷新见 [`crate::metadata`]，缺集范围见 [`crate::missing`]，完成判定见 [`crate::completion`]，提交前复核见
//! [`crate::policy`]，入库进度见 [`crate::progress`]。
//!
//! # 端口
//!
//! | 端口 | 作用 | 实现 |
//! | --- | --- | --- |
//! | [`SubscriptionMedia`] | 媒体识别与补图 | `mp-api` 的 `AppState::chain_media` |
//! | [`IdentityProjector`] | 其他来源到 TMDB 的身份转换 | `mp-api` 的 `ConverterProjector`（#77） |
//! | [`ExistenceSource`] | 总集数回落前核对媒体库 | `mp-library` 的 `LibraryExistence`（#76） |
//! | [`NewSubscriptionSearch`] | 保存后安排自动搜索 | `mp-subscribe-search` 的 `SearchScheduler`（#82），写入搜索队列 |
//! | [`SubscriptionCompletion`] | 待确认下载核对与完成对账 | 接了 `downloads` 的 [`SubscribeChain`] 自身 |
//! | [`SubscriptionDownloads`] | 待确认下载与批量下载 | `mp-api` 的 `SubmitterDownloads` |

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use mp_download::batch::{BatchOptions, BatchOutcome, NoExists};
use mp_download::existence::ExistenceSource;
use mp_download::pending::PendingReconciliationResult;
use mp_download::submission::{DownloadContext, DownloadMessenger, SubscriptionGovernance};
use mp_history::download_failure::DownloadFailureSnapshot;
use mp_history::download_pending::DownloadPendingSnapshot;
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_recognize::identity::TMDB;
use mp_runtime::event::{ChainEventType, EventBus};
use serde_json::{Value, json};

use crate::error::{SubscribeError, SubscribeResult};
use crate::lookup::{BoxFuture, IdentityProjector, ProjectedIdentity};
use crate::model::{SubscriptionIdentity, SubscriptionSnapshot};
use crate::service::SubscriptionService;

/// 一次媒体识别的条件（Python `MediaChain.recognize_media` 的关键字参数；订阅总是 `cache=False`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct MediaRequest<'a> {
    /// 限定的媒体类型。
    pub mtype: Option<MediaType>,
    /// 媒体来源；与编号都为空时按元数据识别。
    pub media_source: Option<&'a str>,
    /// 来源原生标识。
    pub media_id: Option<&'a str>,
    /// 剧集组。
    pub episode_group: Option<&'a str>,
}

/// 订阅用到的媒体识别能力。
pub trait SubscriptionMedia: Send + Sync {
    /// 解析标题用的识别选项。
    fn parse_options(&self) -> Arc<ParseOptions>;

    /// `MediaChain.recognize_media(..., cache=False)`：不复用识别缓存；元数据可能被识别模块改写。
    fn recognize<'a>(
        &'a self,
        meta: Option<&'a mut MetaInfo>,
        request: MediaRequest<'a>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>>;

    /// `MediaChain.recognize_by_meta(meta, media_source, episode_group, obtain_images=False)`。
    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        media_source: Option<&'a str>,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>>;

    /// `obtain_images`：补全图片。
    fn obtain_images<'a>(&'a self, media: &'a mut MediaInfo) -> BoxFuture<'a, ()>;

    /// `supplement_media_info`：聚合各来源的别名，供标题匹配使用；默认原样返回。
    fn supplement(&self, media: MediaInfo) -> BoxFuture<'_, MediaInfo> {
        Box::pin(async move { media })
    }

    /// 分类收口（`_finalize_recognition_result`）：保留媒体上已写入的订阅指定分类；默认原样返回。
    fn finalize(&self, media: MediaInfo) -> BoxFuture<'_, MediaInfo> {
        Box::pin(async move { media })
    }
}

/// 新订阅保存后安排自动搜索（Python `__queue_new_subscription_search`）。
///
/// 实现只处理状态仍为 `N` 的订阅，来源 `new`、优先级 50，并留出一分钟编辑窗口。
pub trait NewSubscriptionSearch: Send + Sync {
    /// 安排一条订阅的自动搜索；失败不影响已保存的订阅。
    fn queue(&self, subscribe_id: i64) -> BoxFuture<'_, Result<(), String>>;
}

/// 不安排自动搜索，供没有搜索队列的组合使用；定时的新增订阅搜索仍会处理这些订阅。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoAutomaticSearch;

impl NewSubscriptionSearch for NoAutomaticSearch {
    fn queue(&self, subscribe_id: i64) -> BoxFuture<'_, Result<(), String>> {
        tracing::debug!(subscribe_id, "没有搜索队列，不安排自动搜索");
        Box::pin(async { Ok(()) })
    }
}

/// 订阅检查时的待确认下载核对与完成对账。
pub trait SubscriptionCompletion: Send + Sync {
    /// 检查前核对待确认的下载提交并结算到订阅（Python `reconcile_pending_downloads`）。
    ///
    /// # Errors
    ///
    /// 核对失败；整轮检查随之失败。
    fn reconcile_pending(&self) -> BoxFuture<'_, SubscribeResult<()>>;

    /// 用本轮新鲜媒体信息对账一条订阅是否完成（Python `reconcile_subscription_completion`）。
    ///
    /// # Errors
    ///
    /// [`SubscribeError::CompletionConflict`] 只跳过当前订阅，其他错误使整轮检查失败。
    fn reconcile<'a>(
        &'a self,
        subscribe: &'a SubscriptionSnapshot,
        meta: &'a MetaInfo,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, SubscribeResult<bool>>;
}

/// 不核对、不对账：只用于不检查完成状态的链（如新增订阅）。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoCompletion;

impl SubscriptionCompletion for NoCompletion {
    fn reconcile_pending(&self) -> BoxFuture<'_, SubscribeResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn reconcile<'a>(
        &'a self,
        _subscribe: &'a SubscriptionSnapshot,
        _meta: &'a MetaInfo,
        _media: &'a MediaInfo,
    ) -> BoxFuture<'a, SubscribeResult<bool>> {
        Box::pin(async { Ok(false) })
    }
}

/// 订阅用到的下载链能力（Python `DownloadChain`）。
pub trait SubscriptionDownloads: Send + Sync {
    /// 向下载器核对待确认的提交；`target_keys` 与 `subscription_id` 为筛选条件。
    ///
    /// # Errors
    ///
    /// 转正结算失败。
    fn reconcile_pending<'a>(
        &'a self,
        target_keys: Option<&'a [String]>,
        subscription_id: Option<i64>,
    ) -> BoxFuture<'a, SubscribeResult<PendingReconciliationResult>>;

    /// 指定目标的待确认记录，不访问下载器。
    fn list_pending<'a>(
        &'a self,
        target_keys: &'a [String],
    ) -> BoxFuture<'a, Vec<DownloadPendingSnapshot>>;

    /// 媒体已齐时清理该目标的待确认记录。
    fn clear_pending<'a>(&'a self, media: &'a MediaInfo) -> BoxFuture<'a, ()>;

    /// 候选中仍处于下载冷却的资源，按搜索资源键返回；`source` 与 `downloader` 同批量下载。默认没有冷却记录。
    fn cooldowns<'a>(
        &'a self,
        contexts: &'a [DownloadContext],
        source: &'a str,
        downloader: Option<&'a str>,
    ) -> BoxFuture<'a, HashMap<String, DownloadFailureSnapshot>> {
        let _ = (contexts, source, downloader);
        Box::pin(async { HashMap::new() })
    }

    /// 按优先级与缺集批量下载。
    ///
    /// # Errors
    ///
    /// 下载成功但结算写库失败。
    fn batch_download<'a>(
        &'a self,
        batch: DownloadBatch<'a>,
    ) -> BoxFuture<'a, SubscribeResult<BatchOutcome>>;
}

/// 一次批量下载。
pub struct DownloadBatch<'a> {
    /// 候选资源。
    pub contexts: Vec<DownloadContext>,
    /// 缺集范围。
    pub no_exists: NoExists,
    /// 保存路径、下载器、来源等。
    pub options: &'a BatchOptions,
    /// 提交治理。
    pub governance: &'a dyn SubscriptionGovernance,
    /// 本批允许下载的集；`None` 不限制。
    pub allowed_episodes: Option<BTreeSet<i64>>,
}

/// 订阅链读取的部署配置。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubscribeSettings {
    /// 影视识别源 `RECOGNIZE_SOURCE` 是否为 TMDB；为真时其他来源的订阅换成 TMDB 整剧身份。
    pub tmdb_recognize_source: bool,
    /// 电影订阅页面地址，未配置外部域名时为 `None`。
    pub movie_url: Option<String>,
    /// 电视剧订阅页面地址，未配置外部域名时为 `None`。
    pub tv_url: Option<String>,
}

/// 订阅链。
#[derive(Clone)]
pub struct SubscribeChain {
    /// 订阅写命令。
    pub service: SubscriptionService,
    /// 媒体识别。
    pub media: Arc<dyn SubscriptionMedia>,
    /// 其他来源到 TMDB 的身份转换。
    pub projector: Arc<dyn IdentityProjector>,
    /// 部署配置。
    pub settings: SubscribeSettings,
    /// 发送 `SubscribeEpisodesRefresh` 链式事件的总线。
    pub bus: Option<EventBus>,
    /// 通知发送。
    pub messenger: Arc<dyn DownloadMessenger>,
    /// 保存后安排自动搜索。
    pub new_search: Arc<dyn NewSubscriptionSearch>,
    /// 待确认核对与完成对账。
    pub completion: Arc<dyn SubscriptionCompletion>,
    /// 媒体库存在性；没有时总集数回落不核对已入库的集。
    pub existence: Option<Arc<dyn ExistenceSource>>,
    /// 待确认下载与批量下载；没有时按没有待确认记录处理，不能提交下载。
    pub downloads: Option<Arc<dyn SubscriptionDownloads>>,
}

impl std::fmt::Debug for SubscribeChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscribeChain")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

/// 推算总集数的场景（`SubscribeEpisodesRefresh` 事件的输入）。
pub(crate) struct EpisodesRefresh<'a> {
    pub season: Option<i64>,
    pub media: &'a MediaInfo,
    pub media_source: Option<&'a str>,
    pub media_id: Option<&'a str>,
    pub subscribe_id: Option<i64>,
    pub scene: &'static str,
}

/// 日志里的可选值。
pub(crate) fn shown<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "无".to_owned(), |value| value.to_string())
}

/// 媒体信息中某一季的集数；没有该季时为 0。
pub(crate) fn season_episode_count(media: &MediaInfo, season: Option<i64>) -> i64 {
    let episodes = season
        .and_then(|season| media.get("seasons")?.get(season.to_string()))
        .and_then(Value::as_array);
    i64::try_from(episodes.map_or(0, Vec::len)).unwrap_or(i64::MAX)
}

impl SubscribeChain {
    /// 识别媒体；识别链本身出错时中断当前操作。
    pub(crate) async fn recognize(
        &self,
        meta: Option<&mut MetaInfo>,
        request: MediaRequest<'_>,
    ) -> SubscribeResult<Option<MediaInfo>> {
        self.media
            .recognize(meta, request)
            .await
            .map_err(SubscribeError::Recognize)
    }

    /// 把其他来源的影视身份换成 TMDB；识别源不是 TMDB、身份已是 TMDB 或找不到对应条目时为 `None`。
    pub(crate) async fn project(
        &self,
        identity: &SubscriptionIdentity,
    ) -> SubscribeResult<Option<ProjectedIdentity>> {
        let projected = self
            .projector
            .project(identity)
            .await
            .map_err(SubscribeError::Recognize)?;
        Ok(projected.filter(|p| !p.media_id.is_empty() && p.media_id != "0"))
    }

    /// 以 TMDB 编号识别转换后的媒体。
    pub(crate) async fn recognize_projected(
        &self,
        meta: &mut MetaInfo,
        mtype: Option<MediaType>,
        projected: &ProjectedIdentity,
        episode_group: Option<&str>,
    ) -> SubscribeResult<Option<MediaInfo>> {
        let request = MediaRequest {
            mtype,
            media_source: Some(TMDB),
            media_id: Some(&projected.media_id),
            episode_group,
        };
        self.recognize(Some(meta), request).await
    }

    /// 发送总集数推算事件，返回最终采用的总集数；事件处理器只能向上覆盖（Python `__apply_episodes_refresh`）。
    pub(crate) async fn apply_episodes_refresh(
        &self,
        current: i64,
        refresh: EpisodesRefresh<'_>,
    ) -> i64 {
        let kind = ChainEventType::SubscribeEpisodesRefresh;
        let Some(bus) = self.bus.as_ref().filter(|bus| bus.check(kind)) else {
            return current;
        };
        let data = json!({
            "media_source": refresh.media_source,
            "media_id": refresh.media_id,
            "season": refresh.season,
            "mediainfo": refresh.media.to_dict(),
            "current_total_episode": current,
            "subscribe_id": refresh.subscribe_id,
            "scene": refresh.scene,
            "updated": false,
            "total_episode": null,
            "source": "未知来源",
            "reason": "",
        });
        let Some(event) = bus.send_event(kind, Some(data), None).await else {
            return current;
        };
        let updated = event.event_data["updated"].as_bool() == Some(true);
        event.event_data["total_episode"]
            .as_i64()
            .filter(|total| updated && *total != 0)
            .map_or(current, |total| total.max(current))
    }
}
