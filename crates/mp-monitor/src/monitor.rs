//! 目录监控门面：装配本地/远程监控、健康检查、挂载隔离与生命周期（Python `app/monitor/monitor.py`）。
//!
//! - 启动：读取下载目录配置（按优先级，存储固定为实例 ID），只保留同时有下载目录与媒体库目录且
//!   `monitor_type == "monitor"` 的配置，按「存储 + 下载目录」去重；媒体库目录位于同一存储的监控目录之内时
//!   拒绝监控并通知。本地目录启动 notify 监控线程（模式见 [`crate::syslimits::decide_monitor_mode`]），
//!   失败登记待重试并告警；远程存储按存储合并路径，按上次快照文件数选择轮询间隔。
//! - 健康检查（每 [`WATCHDOG_INTERVAL`] 秒）：只读内存判定监控线程静默失效、退出或已自动重启（告警、
//!   补偿扫描、稳定 [`RECOVERY_STABLE_CYCLES`] 个周期后宣告恢复）；会触碰挂载的动作（重建监控、探测隔离
//!   目录、重试启动失败目录与整理重试队列）全部交给 [`RecoveryExecutor`]，最多等待
//!   [`RECOVERY_TIMEOUT`]。重建超时或上次重建仍未返回的目录转入隔离：暂停一切访问，用可放弃的子进程
//!   周期探测，探测通过后下个周期重建并补扫。
//! - 生命周期：`init` 先等旧一代全部 owner（监控线程、恢复任务、补偿扫描、定时任务）收敛再启动新一代；
//!   `stop`/`close` 在共享截止时间内等待，超时如实报告未收敛并保留句柄；`close` 永久封口，`reopen` 显式开启
//!   新的生命周期。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use indexmap::IndexMap;
use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::config::{self, MonitorConfigSource, MonitorDirectory};
use crate::dispatcher::{
    DispatcherDeps, FileVersion, HistoryGate, MediaTypeSource, MonitorFiles, TransferDispatcher,
    TransferIntake,
};
use crate::paths;
use crate::poller::{RemotePoller, SnapshotSource};
use crate::recovery::{PathProber, RecoveryAction, RecoveryExecutor, RecoveryState};
use crate::settings::SettingsProvider;
use crate::snapshot::{self, Snapshot, SnapshotCache, SnapshotStore, WallClock};
use crate::syslimits::{self, HostProbe};
use crate::ttl::MonotonicClock;
use crate::watcher::{
    DirectoryChangeEvent, POLL_DELAY_NETWORK_MS, RESTART_BACKOFF, STALL_TIMEOUT, StartError,
    WatchCallback, WatcherFactory, WatcherHandle,
};

/// 配置重载监听的键：目录、存储配置，以及只在监控线程创建时读取的两个环境变量。
pub const CONFIG_WATCH: [&str; 4] = [
    "Directories",
    "Storages",
    "MONITOR_NETWORK_FAST_MODE",
    "MONITOR_POLL_DELAY_NETWORK",
];
/// 健康检查间隔（秒）。
pub const WATCHDOG_INTERVAL: u64 = 60;
/// 连续多少个健康检查周期无新增重启后宣告恢复。
pub const RECOVERY_STABLE_CYCLES: u64 = 5;
/// 补偿扫描的时间回溯余量（秒）。
pub const COMPENSATION_MARGIN: f64 = 60.0;
/// 内部退避重启的停摆回溯窗口（秒）：健康检查周期 + 最长退避 + 余量。
#[allow(clippy::cast_precision_loss)]
pub const RESTART_STALL_LOOKBACK: f64 = WATCHDOG_INTERVAL as f64
    + RESTART_BACKOFF[RESTART_BACKOFF.len() - 1] as f64
    + COMPENSATION_MARGIN;
/// 单次补偿扫描最多送入整理的文件数。
pub const MAX_COMPENSATION_FILES: usize = 2000;
/// 单个健康检查周期内恢复动作的最长等待秒数。
pub const RECOVERY_TIMEOUT: u64 = WATCHDOG_INTERVAL / 2;
/// 隔离目录的挂载探测超时秒数。
pub const MOUNT_PROBE_TIMEOUT: u64 = 10;
/// 重建动作的 key 前缀。
pub const REBUILD_KEY_PREFIX: &str = "rebuild:";
/// 探测动作的 key。
pub const PROBE_KEY: &str = "probe";
/// 重试驱动动作的 key。
pub const PENDING_KEY: &str = "pending";
/// 配置重载时等待旧 owner 收敛的秒数。
pub const RELOAD_STOP_TIMEOUT: f64 = 30.0;
/// 应用关闭时等待全部 owner 收敛的秒数。
pub const LIFECYCLE_CLOSE_TIMEOUT: f64 = 90.0;
/// 消息标题。
pub const MESSAGE_TITLE: &str = "目录监控";
/// 单个文件放弃自动重试的消息标题。
pub const ABANDONED_TITLE: &str = "目录监控已暂停单个文件";

/// 用户消息（Python `MessageHelper().put(message, title=…)`）。
pub trait MessageSink: Send + Sync {
    /// 推送一条消息。
    fn put(&self, message: &str, title: &str);
}

/// 时间参数（测试缩短）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorTiming {
    /// 健康检查间隔。
    pub watchdog_interval: Duration,
    /// 恢复动作最长等待。
    pub recovery_timeout: Duration,
    /// 挂载探测超时。
    pub mount_probe_timeout: Duration,
    /// 同一轮恢复中，重试驱动最多等待其他恢复动作结束的时长（契约回放固定执行顺序用；生产为 0，
    /// 与 Python 一样各动作完全并发）。
    pub pending_settle: Duration,
}

impl Default for MonitorTiming {
    fn default() -> Self {
        Self {
            watchdog_interval: Duration::from_secs(WATCHDOG_INTERVAL),
            recovery_timeout: Duration::from_secs(RECOVERY_TIMEOUT),
            mount_probe_timeout: Duration::from_secs(MOUNT_PROBE_TIMEOUT),
            pending_settle: Duration::ZERO,
        }
    }
}

