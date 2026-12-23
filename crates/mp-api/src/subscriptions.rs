//! 订阅用例在接口层的装配（工单 #72、#75、#78、#79、#80）。

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use mp_auth::service::AuthService;
use mp_download::existence::ExistenceSource;
use mp_download::submission::{DownloadMessenger, LogMessenger};
use mp_meta::{MetaInfo, ParseOptions};
use mp_recognize::identity::{TMDB, normalize_source};
use mp_recognize::mapping::tasks::BackgroundTasks;
use mp_recognize::{ChainFlavor, ChainHandle, MediaInfo, MetaRequest, RecognizeRequest};
use mp_runtime::clock::{Clock, SystemClock};
use mp_search::ports::StopFlag;
use mp_subscribe::chain::{
    MediaRequest, NewSubscriptionSearch, NoCompletion, SubscribeSettings, SubscriptionDownloads,
    SubscriptionMedia,
};
use mp_subscribe::lookup::{BoxFuture, IdentityProjector, NoProjection};
use mp_subscribe::query::SubscriptionQuery;
use mp_subscribe::service::PublishEvent;
use mp_subscribe::view::ExecutionStatusSource;
use mp_subscribe::{SubscribeChain, SubscriptionService};
use mp_subscribe_queue::{ExecutionStatus, SearchQueue};
use mp_subscribe_refresh::MatchShared;
use serde_json::Value;

use crate::download_submit::page_url;
use crate::media::MediaCatalog;
use crate::response::ApiError;
use crate::subscribe_ports::SubmitterDownloads;
use crate::subscribe_search::SearchShared;
use crate::{AppState, PortSlot};

/// 订阅日志实时流的时间参数。
#[derive(Debug, Clone, Copy)]
pub struct LogStreamTiming {
    /// 两次读取日志的间隔，每次附带一个心跳。
    pub poll: Duration,
    /// 重新核对令牌与订阅归属的间隔。
    pub recheck: Duration,
}

impl Default for LogStreamTiming {
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(500),
            recheck: Duration::from_secs(5),
        }
    }
}

/// 订阅接口的可替换依赖。
#[derive(Clone)]
pub struct SubscriptionRuntime {
    /// 时刻来源。
    pub clock: Arc<dyn Clock>,
    /// 跨来源身份投影；正式服务注入 [`crate::media::ConverterProjector`]，未注入时只按原生身份与标题查找。
    pub projector: Arc<dyn IdentityProjector>,
    /// 订阅列表附带的执行状态；为 `None` 时读取搜索队列的任务表。
    pub execution: Option<Arc<dyn ExecutionStatusSource>>,
    /// 提交后的事件发布；为 `None` 时发往事件总线。
    pub publish: Option<PublishEvent>,
    /// 日志实时流的时间参数。
    pub logs: LogStreamTiming,
    /// 停止标志；服务关闭时置位，日志实时流随即结束。
    pub stop: StopFlag,
    /// 订阅的媒体识别；未注入时新增与元数据检查不可用。
    pub media: Option<Arc<dyn SubscriptionMedia>>,
    /// 媒体存在性来源；为 `None` 时按当前配置组合媒体服务器与本地媒体库。
    pub existence: Option<Arc<dyn ExistenceSource>>,
    /// 没有注入消息服务时使用的通知端口；注入后以 [`AppState::download_messenger`] 为准。
    pub messenger: Arc<dyn DownloadMessenger>,
    /// 新订阅的自动搜索；为 `None` 时写入搜索队列，见 [`AppState::search_scheduler`]。
    pub new_search: Option<Arc<dyn NewSubscriptionSearch>>,
    /// 订阅搜索的消费权与结果提示。
    pub search: SearchShared,
    /// 待确认下载与批量下载；为 `None` 时使用单个下载提交链。
    pub downloads: Option<Arc<dyn SubscriptionDownloads>>,
    /// 订阅执行准入与匹配轮次锁；刷新（#81）与搜索（#82）必须使用同一份。
    pub matching: MatchShared,
    /// 响应返回后继续执行的任务；停机时由注入方关闭。
    pub background: BackgroundTasks,
}

