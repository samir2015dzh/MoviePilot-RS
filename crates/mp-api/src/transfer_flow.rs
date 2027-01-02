//! 整理工作流（`mp-transfer-flow`，工单 #50）的 API 运行时适配：识别端口、配置来源与组合。
//!
//! - [`ApiFlowRecognizer`]：把 [`MediaRecognizer`]（正式服务为 `mp-recognize` 识别链）接到工作流的
//!   [`FlowRecognizer`] 端口。识别失败（Python 中识别模块记录错误后返回空）记日志并按未识别处理。
//! - [`ApiFlowEnv`]：每次整理请求读取当前的 `Directories`、`Storages`、`TransferExcludeWords` 系统配置、
//!   活动分类策略、命名与识别选项（Python 每次请求读取 `SystemConfigOper` 缓存与运行配置）。
//! - [`compose`]：按 [`AppState`] 中已注入的存储、识别服务、分类运行时与整理历史运行环境组合
//!   [`TransferFlow`]（队列由调用方 [`TransferFlow::start`] 启动），结算钩子由调用方给出。
//! - [`result_hooks`]：#48 的结算钩子。[`TransferResultEffects`] 在结算事务内暂存 `transfer.*` 结果事件，
//!   [`TransferResultFollowup`] 在结算提交后做失败自动入 AI 队列（与 `/transfer/ai-queue` 共用
//!   [`ai_queue_service`]）和成功、失败通知聚合；通知经 [`TransferMessenger`] 发送（正式服务为
//!   [`crate::messaging::Messenger`]）。
//!
//! - 整理后的刮削事件（#113）发到 [`AppState::event_bus`]，载荷不含站点凭据；没有事件总线时不发出。
//!
//! 与 Python 版的差异：扩展名规则（工作流与结果事件主题判定）取组合时的
//! 部署配置。

use std::sync::{Arc, PoisonError};

use mp_auth::service::AuthService;
use mp_meta::MetaInfo;
use mp_naming::{CategoryResolver, NamingSettings};
use mp_recognize::MediaInfo;
use mp_runtime::event::{EventBus, EventType};
use mp_storage::instances::StorageRecord;
use mp_transfer_exec::executor::TransferFollowup;
use mp_transfer_exec::settlement::SettlementEffects;
use mp_transfer_flow::files::FileRules;
use mp_transfer_flow::recognizer::{BoxFuture, FlowRecognizer, IdQuery, MetaQuery};
use mp_transfer_flow::scrape::ScrapeSink;
use mp_transfer_flow::workflow::{
    FlowConfig, FlowDeps, FlowEnv, FlowEnvSource, QueueProbe, TransferFlow, new_owner_id,
};
use mp_transfer_followup::followup::FollowupSettingsSource;
use mp_transfer_followup::{
    DebounceLoop, FollowupSettings, PgExecutionPort, ResultExtensions, TransferMessenger,
    TransferResultEffects, TransferResultFollowup,
};
use serde_json::Value;
use tracing::warn;

use crate::AppState;
use crate::classification::Classification;
use crate::recognize::{self, MediaRecognizer};
use crate::response::ApiError;
use crate::routes::system::system_config;
use crate::routes::transfer_ai_queue::ai_queue_service;

/// 以 [`MediaRecognizer`] 实现的整理识别端口。
#[derive(Debug, Clone)]
pub struct ApiFlowRecognizer {
    recognizer: Arc<dyn MediaRecognizer>,
    state: AppState,
}

impl ApiFlowRecognizer {
    /// 包装识别服务；图片由 `state` 当前的媒体查询服务补全。
    #[must_use]
    pub fn new(recognizer: Arc<dyn MediaRecognizer>, state: AppState) -> Self {
        Self { recognizer, state }
    }
}