/// 目录监控的依赖。
#[derive(Clone)]
pub struct MonitorDeps {
    /// 运行配置。
    pub settings: SettingsProvider,
    /// 系统配置（目录与存储）。
    pub config: Arc<dyn MonitorConfigSource>,
    /// 整理历史查重闸。
    pub history: Arc<dyn HistoryGate>,
    /// 整理准入。
    pub admission: Arc<dyn TransferIntake>,
    /// 目录媒体类型。
    pub media_types: Arc<dyn MediaTypeSource>,
    /// 挂载访问（可强杀子进程）。
    pub files: Arc<dyn MonitorFiles>,
    /// 远程存储快照。
    pub snapshots: Arc<dyn SnapshotSource>,
    /// 快照缓存。
    pub snapshot_cache: Arc<dyn SnapshotCache>,
    /// 本地监控工厂。
    pub watchers: Arc<dyn WatcherFactory>,
    /// 宿主机信息。
    pub host: Arc<dyn HostProbe>,
    /// 挂载探测。
    pub prober: Arc<dyn PathProber>,
    /// 用户消息。
    pub messages: Arc<dyn MessageSink>,
    /// 墙钟。
    pub wall: WallClock,
    /// 单调时钟（去重缓存）。
    pub monotonic: MonotonicClock,
    /// 时间参数。
    pub timing: MonitorTiming,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingLocal {
    mon_path: PathBuf,
    monitor_mode: String,
    attempts: u64,
    skip_cycles: u64,
}

struct Isolated {
    watcher: Arc<dyn WatcherHandle>,
    since: f64,
    failures: u64,
}

struct Job {
    id: String,
    interval: Arc<AtomicU64>,
    stop: Arc<Notify>,
    stopped: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

#[derive(Default)]
struct State {
    watchers: Vec<Arc<dyn WatcherHandle>>,
    retired: Vec<Arc<dyn WatcherHandle>>,
    pending_locals: Vec<PendingLocal>,
    alerted: HashMap<String, String>,
    restart_marks: HashMap<String, u64>,
    stable_cycles: HashMap<String, u64>,
    isolated: IndexMap<String, Isolated>,
    pending_rebuild: IndexMap<String, Arc<dyn WatcherHandle>>,
    jobs: Vec<Job>,
    compensations: Vec<JoinHandle<()>>,
}

/// 监控状态摘要（测试与诊断用）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MonitorStatus {
    /// 运行中的本地监控目录。
    pub watchers: Vec<String>,
    /// 等待退出的旧监控数。
    pub retired: usize,
    /// 启动失败待重试的目录（路径、模式、失败次数、剩余跳过周期）。
    pub pending_locals: Vec<(String, String, u64, u64)>,
    /// 已告警目录及阶段（按路径排序）。
    pub alerted: Vec<(String, String)>,
    /// 隔离中的目录与探测失败次数。
    pub isolated: Vec<(String, u64)>,
    /// 探测通过、等待重建的目录。
    pub pending_rebuild: Vec<String>,
    /// 定时任务（ID 与间隔秒数）。
    pub jobs: Vec<(String, u64)>,
}

/// 目录监控门面（Python `Monitor`）。
pub struct Monitor {
    deps: MonitorDeps,
    dispatcher: Arc<TransferDispatcher>,
    poller: Arc<RemotePoller>,
    store: Arc<SnapshotStore>,
    recovery: RecoveryExecutor,
    lifecycle: tokio::sync::Mutex<()>,
    work_stop: AtomicBool,
    shutdown: AtomicBool,
    closed: AtomicBool,
    state: Mutex<State>,
    callback: Mutex<Option<Arc<dyn WatchCallback>>>,
}

impl std::fmt::Debug for Monitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Monitor").finish_non_exhaustive()
    }
}

/// 回调给监控线程的适配器：在监控线程里同步执行门面的异步处理。
struct ThreadCallback {
    monitor: Weak<Monitor>,
    handle: tokio::runtime::Handle,
}

impl WatchCallback for ThreadCallback {
    fn event_handler(
        &self,
        event: &DirectoryChangeEvent,
        text: &str,
        event_path: &Path,
        file_size: u64,
    ) {
        if let Some(monitor) = self.monitor.upgrade() {
            self.handle
                .block_on(monitor.event_handler(event, text, event_path, Some(file_size)));
        }
    }

    fn event_unreadable(&self, event_path: &Path) {
        if let Some(monitor) = self.monitor.upgrade() {
            monitor.event_unreadable(event_path);
        }
    }

    fn event_unstable(&self, event_path: &Path) {
        if let Some(monitor) = self.monitor.upgrade() {
            monitor.event_unstable(event_path);
        }
    }

    fn event_stable(&self, event_path: &Path) {
        if let Some(monitor) = self.monitor.upgrade() {
            monitor.event_stable(event_path);
        }
    }
}

fn show(path: &Path) -> String {
    paths::posix(path)
}

/// 恢复动作结束（含被取消）时递减未完成数。
struct SettleGuard(Arc<tokio::sync::watch::Sender<usize>>);

impl Drop for SettleGuard {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n = n.saturating_sub(1));
    }
}

fn same(a: &Arc<dyn WatcherHandle>, b: &Arc<dyn WatcherHandle>) -> bool {
    Arc::ptr_eq(a, b)
}

impl Monitor {
    /// 装配分发器、快照存储与轮询器（尚未启动；调用 [`Self::init`] 启动第一代监控）。
    #[must_use]
    pub fn new(deps: MonitorDeps) -> Arc<Self> {
        Arc::new_cyclic(|weak: &Weak<Self>| {
            let messages = deps.messages.clone();
            let abandoned = Arc::new(move |storage: &str, event_path: &Path, reason: &str| {
                messages.put(
                    &format!(
                        "文件：{}\n存储：{storage}\n原因：{reason}\n当前状态：已停止自动重试。请修复挂载、数据库或文件访问问题后，从文件管理中手动整理该文件，或重新保存目录监控配置触发补偿扫描。",
                        show(event_path)
                    ),
                    ABANDONED_TITLE,
                );
            });
            let dispatcher = Arc::new(TransferDispatcher::new(
                DispatcherDeps {
                    settings: deps.settings.clone(),
                    history: deps.history.clone(),
                    admission: deps.admission.clone(),
                    files: deps.files.clone(),
                    media_types: deps.media_types.clone(),
                    clock: deps.monotonic.clone(),
                },
                Some(abandoned),
            ));
            let store = Arc::new(SnapshotStore::new(
                deps.snapshot_cache.clone(),
                deps.wall.clone(),
            ));
            let messages = deps.messages.clone();
            let alert = Arc::new(move |storage: &str, message: &str| {
                warn!("[{storage}] {message}");
                messages.put(message, MESSAGE_TITLE);
            });
            let poller = Arc::new(RemotePoller::new(
                store.clone(),
                dispatcher.clone(),
                deps.snapshots.clone(),
                Some(alert),
            ));
            let callback: Option<Arc<dyn WatchCallback>> =
                tokio::runtime::Handle::try_current().ok().map(|handle| {
                    Arc::new(ThreadCallback {
                        monitor: weak.clone(),
                        handle,
                    }) as Arc<dyn WatchCallback>
                });
            Self {
                deps,
                dispatcher,
                poller,
                store,
                recovery: RecoveryExecutor::new(),
                lifecycle: tokio::sync::Mutex::new(()),
                work_stop: AtomicBool::new(false),
                shutdown: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                state: Mutex::new(State::default()),
                callback: Mutex::new(callback),
            }
        })
    }

    /// 替换交给监控线程的回调（测试用）。
    pub fn set_watch_callback(&self, callback: Arc<dyn WatchCallback>) {
        *self.callback.lock().unwrap_or_else(PoisonError::into_inner) = Some(callback);
    }