impl std::fmt::Debug for SubscriptionRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscriptionRuntime")
            .finish_non_exhaustive()
    }
}

impl Default for SubscriptionRuntime {
    fn default() -> Self {
        Self {
            clock: Arc::new(SystemClock),
            projector: Arc::new(NoProjection),
            execution: None,
            publish: None,
            logs: LogStreamTiming::default(),
            stop: StopFlag::default(),
            media: None,
            existence: None,
            messenger: Arc::new(LogMessenger),
            new_search: None,
            search: SearchShared::default(),
            downloads: None,
            matching: MatchShared::default(),
            background: BackgroundTasks::default(),
        }
    }
}

/// 以识别链与媒体来源查询实现的订阅识别；每次调用取当前的一份，配置变更后随之更新。
#[derive(Debug, Clone)]
struct ChainMedia {
    chain: ChainHandle,
    catalog: PortSlot<dyn MediaCatalog>,
}

impl SubscriptionMedia for ChainMedia {
    fn parse_options(&self) -> Arc<ParseOptions> {
        Arc::clone(self.chain.current().parse_options())
    }

    fn recognize<'a>(
        &'a self,
        meta: Option<&'a mut MetaInfo>,
        request: MediaRequest<'a>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move {
            let request = RecognizeRequest {
                mtype: request.mtype,
                media_source: request.media_source,
                media_id: request.media_id,
                episode_group: request.episode_group,
                cache: false,
                flavor: ChainFlavor::Media,
                ..RecognizeRequest::default()
            };
            self.chain
                .current()
                .recognize_media(meta, request)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        media_source: Option<&'a str>,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move {
            let request = MetaRequest {
                media_source,
                episode_group,
                ..MetaRequest::default()
            };
            self.chain
                .current()
                .recognize_by_meta(meta, request)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn obtain_images<'a>(&'a self, media: &'a mut MediaInfo) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(catalog) = self.catalog.get() {
                catalog.obtain_images(media).await;
            }
        })
    }

    fn supplement(&self, media: MediaInfo) -> BoxFuture<'_, MediaInfo> {
        Box::pin(async move { self.chain.current().supplement_media_info(media).await })
    }

    fn finalize(&self, media: MediaInfo) -> BoxFuture<'_, MediaInfo> {
        Box::pin(async move {
            let finalized = self.chain.current().finalize(Some(media.clone())).await;
            finalized.unwrap_or(media)
        })
    }
}

impl AppState {
    /// 与识别服务共用同一条识别链的订阅识别；图片由当前的媒体来源查询补全。
    #[must_use]
    pub fn chain_media(&self, chain: ChainHandle) -> Arc<dyn SubscriptionMedia> {
        Arc::new(ChainMedia {
            chain,
            catalog: self.media_catalog.clone(),
        })
    }

    /// 注入订阅接口的依赖（只生效一次）。
    pub fn set_subscriptions(&self, runtime: SubscriptionRuntime) {
        let _ = self.subscriptions.set(runtime);
    }

    /// 订阅接口的依赖；未注入时为系统时钟，没有身份投影。
    #[must_use]
    pub fn subscriptions(&self) -> SubscriptionRuntime {
        self.subscriptions
            .get_or_init(SubscriptionRuntime::default)
            .clone()
    }

    /// 一次请求的订阅查询。
    pub(crate) fn subscription_query(&self, service: &Arc<AuthService>) -> SubscriptionQuery {
        SubscriptionQuery::new(service.pool().clone(), self.subscriptions().projector)
    }

    /// 搜索批次与执行状态的读取。
    pub(crate) fn execution_status(service: &Arc<AuthService>) -> ExecutionStatus {
        ExecutionStatus::new(service.pool().clone())
    }