impl FlowRecognizer for ApiFlowRecognizer {
    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        query: MetaQuery,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        Box::pin(async move {
            let query = recognize::MetaQuery {
                mtype: query.mtype,
                media_source: query.media_source,
                media_id: query.media_id,
                episode_group: query.episode_group,
            };
            let media = self
                .recognizer
                .recognize_by_meta(meta, query)
                .await
                .unwrap_or_else(|error| {
                    warn!("整理识别失败：{error}");
                    None
                })?;
            Some(self.obtain_images(media).await)
        })
    }

    /// 补全海报、背景图与标志，供刮削与通知使用；媒体查询服务尚未就绪时原样返回。
    fn obtain_images(&self, mut media: MediaInfo) -> BoxFuture<'_, MediaInfo> {
        Box::pin(async move {
            if let Ok(catalog) = self.state.media_catalog() {
                catalog.obtain_images(&mut media).await;
            }
            media
        })
    }

    fn supplement_tmdb_info<'a>(
        &'a self,
        media: MediaInfo,
        _meta: &'a MetaInfo,
    ) -> BoxFuture<'a, MediaInfo> {
        self.recognizer.supplement_tmdb_info(media)
    }

    fn recognize_media(&self, query: IdQuery) -> BoxFuture<'_, Option<MediaInfo>> {
        Box::pin(async move {
            match self
                .recognizer
                .recognize_media(
                    query.mtype,
                    &query.media_source,
                    &query.media_id,
                    query.episode_group.as_deref(),
                )
                .await
            {
                Ok(media) => media,
                Err(error) => {
                    warn!(
                        "整理识别失败（{}:{}）：{error}",
                        query.media_source, query.media_id
                    );
                    None
                }
            }
        })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        tmdbid: i64,
        season: i64,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        self.recognizer
            .tmdb_episodes(Some(tmdbid), season, episode_group)
    }
}

/// 从系统配置与部署配置读取整理配置。
#[derive(Clone)]
pub struct ApiFlowEnv {
    service: Arc<AuthService>,
    recognizer: Arc<dyn MediaRecognizer>,
    classification: Arc<Classification>,
}

impl std::fmt::Debug for ApiFlowEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiFlowEnv").finish_non_exhaustive()
    }
}

impl ApiFlowEnv {
    /// 由认证服务（连接池与配置）、识别服务与分类运行时构造。
    #[must_use]
    pub fn new(
        service: Arc<AuthService>,
        recognizer: Arc<dyn MediaRecognizer>,
        classification: Arc<Classification>,
    ) -> Self {
        Self {
            service,
            recognizer,
            classification,
        }
    }

    async fn read(&self) -> Result<FlowEnv, ApiError> {
        let directories = system_config(&self.service, "Directories").await?;
        let storages: Vec<StorageRecord> = system_config(&self.service, "Storages")
            .await?
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default();
        let exclude_words = system_config(&self.service, "TransferExcludeWords").await?;
        let policy =
            mp_classify::execution::PolicySource::active_policy(&*self.classification.runtime)
                .map(|policy| policy.to_value());
        let mounted_empty_dirs =
            system_config(&self.service, "MountedLocalDiskDeleteEmptyDirs").await?;
        let settings = self.service.settings();
        let mut env = FlowEnv::from_config(FlowConfig {
            directories,
            storages,
            resolver: CategoryResolver::new(policy),
            naming: NamingSettings::from_settings(&settings, &crate::sysinfo::hostname()),
            exclude_words,
            parse_options: self.recognizer.parse_options(),
            scrape_follow_tmdb: settings.scrap_follow_tmdb,
            max_failed_retries: settings.transfer_max_failed_retries,
        });
        env.delete_mounted_empty_dirs = mounted_empty_dirs != Value::Bool(false);
        Ok(env)
    }
}

impl FlowEnvSource for ApiFlowEnv {
    fn load(&self) -> BoxFuture<'_, Result<FlowEnv, String>> {
        Box::pin(async move { self.read().await.map_err(|error| error.message) })
    }
}

/// 结算钩子：结算事务内的附加写入与结算提交后的后续动作（都为空时只做执行与结算）。
#[derive(Clone, Default)]
pub struct SettlementHooks {
    /// 结算事务内的附加写入。
    pub effects: Option<Arc<dyn SettlementEffects>>,
    /// 结算提交后的后续动作。
    pub followup: Option<Arc<dyn TransferFollowup>>,
}

impl std::fmt::Debug for SettlementHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettlementHooks")
            .field("effects", &self.effects.is_some())
            .field("followup", &self.followup.is_some())
            .finish()
    }
}

/// #48 的结算钩子：`transfer.*` 结果事件与结算后续处理。
#[derive(Debug, Clone)]
pub struct ResultHooks {
    /// 结算事务内暂存 `transfer.*` 结果事件。
    pub effects: Arc<TransferResultEffects>,
    /// 结算提交后的 AI 接管与通知聚合（宿主关闭时调用 [`TransferResultFollowup::close`] 发出缓冲通知）。
    pub followup: TransferResultFollowup,
}

