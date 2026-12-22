//! 整理工作流（`mp-transfer-flow`）与目录监控（`mp-monitor`）的启动装配（Python 整理链初始化、
//! `app/startup/initializers/{transfer,monitor}.py` 与 `Monitor` 的 `ConfigReloadMixin`）。
//!
//! - 启动：组合整理工作流并注入应用状态，启动 `TRANSFER_THREADS` 个队列 worker 与待处理整理的恢复调度
//!   （Python `replay_pending_transfers`），再启动目录监控；
//! - 停止：先永久关闭目录监控（Python `stop_monitor`），再关闭整理队列（`stop_transfer_runtime`，最多等 30 秒，
//!   未完成的任务保留持久登记，下次启动恢复），按时收敛后关闭整理通知聚合器并发出缓冲通知。
//!
//! - 整理准入：[`mp_transfer_flow::intake::FlowIntake`]（`TransferChain().do_transfer(fileitem=…, mtype=…)`）。
//! - 系统配置：`Directories`、`Storages` 在启动与每次配置变更事件时读入内存（Python 读
//!   `SystemConfigOper` 的进程内缓存），监控线程同步读取。
//! - 配置热重载：事件总线上的 `ConfigChanged`（`config.updated`）键与 [`CONFIG_WATCH`] 相交时，先刷新
//!   系统配置再重建监控（Python `Monitor.on_config_changed`）。
//! - 结算钩子（#48）：执行器在结算事务内暂存 `transfer.*` 结果事件（`TransferResultEffects`，由已登记的
//!   Outbox 主题处理器展开与投递），结算提交后做失败自动入 AI 队列与成功、失败通知聚合
//!   （`TransferResultFollowup`，聚合定时器跑在主运行时上），见 [`mp_api::transfer_flow::result_hooks`]。
//! - 下载器联动（#59）：[`DownloaderLink`] 接入下载器运行时与待确认核对（#57），定时任务 `transfer` 与
//!   `GET /transfer/now` 经 [`TransferFlow::process_downloader`] 扫描已完成任务，结算后打“已整理”标签、移动模式删种
//!   与清理源空目录。
//! - 整理后自动刮削（#113）：监听 `metadata.scrape`，按当前配置写 NFO 与图片，见 [`register_scraping`]。
//! - 用户消息：整理成功、失败与下载器清理失败的通知经 [`mp_api::messaging::Messenger`] 发送，监控告警放入网页实时
//!   消息（[`MonitorMessages`]）。

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use mp_api::AppState;
use mp_api::messaging::Messenger;
use mp_api::routes::system::system_config;
use mp_auth::service::AuthService;
use mp_message::system::{SystemMessage, SystemMessages};
use mp_monitor::monitor::{LIFECYCLE_CLOSE_TIMEOUT, RELOAD_STOP_TIMEOUT};
use mp_monitor::snapshot::system_wall_clock;
use mp_monitor::ttl::system_monotonic_clock;
use mp_monitor::{
    DbHistoryGate, DirectoryMediaTypes, FileSnapshotCache, FsProxyProber, MessageSink, Monitor,
    MonitorConfigSource, MonitorDeps, MonitorFiles, MonitorSettings, MonitorTiming,
    NotifyWatcherFactory, SettingsProvider, StorageSnapshotSource, SystemHost,
};
use mp_runtime::event::{Event, EventBus, EventHandler, EventType, HandlerError};
use mp_storage::LocalStorage;
use mp_transfer_flow::TransferFlow;
use mp_transfer_flow::downloader::DownloaderLink;
use mp_transfer_flow::files::FileRules;
use mp_transfer_flow::intake::FlowIntake;
use mp_transfer_followup::{
    ResultExtensions, TokioDebounceLoop, TransferResultEffects, TransferResultFollowup,
};
use serde_json::Value;
use tracing::{info, warn};

/// 触发目录监控重载的配置键（Python `Monitor.CONFIG_WATCH`）。
pub const CONFIG_WATCH: [&str; 4] = [
    "Directories",
    "Storages",
    "MONITOR_NETWORK_FAST_MODE",
    "MONITOR_POLL_DELAY_NETWORK",
];