    fn watch_callback(&self) -> Option<Arc<dyn WatchCallback>> {
        self.callback
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 分发器。
    #[must_use]
    pub fn dispatcher(&self) -> &Arc<TransferDispatcher> {
        &self.dispatcher
    }

    /// 快照存储。
    #[must_use]
    pub fn store(&self) -> &Arc<SnapshotStore> {
        &self.store
    }

    /// 当前一代是否仍接受工作。
    #[must_use]
    pub fn accepting_work(&self) -> bool {
        !self.work_stop.load(Ordering::SeqCst) && !self.shutdown.load(Ordering::SeqCst)
    }

    /// 是否已被应用生命周期永久封口。
    #[must_use]
    pub fn lifecycle_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.shutdown.load(Ordering::SeqCst)
    }

    /// 状态摘要。
    #[must_use]
    pub fn status(&self) -> MonitorStatus {
        let state = self.lock();
        let mut alerted: Vec<(String, String)> = state
            .alerted
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        alerted.sort();
        MonitorStatus {
            watchers: state
                .watchers
                .iter()
                .map(|w| show(w.watch_path()))
                .collect(),
            retired: state.retired.len(),
            pending_locals: state
                .pending_locals
                .iter()
                .map(|p| {
                    (
                        show(&p.mon_path),
                        p.monitor_mode.clone(),
                        p.attempts,
                        p.skip_cycles,
                    )
                })
                .collect(),
            alerted,
            isolated: state
                .isolated
                .iter()
                .map(|(k, v)| (k.clone(), v.failures))
                .collect(),
            pending_rebuild: state.pending_rebuild.keys().cloned().collect(),
            jobs: state
                .jobs
                .iter()
                .map(|j| (j.id.clone(), j.interval.load(Ordering::SeqCst)))
                .collect(),
        }
    }

    /// 当前登记的本地监控实例（诊断与测试用）。
    #[must_use]
    pub fn watcher_handles(&self) -> Vec<Arc<dyn WatcherHandle>> {
        self.lock().watchers.clone()
    }

    /// 仍在运行的恢复动作数量。
    #[must_use]
    pub fn running_recoveries(&self) -> usize {
        self.recovery.running()
    }