impl ResultHooks {
    /// 供 [`compose`] 使用的结算钩子。
    #[must_use]
    pub fn settlement(&self) -> SettlementHooks {
        SettlementHooks {
            effects: Some(self.effects.clone() as Arc<dyn SettlementEffects>),
            followup: Some(Arc::new(self.followup.clone()) as Arc<dyn TransferFollowup>),
        }
    }
}

/// 按应用状态装配 #48 的结算钩子。
///
/// 结果事件的扩展名取装配时的部署配置（变更后用 [`TransferResultEffects::set_extensions`] 更新），时钟取 [`AppState::history`]；后续处理每次读取当前运行配置
/// （`TRANSFER_AI_QUEUE_ENABLE`、`TRANSFER_MAX_FAILED_RETRIES` 与两个通知聚合开关），失败自动入队经
/// [`ai_queue_service`]，执行端口为 [`PgExecutionPort`]。`debounce_loop` 为空时聚合通知立即发送。
///
/// # Errors
///
/// 认证服务尚未注入。
pub fn result_hooks(
    state: &AppState,
    service: &Arc<AuthService>,
    messenger: Arc<dyn TransferMessenger>,
    debounce_loop: Option<Arc<dyn DebounceLoop>>,
) -> Result<ResultHooks, ApiError> {
    let history = state.history();
    let effects = Arc::new(TransferResultEffects::new(
        ResultExtensions::from_settings(&service.settings()),
        history.clock.clone(),
    ));
    let handle = Arc::clone(service.settings_handle());
    let settings: FollowupSettingsSource = Arc::new(move || {
        let settings = handle.read().unwrap_or_else(PoisonError::into_inner);
        let history_url = crate::download_submit::page_url(&settings.app_domain, "#/history");
        FollowupSettings::from_settings(&settings, history_url)
    });
    let pool = service.pool().clone();
    let followup = TransferResultFollowup::new(
        pool.clone(),
        Arc::new(PgExecutionPort::new(pool, history.clock)),
        Some(ai_queue_service(state)?),
        messenger,
        settings,
        debounce_loop,
    );
    Ok(ResultHooks { effects, followup })
}

/// 把刮削事件发到事件总线。
fn scrape_sink(bus: EventBus) -> ScrapeSink {
    Arc::new(move |payload| {
        bus.post(EventType::MetadataScrape, Some(payload), None);
    })
}

/// 按应用状态组合整理工作流（未启动队列）。
///
/// 存储、识别服务、分类运行时与整理历史运行环境取 [`AppState`] 中已注入的实例（未注入时按其缺省规则
/// 建立）；租约持有者为新的随机标识，失败计数缓存与整理历史接口共用；`hooks` 接入执行器的结算钩子。
///
/// # Errors
///
/// 分类运行时组合失败。
pub async fn compose(
    state: &AppState,
    service: &Arc<AuthService>,
    hooks: SettlementHooks,
) -> Result<Arc<TransferFlow>, ApiError> {
    compose_with_probe(state, service, hooks, None).await
}

/// 同 [`compose`]，并设置入队探针（[`FlowDeps::queue_probe`]，契约测试用；生产装配为 `None`）。
///
/// # Errors
///
/// 分类运行时组合失败。
pub async fn compose_with_probe(
    state: &AppState,
    service: &Arc<AuthService>,
    hooks: SettlementHooks,
    queue_probe: Option<QueueProbe>,
) -> Result<Arc<TransferFlow>, ApiError> {
    let recognizer = state.recognizer(service);
    let classification = state.classification(service).await?;
    let history = state.history();
    let rules = FileRules::from_settings(&service.settings());
    Ok(Arc::new(TransferFlow::new(FlowDeps {
        pool: service.pool().clone(),
        clock: history.clock,
        owner_id: new_owner_id(),
        storage: (*state.storage(service)).clone(),
        rules: rules.into(),
        recognizer: Arc::new(ApiFlowRecognizer::new(
            Arc::clone(&recognizer),
            state.clone(),
        )),
        env: Arc::new(ApiFlowEnv::new(
            Arc::clone(service),
            recognizer,
            classification,
        )),
        retry_cache: history.retry_cache,
        effects: hooks.effects,
        followup: hooks.followup,
        scrape: state.event_bus().cloned().map(scrape_sink),
        queue_probe,
    })))
}