/// 停止时等待整理 worker 与恢复调度收敛的上限（Python `stop_transfer_runtime(timeout_seconds=30.0)`）。
const TRANSFER_STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// 停止时等待缓冲中的整理通知交给消息服务的上限。
const NOTICE_FLUSH_TIMEOUT: Duration = Duration::from_secs(10);

/// 事件处理器标识（Python 按 `模块.类.方法` 登记）。
const HANDLER_ID: &str = "app.monitor.monitor.Monitor.handle_config_changed";
/// 整理扩展名的事件处理器标识。
const EXTENSIONS_HANDLER_ID: &str = "app.chain.transfer.TransferChain.handle_config_changed";
/// 刮削的事件处理器标识。
const SCRAPE_HANDLER_ID: &str = "app.chain.scraping.ScrapingChain.scrape_metadata_event";
/// 整理判定文件类型用的扩展名配置（Python `TransferChain.CONFIG_WATCH`）。
const EXTENSION_KEYS: [&str; 3] = ["RMT_MEDIAEXT", "RMT_SUBEXT", "RMT_AUDIOEXT"];

/// 内存中的 `Directories`、`Storages` 系统配置。
#[derive(Debug, Default)]
pub struct SystemConfigCache {
    values: RwLock<(Value, Value)>,
    /// 刷新逐个执行：先开始的刷新不会用旧值盖掉后保存的配置
    refreshing: tokio::sync::Mutex<()>,
}

impl SystemConfigCache {
    /// 从数据库重新读取；读取失败时保留旧值并返回错误文本。
    pub async fn refresh(&self, service: &AuthService) -> Result<(), String> {
        let _refreshing = self.refreshing.lock().await;
        let directories = system_config(service, "Directories")
            .await
            .map_err(|error| error.message)?;
        let storages = system_config(service, "Storages")
            .await
            .map_err(|error| error.message)?;
        *self.values.write().unwrap_or_else(PoisonError::into_inner) = (directories, storages);
        Ok(())
    }
}

impl MonitorConfigSource for SystemConfigCache {
    fn directories(&self) -> Value {
        self.values
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .clone()
    }

    fn storages(&self) -> Value {
        self.values
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .1
            .clone()
    }
}

/// 监控告警放入网页实时消息（Python `MessageHelper().put(message, title="目录监控")`）。
#[derive(Debug, Clone)]
struct MonitorMessages(SystemMessages);

impl MessageSink for MonitorMessages {
    fn put(&self, message: &str, title: &str) {
        warn!("【{title}】{message}");
        self.0.put(SystemMessage::plugin(title, message));
    }
}

/// 装配并启动目录监控（Python `init_monitor`：`Monitor()` 构造即启动一代监控）。
///
/// # Errors
///
/// 快照缓存目录无法创建或当前可执行文件路径不可读。
async fn start(
    service: &Arc<AuthService>,
    storage: &Arc<LocalStorage>,
    flow: &Arc<TransferFlow>,
    messages: SystemMessages,
) -> std::io::Result<(Arc<Monitor>, Arc<SystemConfigCache>)> {
    let config = Arc::new(SystemConfigCache::default());
    if let Err(error) = config.refresh(service).await {
        warn!("读取目录监控配置失败：{error}");
    }
    let handle = Arc::clone(service.settings_handle());
    let settings: SettingsProvider = Arc::new(move || {
        MonitorSettings::from_settings(&handle.read().unwrap_or_else(PoisonError::into_inner))
    });
    let handle = Arc::clone(service.settings_handle());
    let max_failed_retries = Arc::new(move || {
        handle
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .transfer_max_failed_retries
    });
    let cache_path = service.settings().cache_path();
    let files: Arc<dyn MonitorFiles> = storage.fs().clone();
    let wall = system_wall_clock();
    let monotonic = system_monotonic_clock();
    let local = Arc::clone(storage);
    let storages = Arc::clone(&config);
    let resolver = Arc::new(move |reference: &str| {
        let records = mp_storage::instances::storages(&storages.storages()).unwrap_or_default();
        mp_storage::instances::resolve_storage(&records, reference)
            .is_local()
            .then(|| Arc::clone(&local))
    });
    let source: Arc<dyn MonitorConfigSource> = config.clone();
    let monitor = Monitor::new(MonitorDeps {
        settings: settings.clone(),
        config: source.clone(),
        history: Arc::new(DbHistoryGate::new(
            service.pool().clone(),
            max_failed_retries,
            source.clone(),
        )),
        admission: Arc::new(FlowIntake::new(Arc::clone(flow))),
        media_types: Arc::new(DirectoryMediaTypes::new(source)),
        files: files.clone(),
        snapshots: Arc::new(StorageSnapshotSource::new(resolver)),
        snapshot_cache: Arc::new(FileSnapshotCache::from_cache_path(&cache_path)?),
        watchers: Arc::new(NotifyWatcherFactory::new(
            files,
            settings,
            monotonic.clone(),
            wall.clone(),
        )),
        host: Arc::new(SystemHost),
        prober: Arc::new(FsProxyProber::current_exe()?),
        messages: Arc::new(MonitorMessages(messages)),
        wall,
        monotonic,
        timing: MonitorTiming::default(),
    });
    monitor
        .init(Duration::from_secs_f64(RELOAD_STOP_TIMEOUT))
        .await;
    Ok((monitor, config))
}