    /// 订阅列表附带的执行状态。
    pub(crate) fn execution_source(
        &self,
        service: &Arc<AuthService>,
    ) -> Arc<dyn ExecutionStatusSource> {
        self.subscriptions()
            .execution
            .unwrap_or_else(|| Arc::new(Self::execution_status(service)))
    }

    /// 订阅搜索的持久队列。
    pub(crate) fn search_queue(&self, service: &Arc<AuthService>) -> SearchQueue {
        SearchQueue::new(service.pool().clone(), self.subscriptions().clock)
    }

    /// 订阅写命令：提交后的事件发往事件总线，分类引用按活动策略解析。分类运行时不可用只影响带分类的修改。
    pub async fn subscription_service(&self, service: &Arc<AuthService>) -> SubscriptionService {
        let classification = self.classification(service).await.ok();
        let runtime = self.subscriptions();
        let publish = runtime.publish.unwrap_or_else(|| {
            let bus = self.event_bus().cloned();
            Arc::new(move |kind, payload| match &bus {
                Some(bus) if !bus.try_post(kind, Some(Value::Object(payload.clone())), None) => {
                    Err("事件总线已经停下".to_owned())
                }
                _ => Ok(()),
            })
        });
        SubscriptionService::new(
            service.pool().clone(),
            runtime.clock,
            publish,
            Arc::new(move || classification.as_ref()?.runtime.active().ok()),
        )
    }

    /// 按当前配置组合的订阅链；媒体识别未注入时为 503。不含媒体库存在性，见 [`Self::subscribe_chain_with_library`]。
    pub async fn subscribe_chain(
        &self,
        service: &Arc<AuthService>,
    ) -> Result<SubscribeChain, ApiError> {
        let runtime = self.subscriptions();
        let media = runtime.media.ok_or_else(|| {
            ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "媒体识别服务尚未启动")
        })?;
        let settings = {
            let settings = service.settings();
            SubscribeSettings {
                tmdb_recognize_source: normalize_source(&settings.recognize_source).as_deref()
                    == Some(TMDB),
                movie_url: page_url(&settings.app_domain, "#/subscribe/movie?tab=mysub"),
                tv_url: page_url(&settings.app_domain, "#/subscribe/tv?tab=mysub"),
            }
        };
        Ok(SubscribeChain {
            service: self.subscription_service(service).await,
            media,
            projector: runtime.projector,
            settings,
            bus: self.event_bus().cloned(),
            messenger: match self.messenger() {
                Some(messenger) => Arc::new(messenger.clone()),
                None => runtime.messenger,
            },
            new_search: runtime
                .new_search
                .unwrap_or_else(|| Arc::new(self.search_scheduler(service))),
            completion: Arc::new(NoCompletion),
            existence: runtime.existence,
            downloads: runtime.downloads,
        })
    }

    /// 带媒体库存在性与下载的订阅链，用于元数据检查、待确认核对、完成判定与候选提交。
    ///
    /// 媒体库组合失败时缺集未知：不判定完成，总集数回落不核对已入库的集。
    pub async fn subscribe_chain_with_library(
        &self,
        service: &Arc<AuthService>,
    ) -> Result<SubscribeChain, ApiError> {
        let mut chain = self.subscribe_chain(service).await?;
        if chain.existence.is_none() {
            match crate::mediaserver::existence(self, service).await {
                Ok(existence) => chain.existence = Some(Arc::new(existence)),
                Err(error) => tracing::warn!("订阅无法核对媒体库：{error:?}"),
            }
        }
        if chain.downloads.is_none() {
            let submitter = self.download_submitter(service).await?;
            chain.downloads = Some(Arc::new(SubmitterDownloads::new(self, service, submitter)));
        }
        chain.completion = Arc::new(chain.clone());
        Ok(chain)
    }
}