    /// 等待已启动的补偿扫描结束（最多 `timeout`）。
    pub async fn join_compensations(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        let tasks: Vec<JoinHandle<()>> = self.lock().compensations.drain(..).collect();
        let mut alive = Vec::new();
        for mut task in tasks {
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                alive.push(task);
            }
        }
        self.lock().compensations.extend(alive);
    }

    // ---------------------------------------------------------------- 快照门面

    /// 存储引用（实例 ID 或旧类型别名）对应的实例 ID（Python `storage_module_invocation` 在调用入口
    /// 按当前存储配置固定身份；未知引用原样使用）。
    fn storage_id(&self, storage: &str) -> String {
        config::storage_snapshot(&self.deps.config.storages())
            .references()
            .get(storage)
            .cloned()
            .unwrap_or_else(|| storage.to_owned())
    }

    /// 保存快照。
    pub fn save_snapshot(
        &self,
        storage: &str,
        snapshot: &Snapshot,
        file_count: usize,
        last_snapshot_time: Option<&Value>,
    ) -> bool {
        self.store.save(
            &self.storage_id(storage),
            snapshot,
            file_count,
            last_snapshot_time,
            None,
        )
    }

    /// 加载快照。
    #[must_use]
    pub fn load_snapshot(&self, storage: &str) -> Option<serde_json::Map<String, Value>> {
        self.store.load(&self.storage_id(storage))
    }

    /// 重置快照。
    pub fn reset_snapshot(&self, storage: &str) -> bool {
        self.store.reset(&self.storage_id(storage))
    }

    /// 强制全量扫描。
    pub async fn force_full_scan(&self, storage: &str, mon_path: &Path) -> bool {
        if !self.accepting_work() {
            return false;
        }
        self.poller.force_full_scan(storage, mon_path).await
    }

    // ---------------------------------------------------------------- 生命周期

    /// 配置变化时重建监控；生命周期封口后忽略。
    pub async fn on_config_changed(self: &Arc<Self>) {
        if self.shutdown.load(Ordering::SeqCst) {
            info!("目录监控已进入生命周期封口，忽略配置热更新");
            return;
        }
        self.init(Duration::from_secs_f64(RELOAD_STOP_TIMEOUT))
            .await;
    }

    /// 在旧 owner 收敛后启动一代监控。
    pub async fn init(self: &Arc<Self>, timeout: Duration) -> bool {
        if self.shutdown.load(Ordering::SeqCst) {
            info!("目录监控生命周期已关闭，跳过启动");
            return false;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let Ok(_guard) = tokio::time::timeout_at(deadline, self.lifecycle.lock()).await else {
            error!(
                "目录监控未在 {:.1} 秒内取得重载所有权",
                timeout.as_secs_f64()
            );
            return false;
        };
        if self.shutdown.load(Ordering::SeqCst) {
            return false;
        }
        if !self.stop_owned(deadline, false).await {
            error!("旧目录监控 owner 未收敛，取消本次配置热更新");
            return false;
        }
        if self.shutdown.load(Ordering::SeqCst) {
            return false;
        }
        if !self.recovery.reopen() {
            error!("目录监控恢复线程仍未退出，取消本次配置热更新");
            return false;
        }
        if self.shutdown.load(Ordering::SeqCst) {
            self.recovery.request_stop();
            return false;
        }
        self.work_stop.store(false, Ordering::SeqCst);
        self.initialize_monitors(deadline).await
    }

    #[allow(clippy::too_many_lines)]
    async fn initialize_monitors(self: &Arc<Self>, deadline: tokio::time::Instant) -> bool {
        if !self.accepting_work() {
            return false;
        }
        let storages_value = self.deps.config.storages();
        let storage_snapshot = config::storage_snapshot(&storages_value);
        let monitor_dirs: Vec<MonitorDirectory> =
            config::download_dirs(&self.deps.config.directories())
                .into_iter()
                .map(|d| config::bind_directory(&storage_snapshot, d))
                .collect();
        self.store
            .configure_storage_aliases(storage_snapshot.legacy_snapshot_aliases());
        if monitor_dirs.is_empty() {
            info!("未找到任何目录监控配置");
            return true;
        }

        let mut valid = Vec::new();
        for dir in monitor_dirs {
            let download = dir.conf.download_path.clone().unwrap_or_default();
            if download.is_empty() || dir.conf.library_path.as_deref().is_none_or(str::is_empty) {
                warn!("跳过监控配置 {download}：未设置媒体库目录");
                continue;
            }
            if dir.is_music() {
                info!("跳过监控配置 {download}：不处理音乐目录");
                continue;
            }
            if dir.conf.monitor_type.as_deref() != Some("monitor") {
                debug!(
                    "跳过监控配置 {download}：监控类型为 {}",
                    dir.conf.monitor_type.as_deref().unwrap_or("None")
                );
                continue;
            }
            valid.push(dir);
        }
        let mut deduped: IndexMap<String, MonitorDirectory> = IndexMap::new();
        for dir in valid {
            let download = dir.conf.download_path.clone().unwrap_or_default();
            let key = format!("{}_{download}", dir.storage());
            if deduped.contains_key(&key) {
                warn!(
                    "监控配置重复，忽略后一条: {download}（媒体库 {}）",
                    dir.conf.library_path.as_deref().unwrap_or_default()
                );
                continue;
            }
            deduped.insert(key, dir);
        }
        let monitor_dirs: Vec<MonitorDirectory> = deduped.into_values().collect();
        info!("找到 {} 个目录监控配置", monitor_dirs.len());

        let mut remote: IndexMap<String, Vec<PathBuf>> = IndexMap::new();
        let mut local_started = 0_usize;
        let mut local_failed = 0_usize;
        for dir in &monitor_dirs {
            if !self.accepting_work() {
                self.abort_interrupted_startup().await;
                return false;
            }
            let mon_path = mp_storage::pathutil::py_path(
                dir.conf.download_path.as_deref().unwrap_or_default(),
            );
            let target =
                mp_storage::pathutil::py_path(dir.conf.library_path.as_deref().unwrap_or_default());
            let library_storage = dir
                .conf
                .library_storage
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| dir.storage());
            if dir.storage() == library_storage
                && mp_storage::pathutil::is_relative_to(&target, &mon_path)
            {
                warn!(
                    "{} 是监控目录 {} 的子目录，无法监控！",
                    show(&target),
                    show(&mon_path)
                );
                self.deps.messages.put(
                    &format!(
                        "{} 是监控目录 {} 的子目录，无法监控",
                        show(&target),
                        show(&mon_path)
                    ),
                    MESSAGE_TITLE,
                );
                continue;
            }
            let storage = dir.storage().to_owned();
            if storage == "local" {
                if self
                    .start_local_monitor(&mon_path, dir.effective_mode())
                    .await
                {
                    local_started += 1;
                } else {
                    local_failed += 1;
                }
            } else {
                remote.entry(storage).or_default().push(mon_path);
            }
        }

        for (storage, paths) in &remote {
            if !self.accepting_work() {
                self.abort_interrupted_startup().await;
                return false;
            }
            let data = self.store.load(storage);
            let current = data.as_ref().is_some_and(|d| {
                d.get("version")
                    .is_some_and(|v| crate::pyval::eq(v, &Value::from(snapshot::VERSION)))
            });
            let file_count = if current {
                data.as_ref()
                    .and_then(|d| d.get("file_count"))
                    .map_or(0, file_count_value)
            } else {
                0
            };
            let interval = snapshot::adjust_interval(file_count);
            for path in paths {
                info!("正在启动远程目录监控: {} [{storage}]", show(path));
            }
            info!(
                "*** 重要提示：远程目录监控只处理新增和修改的文件，不会处理监控启动前已存在的文件 ***"
            );
            if data.is_some() && !current {
                info!("检测到旧版远程快照，将在首次轮询后重新校准: {storage}");
            }
            info!("上次快照文件数量: {file_count}, 监控间隔: {interval}分钟");
            self.add_poll_job(storage.clone(), paths.clone(), interval * 60);
            info!("✓ 远程目录监控已启动: [间隔: {interval}分钟]");
        }

        if local_started > 0 || local_failed > 0 || !remote.is_empty() {
            self.add_watchdog_job();
            info!(
                "✓ 目录监控健康检查已启动: [间隔: {}秒]",
                self.deps.timing.watchdog_interval.as_secs()
            );
        }
        if !self.accepting_work() {
            self.abort_interrupted_startup().await;
            return false;
        }
        let _ = deadline;
        let remote_count: usize = remote.values().map(Vec::len).sum();
        let failed = if local_failed > 0 {
            format!("、{local_failed} 个失败（将自动退避重试）")
        } else {
            String::new()
        };
        let summary = format!(
            "目录监控启动完成: 本地监控 {local_started} 个成功{failed}，远程监控 {remote_count} 个"
        );
        if local_failed > 0 {
            warn!("{summary}");
        } else {
            info!("{summary}");
        }
        true
    }

    fn add_job(
        &self,
        id: String,
        interval_secs: u64,
        run: Arc<dyn Fn() -> crate::dispatcher::BoxFuture<'static, ()> + Send + Sync>,
    ) {
        let interval = Arc::new(AtomicU64::new(interval_secs));
        let stop = Arc::new(Notify::new());
        let stopped = Arc::new(AtomicBool::new(false));
        let handle = {
            let interval = interval.clone();
            let stop = stop.clone();
            let stopped = stopped.clone();
            tokio::spawn(async move {
                loop {
                    let wait = Duration::from_secs(interval.load(Ordering::SeqCst));
                    tokio::select! {
                        () = tokio::time::sleep(wait) => {}
                        () = stop.notified() => return,
                    }
                    if stopped.load(Ordering::SeqCst) {
                        return;
                    }
                    run().await;
                }
            })
        };
        let mut state = self.lock();
        state.jobs.retain(|j| {
            if j.id == id {
                j.stopped.store(true, Ordering::SeqCst);
                j.stop.notify_one();
                j.handle.abort();
                false
            } else {
                true
            }
        });
        state.jobs.push(Job {
            id,
            interval,
            stop,
            stopped,
            handle,
        });
    }

    fn add_poll_job(self: &Arc<Self>, storage: String, paths: Vec<PathBuf>, interval_secs: u64) {
        let weak = Arc::downgrade(self);
        let id = format!("monitor_{storage}");
        let run = Arc::new(move || {
            let weak = weak.clone();
            let storage = storage.clone();
            let paths = paths.clone();
            Box::pin(async move {
                if let Some(monitor) = weak.upgrade() {
                    monitor.polling_observer(&storage, &paths).await;
                }
            }) as crate::dispatcher::BoxFuture<'static, ()>
        });
        self.add_job(id, interval_secs, run);
    }

    fn add_watchdog_job(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let run = Arc::new(move || {
            let weak = weak.clone();
            Box::pin(async move {
                if let Some(monitor) = weak.upgrade() {
                    monitor.watchdog().await;
                }
            }) as crate::dispatcher::BoxFuture<'static, ()>
        });
        self.add_job(
            "monitor_watchdog".to_owned(),
            self.deps.timing.watchdog_interval.as_secs().max(1),
            run,
        );
    }

    /// 重新打开已永久封口的生命周期（旧 owner 必须已收敛）。
    pub async fn reopen(self: &Arc<Self>, timeout: Duration) -> bool {
        if !self.lifecycle_closed() {
            return true;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let Ok(_guard) = tokio::time::timeout_at(deadline, self.lifecycle.lock()).await else {
            error!("旧目录监控生命周期仍在收尾，无法重新开启");
            return false;
        };
        if !self.stop_owned(deadline, true).await {
            error!("旧目录监控 owner 仍未收敛，无法重新开启");
            return false;
        }
        if !self.recovery.reopen() {
            error!("旧目录监控恢复线程仍存活，无法重新开启");
            return false;
        }
        self.closed.store(false, Ordering::SeqCst);
        self.shutdown.store(false, Ordering::SeqCst);
        true
    }

    async fn abort_interrupted_startup(self: &Arc<Self>) {
        info!("目录监控启动期间收到关闭请求，正在回收本次已创建 owner");
        let close = self.shutdown.load(Ordering::SeqCst);
        self.stop_owned(
            tokio::time::Instant::now() + Duration::from_secs_f64(RELOAD_STOP_TIMEOUT),
            close,
        )
        .await;
    }

    /// 临时停止全部监控 owner（配置热重载用）。
    pub async fn stop(self: &Arc<Self>, timeout: Duration) -> bool {
        self.stop_with_budget(timeout, false).await
    }

    /// 永久封口当前生命周期并等待全部 owner。
    pub async fn close(self: &Arc<Self>, timeout: Duration) -> bool {
        self.stop_with_budget(timeout, true).await
    }

    async fn stop_with_budget(self: &Arc<Self>, timeout: Duration, close: bool) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        // 先封住工作入口再等待锁，阻塞中的配置重载解冻后只能清理。
        self.work_stop.store(true, Ordering::SeqCst);
        if close {
            self.shutdown.store(true, Ordering::SeqCst);
        }
        let Ok(_guard) = tokio::time::timeout_at(deadline, self.lifecycle.lock()).await else {
            error!(
                "目录监控未在 {:.1} 秒内取得停机所有权",
                timeout.as_secs_f64()
            );
            return false;
        };
        self.stop_owned(deadline, close).await
    }

    async fn stop_owned(self: &Arc<Self>, deadline: tokio::time::Instant, close: bool) -> bool {
        self.work_stop.store(true, Ordering::SeqCst);
        if close {
            self.closed.store(true, Ordering::SeqCst);
            self.shutdown.store(true, Ordering::SeqCst);
        }
        self.recovery.request_stop();
        let watchers: Vec<Arc<dyn WatcherHandle>> = {
            let state = self.lock();
            for job in &state.jobs {
                job.stopped.store(true, Ordering::SeqCst);
                job.stop.notify_one();
            }
            state
                .watchers
                .iter()
                .chain(&state.retired)
                .cloned()
                .collect()
        };
        if !watchers.is_empty() {
            info!("正在停止本地目录监控服务...");
        }
        for watcher in &watchers {
            watcher.stop();
        }
        let recovery_converged = self.recovery.close(deadline).await;
        let registered: Vec<Arc<dyn WatcherHandle>> = {
            let state = self.lock();
            state
                .watchers
                .iter()
                .chain(&state.retired)
                .cloned()
                .collect()
        };
        for watcher in &registered {
            watcher.stop();
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            watcher.join(remaining).await;
        }
        let tasks: Vec<JoinHandle<()>> = {
            let mut state = self.lock();
            let mut tasks: Vec<JoinHandle<()>> = state.compensations.drain(..).collect();
            tasks.extend(state.jobs.drain(..).map(|j| j.handle));
            tasks
        };
        let mut alive_tasks = Vec::new();
        for mut task in tasks {
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                alive_tasks.push(task);
            }
        }
        let alive_watchers = registered.iter().filter(|w| w.is_alive()).count();
        let alive_recoveries = self.recovery.running();
        if alive_watchers > 0
            || !alive_tasks.is_empty()
            || alive_recoveries > 0
            || !recovery_converged
        {
            error!(
                "目录监控 owner 未在截止时间内收敛：watcher={alive_watchers}，任务={}，恢复={alive_recoveries}",
                alive_tasks.len()
            );
            self.lock().compensations.extend(alive_tasks);
            return false;
        }
        self.dispatcher.clear_pending();
        {
            let mut state = self.lock();
            let jobs = std::mem::take(&mut state.jobs);
            *state = State {
                jobs,
                ..State::default()
            };
        }
        self.recovery.clear();
        if !watchers.is_empty() {
            info!("本地目录监控服务已停止");
        }
        true
    }

    // ---------------------------------------------------------------- 本地监控

    async fn start_local_monitor(self: &Arc<Self>, mon_path: &Path, monitor_mode: &str) -> bool {
        if !self.accepting_work() {
            return false;
        }
        info!("正在启动本地目录监控: {}", show(mon_path));
        info!("*** 重要提示：目录监控只处理新增和修改的文件，不会处理监控启动前已存在的文件 ***");
        let settings = (self.deps.settings)();
        let decision = syslimits::decide_monitor_mode(
            mon_path,
            monitor_mode,
            settings.network_fast_mode,
            self.deps.host.as_ref(),
            self.deps.files.as_ref(),
        )
        .await;
        info!("监控模式决策: {}", decision.reason);
        let mode_name = if decision.use_polling {
            "兼容模式(轮询)"
        } else {
            "快速模式"
        };
        info!("使用{mode_name}监控 {}", show(mon_path));
        if let Some(count) = decision.file_count {
            info!("监控目录 {} 包含约 {count} 个文件", show(mon_path));
        }
        if !decision.use_polling
            && let Some(limits) = &decision.limits
        {
            for warning in &limits.warnings {
                warn!("系统限制警告: {warning}");
            }
            if limits.max_user_watches > 0
                && let Some(count) = decision.file_count
            {
                #[allow(clippy::cast_precision_loss)]
                let usage = count as f64 / limits.max_user_watches as f64 * 100.0;
                info!(
                    "系统监控资源使用率: {usage:.1}% ({count}/{})",
                    limits.max_user_watches
                );
            }
        }
        let mut poll_delay = None;
        if decision.use_polling && self.deps.host.is_network_filesystem(mon_path) {
            let delay = u64::try_from(settings.poll_delay_network)
                .ok()
                .filter(|d| *d > 0)
                .unwrap_or(POLL_DELAY_NETWORK_MS);
            info!(
                "检测到网络文件系统，轮询扫描间隔调整为 {delay}ms: {}",
                show(mon_path)
            );
            poll_delay = Some(delay);
        }
        let Some(callback) = self.watch_callback() else {
            self.handle_start_failure(
                mon_path,
                monitor_mode,
                &StartError::Other("目录监控需要在异步运行时中启动".to_owned()),
            );
            return false;
        };
        let started = self
            .deps
            .watchers
            .start(
                mon_path.to_path_buf(),
                callback,
                decision.use_polling.then_some(true),
                poll_delay,
            )
            .await;
        let watcher = match started {
            Ok(watcher) => watcher,
            Err(e) => {
                self.handle_start_failure(mon_path, monitor_mode, &e);
                return false;
            }
        };
        {
            let mut state = self.lock();
            if !self.accepting_work() {
                watcher.stop();
                if watcher.is_alive() {
                    state.retired.push(watcher);
                }
                return false;
            }
            state.watchers.push(watcher);
            state.pending_locals.retain(|p| p.mon_path != mon_path);
        }
        self.clear_alert(
            mon_path,
            &format!("本地目录监控已恢复: {} [{mode_name}]", show(mon_path)),
        );
        info!("✓ 本地目录监控已启动: {} [{mode_name}]", show(mon_path));
        true
    }

    fn handle_start_failure(&self, mon_path: &Path, monitor_mode: &str, err: &StartError) {
        if !self.accepting_work() {
            return;
        }
        let message = err.to_string();
        error!("启动本地目录监控失败: {}", show(mon_path));
        error!("错误详情: {message}");
        let lower = message.to_lowercase();
        if lower.contains("inotify") {
            error!("inotify 相关错误，这通常是由于系统监控数量限制导致的");
            error!("解决方案:");
            for tip in syslimits::get_system_optimization_tips() {
                error!("  {tip}");
            }
            error!("执行上述命令后重启 MoviePilot");
        } else if lower.contains("permission") {
            error!("权限错误，请检查 MoviePilot 是否有足够的权限访问监控目录");
        } else if matches!(err, StartError::NotFound(_) | StartError::NotADirectory(_)) {
            error!("监控目录当前不可用，网络存储/FUSE 挂载可能尚未就绪，将自动重试");
        } else if monitor_mode != "compatibility" {
            error!("建议尝试使用兼容模式进行监控");
        }
        {
            let mut state = self.lock();
            if state.pending_locals.iter().all(|p| p.mon_path != mon_path) {
                state.pending_locals.push(PendingLocal {
                    mon_path: mon_path.to_path_buf(),
                    monitor_mode: monitor_mode.to_owned(),
                    attempts: 0,
                    skip_cycles: 0,
                });
            }
        }
        self.send_alert(
            mon_path,
            &format!(
                "启动本地目录监控失败: {}\n错误: {message}\n将自动退避重试",
                show(mon_path)
            ),
            "fault",
        );
    }

    // ---------------------------------------------------------------- 健康检查

    /// 健康检查：只读内存判定监控状态，触碰挂载的恢复动作交给恢复执行器。
    pub async fn watchdog(self: &Arc<Self>) {
        if !self.accepting_work() {
            return;
        }
        let broken = self.check_watchers();
        if !self.accepting_work() {
            return;
        }
        self.drive_recovery(broken).await;
    }

    fn check_watchers(self: &Arc<Self>) -> Vec<Arc<dyn WatcherHandle>> {
        let (watchers, isolated, mut broken) = {
            let mut state = self.lock();
            state.retired.retain(|w| w.is_alive());
            let isolated: Vec<String> = state.isolated.keys().cloned().collect();
            let resumed: Vec<Arc<dyn WatcherHandle>> =
                state.pending_rebuild.drain(..).map(|(_, w)| w).collect();
            (state.watchers.clone(), isolated, resumed)
        };
        for watcher in watchers {
            let path = watcher.watch_path().to_path_buf();
            let key = show(&path);
            if isolated.contains(&key) {
                continue;
            }
            let reason = if watcher.is_stalled() {
                format!(
                    "监控循环超过 {} 秒无任何活动，判定为静默失效",
                    fmt_secs(STALL_TIMEOUT)
                )
            } else if !watcher.is_alive() {
                "监控线程已退出".to_owned()
            } else {
                let count = watcher.restart_count();
                let restarted = {
                    let mut state = self.lock();
                    if count > state.restart_marks.get(&key).copied().unwrap_or(0) {
                        state.restart_marks.insert(key.clone(), count);
                        state.stable_cycles.insert(key.clone(), 0);
                        true
                    } else {
                        let cycles = state.stable_cycles.entry(key.clone()).or_insert(0);
                        *cycles += 1;
                        if *cycles >= RECOVERY_STABLE_CYCLES {
                            drop(state);
                            self.clear_alert(&path, &format!("目录监控已恢复正常: {key}"));
                        }
                        false
                    }
                };
                if restarted {
                    self.send_alert(
                        &path,
                        &format!("目录监控发生错误并已自动重启（累计 {count} 次）: {key}"),
                        "fault",
                    );
                    // 内部退避重启同样是停摆，轮询模式重启会重建基线，停摆期间落地的文件必须补扫。
                    self.start_compensation(&path, (self.deps.wall)() - RESTART_STALL_LOOKBACK);
                }
                continue;
            };
            error!("目录监控异常: {key} - {reason}，正在重建监控线程 ...");
            self.send_alert(
                &path,
                &format!("目录监控异常: {key}\n原因: {reason}\n正在自动重建监控"),
                "fault",
            );
            broken.push(watcher);
        }
        broken
    }

    async fn drive_recovery(self: &Arc<Self>, broken: Vec<Arc<dyn WatcherHandle>>) {
        if !self.accepting_work() {
            return;
        }
        let mut actions: IndexMap<String, RecoveryAction> = IndexMap::new();
        let mut rebuilds: HashMap<String, Arc<dyn WatcherHandle>> = HashMap::new();
        // 其他恢复动作的未完成数（重试驱动按 `pending_settle` 等待它们）。
        let (others_tx, others_rx) = tokio::sync::watch::channel(0_usize);
        let others_tx = Arc::new(others_tx);
        let tracked = |action: RecoveryAction| -> RecoveryAction {
            others_tx.send_modify(|n| *n += 1);
            let guard = SettleGuard(others_tx.clone());
            Box::pin(async move {
                let _guard = guard;
                action.await
            })
        };
        for watcher in broken {
            let key = format!("{REBUILD_KEY_PREFIX}{}", show(watcher.watch_path()));
            rebuilds.insert(key.clone(), watcher.clone());
            let monitor = self.clone();
            actions.insert(
                key,
                tracked(Box::pin(async move {
                    monitor.rebuild_watcher(watcher).await;
                    Ok(())
                })),
            );
        }
        if !self.lock().isolated.is_empty() {
            let monitor = self.clone();
            actions.insert(
                PROBE_KEY.to_owned(),
                tracked(Box::pin(async move {
                    monitor.probe_isolated().await;
                    Ok(())
                })),
            );
        }
        let monitor = self.clone();
        let settle = self.deps.timing.pending_settle;
        let mut others_rx = others_rx;
        actions.insert(
            PENDING_KEY.to_owned(),
            Box::pin(async move {
                if !settle.is_zero() {
                    let _ = tokio::time::timeout(settle, others_rx.wait_for(|n| *n == 0)).await;
                }
                monitor.drive_pending().await;
                Ok(())
            }),
        );
        let results = self
            .recovery
            .run(actions, self.deps.timing.recovery_timeout)
            .await;
        if !self.accepting_work() {
            return;
        }
        for (key, state) in results {
            if state == RecoveryState::Completed {
                continue;
            }
            if let Some(watcher) = rebuilds.get(&key) {
                self.enter_isolation(watcher.clone());
            } else {
                warn!(
                    "目录监控恢复动作未在 {} 秒内完成（{}），将在后续健康检查周期重试: {key}",
                    self.deps.timing.recovery_timeout.as_secs(),
                    state.as_str()
                );
            }
        }
    }

    fn enter_isolation(&self, watcher: Arc<dyn WatcherHandle>) {
        if !self.accepting_work() {
            return;
        }
        let path = watcher.watch_path().to_path_buf();
        let key = show(&path);
        {
            let mut state = self.lock();
            if state.isolated.contains_key(&key) {
                return;
            }
            state.isolated.insert(
                key.clone(),
                Isolated {
                    watcher,
                    since: (self.deps.wall)(),
                    failures: 0,
                },
            );
        }
        error!(
            "目录监控重建在挂载上无响应，判定为挂载级故障，已暂停对该目录的所有访问并转入周期探测: {key}"
        );
        self.send_alert(
            &path,
            &format!(
                "目录监控挂载无响应: {key}\n已暂停对该目录的所有访问，正在周期探测挂载，恢复后将自动重建监控并补扫"
            ),
            "isolated",
        );
    }

    async fn probe_isolated(self: &Arc<Self>) {
        if !self.accepting_work() {
            return;
        }
        let keys: Vec<String> = self.lock().isolated.keys().cloned().collect();
        for key in keys {
            if !self.accepting_work() {
                return;
            }
            let path = PathBuf::from(&key);
            if !self
                .deps
                .prober
                .probe(&path, self.deps.timing.mount_probe_timeout)
                .await
            {
                if !self.accepting_work() {
                    return;
                }
                let failures = {
                    let mut state = self.lock();
                    let Some(entry) = state.isolated.get_mut(&key) else {
                        continue;
                    };
                    entry.failures += 1;
                    (entry.failures, entry.since)
                };
                #[allow(clippy::cast_possible_truncation)]
                let seconds = ((self.deps.wall)() - failures.1) as i64;
                warn!(
                    "挂载探测未通过（累计 {} 次，已隔离 {seconds} 秒），继续隔离: {key}",
                    failures.0
                );
                continue;
            }
            if !self.accepting_work() {
                return;
            }
            let Some(entry) = self.lock().isolated.shift_remove(&key) else {
                continue;
            };
            info!("✓ 挂载探测通过，解除隔离并登记重建: {key}");
            self.clear_alert(
                &path,
                &format!("目录监控挂载已恢复响应，正在重建监控: {key}"),
            );
            // 只登记、不在此处重建：重建可能再次挂死，交给下一周期按目录隔离的重建动作。
            self.lock().pending_rebuild.insert(key, entry.watcher);
        }
    }

    async fn drive_pending(self: &Arc<Self>) {
        if !self.accepting_work() {
            return;
        }
        self.retry_pending_locals().await;
        if self.accepting_work() {
            self.dispatcher.retry_pending().await;
        }
    }

    async fn rebuild_watcher(self: &Arc<Self>, watcher: Arc<dyn WatcherHandle>) {
        if !self.accepting_work() {
            return;
        }
        let path = watcher.watch_path().to_path_buf();
        let key = show(&path);
        // 卡死的线程无法强制回收，只能请求停止后等它自然退出。
        watcher.stop();
        let Some(callback) = self.watch_callback() else {
            return;
        };
        let started = self
            .deps
            .watchers
            .start(
                path.clone(),
                callback,
                watcher.force_polling(),
                Some(watcher.poll_delay_ms()),
            )
            .await;
        let new_watcher = match started {
            Ok(new_watcher) => new_watcher,
            Err(e) => {
                error!("重建目录监控失败: {key} - {e}");
                if !self.accepting_work() {
                    return;
                }
                let mut state = self.lock();
                state.watchers.retain(|w| !same(w, &watcher));
                if watcher.is_alive() {
                    state.retired.push(watcher.clone());
                }
                if state.pending_locals.iter().all(|p| p.mon_path != path) {
                    state.pending_locals.push(PendingLocal {
                        mon_path: path.clone(),
                        monitor_mode: if watcher.force_polling() == Some(true) {
                            "compatibility"
                        } else {
                            "fast"
                        }
                        .to_owned(),
                        attempts: 0,
                        skip_cycles: 0,
                    });
                }
                return;
            }
        };
        let registered = {
            let mut state = self.lock();
            if !self.accepting_work() {
                new_watcher.stop();
                if new_watcher.is_alive() {
                    state.retired.push(new_watcher);
                }
                return;
            }
            let registered = state.watchers.iter().any(|w| same(w, &watcher));
            if registered {
                for slot in &mut state.watchers {
                    if same(slot, &watcher) {
                        *slot = new_watcher.clone();
                    }
                }
                if watcher.is_alive() {
                    state.retired.push(watcher.clone());
                }
            }
            registered
        };
        if !registered {
            warn!("目录监控已由其他路径重建，停止本次重建的冗余监控: {key}");
            new_watcher.stop();
            if new_watcher.is_alive() {
                self.lock().retired.push(new_watcher);
            }
            return;
        }
        {
            let mut state = self.lock();
            state.restart_marks.remove(&key);
            state.stable_cycles.remove(&key);
        }
        info!("✓ 目录监控已重建: {key}");
        self.clear_alert(&path, &format!("目录监控已自动恢复: {key}"));
        self.start_compensation(&path, watcher.last_activity_time());
    }

    fn start_compensation(self: &Arc<Self>, mon_path: &Path, since: f64) {
        if since == 0.0 {
            debug!("监控无活动记录，跳过补偿扫描: {}", show(mon_path));
            return;
        }
        let mut state = self.lock();
        if !self.accepting_work() {
            return;
        }
        state.compensations.retain(|t| !t.is_finished());
        let monitor = self.clone();
        let path = mon_path.to_path_buf();
        state.compensations.push(tokio::spawn(async move {
            monitor.compensate_scan(&path, since).await;
        }));
    }

    /// 补扫停摆期间落地的文件：目录内全部候选文件按修改时间从新到旧送入整理（由去重与历史查重挡掉
    /// 已处理的文件），单次最多 [`MAX_COMPENSATION_FILES`] 个。
    pub async fn compensate_scan(self: &Arc<Self>, mon_path: &Path, since: f64) {
        if !self.accepting_work() {
            return;
        }
        let dispatcher = self.dispatcher.clone();
        let root = mon_path.to_path_buf();
        let collected = tokio::task::spawn_blocking(move || {
            collect_compensation_files(&root, &|p| dispatcher.is_transfer_candidate_path(p))
        })
        .await
        .unwrap_or_default();
        if !self.accepting_work() {
            return;
        }
        let mut candidates = collected;
        candidates.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        if candidates.len() > MAX_COMPENSATION_FILES {
            warn!(
                "补偿扫描候选文件 {} 个，超过单次上限 {MAX_COMPENSATION_FILES}，本次只处理最新的一批: {}",
                candidates.len(),
                show(mon_path)
            );
            candidates.truncate(MAX_COMPENSATION_FILES);
        }
        let threshold = since - COMPENSATION_MARGIN;
        let changed = candidates.iter().filter(|c| c.1 >= threshold).count();
        let mut handled = 0;
        for (path, mtime, size) in &candidates {
            if !self.accepting_work() {
                return;
            }
            if self
                .dispatcher
                .handle_file(
                    "local",
                    path,
                    FileVersion {
                        size: Some(i64::try_from(*size).unwrap_or(i64::MAX)),
                        modify_time: Some(*mtime),
                        fileid: None,
                    },
                )
                .await
            {
                handled += 1;
            }
        }
        info!(
            "✓ 目录监控补偿扫描完成，{} 个候选文件（其中 {changed} 个修改时间落在停摆期间）中有 {handled} 个进入整理链: {}",
            candidates.len(),
            show(mon_path)
        );
    }

    async fn retry_pending_locals(self: &Arc<Self>) {
        if !self.accepting_work() {
            return;
        }
        let (pending, isolated) = {
            let state = self.lock();
            (
                state.pending_locals.clone(),
                state.isolated.keys().cloned().collect::<Vec<_>>(),
            )
        };
        for item in pending {
            if !self.accepting_work() {
                return;
            }
            if isolated.contains(&show(&item.mon_path)) {
                continue;
            }
            {
                let mut state = self.lock();
                if let Some(entry) = state
                    .pending_locals
                    .iter_mut()
                    .find(|p| p.mon_path == item.mon_path)
                    && entry.skip_cycles > 0
                {
                    entry.skip_cycles -= 1;
                    continue;
                }
            }
            info!("重试启动本地目录监控: {}", show(&item.mon_path));
            if !self
                .start_local_monitor(&item.mon_path, &item.monitor_mode)
                .await
            {
                let mut state = self.lock();
                if let Some(entry) = state
                    .pending_locals
                    .iter_mut()
                    .find(|p| p.mon_path == item.mon_path)
                {
                    entry.attempts += 1;
                    entry.skip_cycles = entry.attempts.min(10);
                }
            }
        }
    }

    fn send_alert(&self, mon_path: &Path, message: &str, stage: &str) {
        if !self.accepting_work() {
            return;
        }
        let key = show(mon_path);
        {
            let mut guard = self.lock();
            if guard.alerted.get(&key).is_some_and(|s| s == stage) {
                return;
            }
            guard.alerted.insert(key, stage.to_owned());
        }
        self.deps.messages.put(message, MESSAGE_TITLE);
    }

    fn clear_alert(&self, mon_path: &Path, message: &str) {
        if !self.accepting_work() {
            return;
        }
        let key = show(mon_path);
        if self.lock().alerted.remove(&key).is_none() {
            return;
        }
        info!("{message}");
        self.deps.messages.put(message, MESSAGE_TITLE);
    }

    // ---------------------------------------------------------------- 轮询与事件

    /// 执行一轮远程轮询并按结果动态调整间隔。
    pub async fn polling_observer(self: &Arc<Self>, storage: &str, mon_paths: &[PathBuf]) {
        if !self.accepting_work() {
            return;
        }
        let storage = &self.storage_id(storage);
        let file_count = self.poller.poll(storage, mon_paths).await;
        let Some(file_count) = file_count else {
            return;
        };
        if !self.accepting_work() {
            return;
        }
        let new_interval = snapshot::adjust_interval(file_count) * 60;
        let id = format!("monitor_{storage}");
        let state = self.lock();
        if let Some(job) = state.jobs.iter().find(|j| j.id == id)
            && job.interval.load(Ordering::SeqCst) != new_interval
        {
            job.interval.store(new_interval, Ordering::SeqCst);
            info!("{storage} 监控间隔已调整为 {} 分钟", new_interval / 60);
        }
    }

    /// 处理一个稳定后的本地文件事件。
    pub async fn event_handler(
        &self,
        event: &DirectoryChangeEvent,
        _text: &str,
        event_path: &Path,
        file_size: Option<u64>,
    ) {
        if !self.accepting_work() || event.is_directory {
            return;
        }
        if !self.dispatcher.is_transfer_candidate_path(event_path) {
            return;
        }
        let modify_time = match std::fs::metadata(event_path).and_then(|m| m.modified()) {
            Ok(time) => time
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .or_else(|e| Ok::<f64, ()>(-e.duration().as_secs_f64()))
                .ok(),
            Err(e) => {
                debug!(
                    "读取目录监控文件修改时间失败: {} - {e}",
                    event_path.display()
                );
                None
            }
        };
        if !self.accepting_work() {
            return;
        }
        self.dispatcher
            .handle_file(
                "local",
                event_path,
                FileVersion {
                    size: file_size.map(|s| i64::try_from(s).unwrap_or(i64::MAX)),
                    modify_time,
                    fileid: None,
                },
            )
            .await;
    }

    /// 读取失败的事件登记待重试。
    pub fn event_unreadable(&self, event_path: &Path) {
        if !self.accepting_work() {
            return;
        }
        if !self.dispatcher.is_transfer_candidate_path(event_path) {
            return;
        }
        self.dispatcher.register_unreadable("local", event_path);
    }

    /// 文件长时间仍在变化。
    pub fn event_unstable(&self, event_path: &Path) {
        self.send_alert(
            event_path,
            &format!(
                "目录监控文件长时间未稳定: {}\n文件可能仍在下载或被其他程序写入，自动整理会继续等待；若文件实际已完成，请检查下载器状态、文件锁和挂载连接。",
                event_path.display()
            ),
            "file_unstable",
        );
    }

    /// 文件重新稳定。
    pub fn event_stable(&self, event_path: &Path) {
        self.clear_alert(
            event_path,
            &format!(
                "目录监控文件已稳定，正在恢复自动整理: {}",
                event_path.display()
            ),
        );
    }
}