/// 配置变更事件里的键（`ConfigChangeEventData.key` 为字符串或字符串集合）。
pub fn changed_keys(event: &Event) -> Vec<String> {
    match event.event_data.get("key") {
        Some(Value::String(key)) => vec![key.clone()],
        Some(Value::Array(keys)) => keys
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// 登记配置热重载：变更键与 [`CONFIG_WATCH`] 相交时刷新系统配置并重建监控。
fn register_reload(
    bus: &EventBus,
    service: Arc<AuthService>,
    monitor: Arc<Monitor>,
    config: Arc<SystemConfigCache>,
) {
    let handler = EventHandler::asynchronous(HANDLER_ID, move |event| {
        let mut keys: Vec<String> = changed_keys(event)
            .into_iter()
            .filter(|key| CONFIG_WATCH.contains(&key.as_str()))
            .collect();
        keys.sort();
        keys.dedup();
        let service = Arc::clone(&service);
        let monitor = Arc::clone(&monitor);
        let config = Arc::clone(&config);
        Box::pin(async move {
            if keys.is_empty() {
                return Ok(());
            }
            info!("配置 {} 变更，重载 目录监控...", keys.join(", "));
            if let Err(error) = config.refresh(&service).await {
                warn!("读取目录监控配置失败：{error}");
            }
            monitor.on_config_changed().await;
            Ok(())
        })
    })
    .with_class("app.monitor.monitor.Monitor");
    bus.add_listener(EventType::ConfigChanged, handler, None);
}

/// 登记媒体扩展名的热重载（Python `TransferChain.on_config_changed`）。整理线程数 `TRANSFER_THREADS` 只在启动时
/// 生效。
fn register_extensions(
    bus: &EventBus,
    service: Arc<AuthService>,
    flow: Arc<TransferFlow>,
    effects: Arc<TransferResultEffects>,
) {
    let handler = EventHandler::blocking(EXTENSIONS_HANDLER_ID, move |event| {
        let keys = changed_keys(event);
        if keys.iter().any(|key| key == "TRANSFER_THREADS") {
            warn!("TRANSFER_THREADS 已保存，重启后生效");
        }
        if keys
            .iter()
            .any(|key| EXTENSION_KEYS.contains(&key.as_str()))
        {
            info!("媒体扩展名配置变更，重载 整理工作流...");
            let settings = service.settings();
            flow.set_file_rules(FileRules::from_settings(&settings));
            effects.set_extensions(ResultExtensions::from_settings(&settings));
        }
        Ok(())
    })
    .with_class("app.chain.transfer.TransferChain");
    bus.add_listener(EventType::ConfigChanged, handler, None);
}

/// 登记整理后的自动刮削：事件逐个处理，与手动刮削共用刮削链的组装、目录占用与停机状态。
///
/// 刮削失败只记日志，不影响整理结果；停机时中断，未处理的事件不保留（Python 相同）。
fn register_scraping(bus: &EventBus, state: AppState, service: Arc<AuthService>) {
    let turn = Arc::new(tokio::sync::Mutex::new(()));
    let handler = EventHandler::asynchronous(SCRAPE_HANDLER_ID, move |event| {
        let (state, service) = (state.clone(), Arc::clone(&service));
        let turn = Arc::clone(&turn);
        let payload = event.event_data.clone();
        Box::pin(async move {
            let _turn = turn.lock().await;
            mp_api::scraping::scrape_event(&state, &service, &payload)
                .await
                .map_err(|error| HandlerError::new(format!("整理后刮削失败：{}", error.message)))
        })
    })
    .with_class("app.chain.scraping.ScrapingChain");
    bus.add_listener(EventType::MetadataScrape, handler, None);
}

/// 运行中的整理工作流与目录监控。
pub struct TransferRuntime {
    flow: Arc<TransferFlow>,
    monitor: Arc<Monitor>,
    followup: TransferResultFollowup,
}

impl TransferRuntime {
    /// 组合并启动整理队列与目录监控，登记目录监控的配置热重载。
    ///
    /// # Errors
    ///
    /// 分类运行时组合失败、快照缓存目录无法创建或当前可执行文件路径不可读。
    pub async fn start(
        state: &AppState,
        service: &Arc<AuthService>,
        storage: &Arc<LocalStorage>,
        bus: &EventBus,
        messenger: &Messenger,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let hooks = mp_api::transfer_flow::result_hooks(
            state,
            service,
            Arc::new(messenger.clone()),
            Some(Arc::new(TokioDebounceLoop::new(
                tokio::runtime::Handle::current(),
            ))),
        )
        .map_err(|error| error.message)?;
        let flow = mp_api::transfer_flow::compose(state, service, hooks.settlement())
            .await
            .map_err(|error| error.message)?;
        // 下载器联动（#59）：定时整理与结算后的打标签、删种、源空目录清理；整理前先核对待确认下载（#57）
        // 并把刚确认的任务结算到订阅（#80）。
        let mut link = DownloaderLink::new(state.downloader(service).await.map_err(|e| e.message)?);
        link.messenger = Arc::new(messenger.clone());
        let (owner, auth) = (state.clone(), Arc::clone(service));
        link.pending = Some(Arc::new(move || {
            let (owner, auth) = (owner.clone(), Arc::clone(&auth));
            Box::pin(async move {
                let chain = owner
                    .subscribe_chain_with_library(&auth)
                    .await
                    .map_err(|error| error.message)?;
                chain
                    .reconcile_pending_downloads(None, None)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
        }));
        flow.set_downloader_link(link);
        state.set_transfer_flow(flow.clone());
        register_scraping(bus, state.clone(), Arc::clone(service));
        let threads = usize::try_from(service.settings().transfer_threads.max(1)).unwrap_or(1);
        flow.start(threads);
        let messages = messenger.service().system().clone();
        let (monitor, config) = start(service, storage, &flow, messages).await?;
        register_reload(bus, Arc::clone(service), monitor.clone(), config);
        register_extensions(bus, Arc::clone(service), Arc::clone(&flow), hooks.effects);
        Ok(Self {
            flow,
            monitor,
            followup: hooks.followup,
        })
    }

    /// 关闭目录监控与整理队列，再发出聚合中的整理通知。
    pub async fn stop(&self) {
        if !self
            .monitor
            .close(Duration::from_secs_f64(LIFECYCLE_CLOSE_TIMEOUT))
            .await
        {
            warn!("目录监控未在 {LIFECYCLE_CLOSE_TIMEOUT} 秒内完全停止");
        }
        if tokio::time::timeout(TRANSFER_STOP_TIMEOUT, self.flow.close())
            .await
            .is_err()
        {
            info!("整理后台服务未在 {TRANSFER_STOP_TIMEOUT:?} 内结束，剩余任务留待下次启动恢复");
            return;
        }
        // worker 全部收敛后才停止通知聚合并发出缓冲通知；超时则保留，供仍在运行的结算继续使用
        // （Python `TransferQueueRuntime.close`）。
        self.followup.close();
        if tokio::time::timeout(NOTICE_FLUSH_TIMEOUT, self.followup.flush())
            .await
            .is_err()
        {
            warn!("整理通知未在 {NOTICE_FLUSH_TIMEOUT:?} 内全部交出");
        }
    }
}

#[cfg(test)]
mod tests;