/// `int(file_count or 0)`。
fn file_count_value(value: &Value) -> usize {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    match value {
        Value::Number(n) => n
            .as_u64()
            .map(|v| usize::try_from(v).unwrap_or(usize::MAX))
            .or_else(|| n.as_f64().map(|f| if f > 0.0 { f as usize } else { 0 }))
            .unwrap_or(0),
        Value::Bool(b) => usize::from(*b),
        Value::String(s) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// 整数秒的显示（`600.0` 显示为 `600`）。
fn fmt_secs(value: f64) -> String {
    if value.fract() == 0.0 {
        #[allow(clippy::cast_possible_truncation)]
        let whole = value as i64;
        whole.to_string()
    } else {
        value.to_string()
    }
}

/// 收集补偿扫描候选：(路径, 修改时间, 大小)。扩展名判断先于 `stat`，省掉挂载上昂贵的读取。
#[must_use]
pub fn collect_compensation_files(
    mon_path: &Path,
    is_candidate: &dyn Fn(&Path) -> bool,
) -> Vec<(PathBuf, f64, u64)> {
    let mut out = Vec::new();
    let mut pending = vec![mon_path.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                pending.push(path.clone());
            }
            if !is_candidate(&path) {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0.0, |d| d.as_secs_f64());
            out.push((mp_storage::pathutil::py_path(&path), mtime, meta.len()));
        }
    }
    out
}
