//! 插件运行时：装载、重载、停用与停机，以及把插件接到事件总线与定时服务。
//!
//! 一次只做一个变更，见 [`crate::admission`]；变更在独立任务里执行，请求中途断开不会停在一半。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::Duration;

use indexmap::IndexMap;
use mp_log::LogHandle;
use mp_runtime::event::{EventBus, EventType};
use mp_runtime::scheduler::Scheduler;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tracing::{error, info, warn};

use crate::admission::{Admission, Lease, Rejected};
use crate::context::{ContextParts, Host, PluginContext};
use crate::manifest::{Command, Manifest, Registration};
use crate::plugin::{Plugin, PluginError, PluginResult};
use crate::scope::{TaskScope, lock, plugin_span};
use crate::store::{InstanceRow, PluginStore, is_valid_id};

mod delivery;
mod wiring;

/// 构造插件（含读取数据、准备计划）的上限；Python 没有上限。
const INIT_TIMEOUT: Duration = Duration::from_mins(2);
/// 释放外部资源的上限。
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);
/// 停用时等待在途任务自己收尾的时间，超过后取消。
const TASK_GRACE: Duration = Duration::from_secs(5);

/// 插件变更失败。
#[derive(Debug, thiserror::Error)]
pub enum ChangeError {
    /// 正在做别的变更，或已进入停机阶段。
    #[error("{0}")]
    Rejected(#[from] Rejected),
    /// 读写数据库失败。
    #[error("{0}")]
    Store(#[from] sqlx::Error),
    /// 不接受这次变更，文字给用户看。
    #[error("{0}")]
    Refused(String),
}

/// 插件的加载状态，取值同 Python `PluginRuntimeStatus`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// 正在加载。
    Ready,
    /// 已加载。
    Active,
    /// 站点认证等级不够。
    BlockedByPolicy,
    /// 加载失败。
    LoadFailed,
    /// 装过的插件没有内置。
    SourceMissing,
}

impl Status {
    /// 接口里的取值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Active => "active",
            Self::BlockedByPolicy => "blocked_by_policy",
            Self::LoadFailed => "load_failed",
            Self::SourceMissing => "source_missing",
        }
    }
}

struct Current {
    plugin: Arc<dyn Plugin>,
    /// 丢弃时通知上下文：本次构造的对象已被替换。
    _retire: watch::Sender<bool>,
}

/// 一个已加载的实例。
pub(crate) struct Running {
    pub(crate) manifest: &'static Manifest,
    /// 显示名称，分身可以有自己的。
    pub(crate) name: String,
    pub(crate) scope: Arc<TaskScope>,
    current: RwLock<Current>,
}

impl Running {
    pub(crate) fn plugin(&self) -> Arc<dyn Plugin> {
        Arc::clone(&self.read().plugin)
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Current> {
        self.current
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Default)]
struct State {
    running: IndexMap<String, Arc<Running>>,
    statuses: IndexMap<String, Status>,
    generation: u64,
    settling: bool,
}

impl State {
    fn set_status(&mut self, id: &str, status: Status) {
        if self.statuses.insert(id.to_owned(), status) != Some(status) {
            self.generation += 1;
        }
    }

    fn clear_status(&mut self, id: &str) {
        if self.statuses.shift_remove(id).is_some() {
            self.generation += 1;
        }
    }
}

/// 要加载的一个实例。
#[derive(Clone)]
struct Target {
    id: String,
    name: String,
    registration: Registration,
}

struct Inner {
    registrations: Vec<Registration>,
    store: PluginStore,
    bus: EventBus,
    host: Arc<dyn Host>,
    log: Option<LogHandle>,
    admission: Arc<Admission>,
    state: Mutex<State>,
    scheduler: OnceLock<Scheduler>,
    /// 各实例登记在定时服务里的任务。
    jobs: Mutex<HashMap<String, Vec<String>>>,
    /// 已登记事件监听的实例。
    listening: Mutex<HashSet<String>>,
    /// 尝试加载过的实例与它们的登记信息；分身的标识不在登记表里。
    known: Mutex<HashMap<String, &'static Manifest>>,
    /// 启动时的加载做完了。
    loaded: watch::Sender<bool>,
    /// 命令清单变化后的回调（重新登记渠道菜单）。
    on_commands: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// 插件运行时，克隆后共享同一实例。
#[derive(Clone)]
pub struct PluginRuntime {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for PluginRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRuntime").finish_non_exhaustive()
    }
}

/// 启用中的插件命令。
#[derive(Debug, Clone)]
pub struct ActiveCommand {
    /// 实例标识。
    pub instance_id: String,
    /// 命令。
    pub command: Command,
}

/// 创建运行时需要的组成部分。
pub struct RuntimeParts {
    /// 内置插件登记表。
    pub registrations: Vec<Registration>,
    /// 持久化。
    pub store: PluginStore,
    /// 事件总线。
    pub bus: EventBus,
    /// 宿主能力。
    pub host: Arc<dyn Host>,
    /// 日志句柄，用于按实例调整级别。
    pub log: Option<LogHandle>,
}

impl PluginRuntime {
    /// 创建运行时，不加载任何插件。
    ///
    /// # Panics
    ///
    /// 登记表里有不合法或重复（不分大小写）的标识：日志文件与资源路径按小写区分插件。
    #[must_use]
    pub fn new(parts: RuntimeParts) -> Self {
        let mut registrations = parts.registrations;
        registrations.sort_by_key(|registration| registration.manifest.order);
        let mut seen = HashSet::new();
        for registration in &registrations {
            let id = registration.manifest.id;
            assert!(
                is_valid_id(id) && seen.insert(id.to_lowercase()),
                "插件标识不合法或重复：{id}"
            );
        }
        Self {
            inner: Arc::new(Inner {
                registrations,
                store: parts.store,
                bus: parts.bus,
                host: parts.host,
                log: parts.log,
                admission: Arc::default(),
                state: Mutex::default(),
                scheduler: OnceLock::new(),
                jobs: Mutex::default(),
                listening: Mutex::default(),
                known: Mutex::default(),
                loaded: watch::Sender::new(false),
                on_commands: Mutex::default(),
            }),
        }
    }

    /// 持久化。
    #[must_use]
    pub fn store(&self) -> &PluginStore {
        &self.inner.store
    }

    pub(crate) fn log(&self) -> Option<&LogHandle> {
        self.inner.log.as_ref()
    }

    pub(crate) fn registrations(&self) -> &[Registration] {
        &self.inner.registrations
    }

    pub(crate) fn manifest(&self, id: &str) -> Option<&'static Manifest> {
        self.registration(id).map(|found| found.manifest)
    }

    fn registration(&self, id: &str) -> Option<&Registration> {
        let mut all = self.inner.registrations.iter();
        all.find(|registration| registration.manifest.id == id)
    }

    pub(crate) fn allowed(&self, manifest: &Manifest) -> bool {
        self.inner.host.auth_level() >= manifest.auth_level
    }

    pub(crate) fn running(&self, id: &str) -> Option<Arc<Running>> {
        lock(&self.inner.state).running.get(id).cloned()
    }

    /// 已加载的实例，按插件次序。
    pub(crate) fn all_running(&self) -> Vec<(String, Arc<Running>)> {
        let mut all: Vec<_> = lock(&self.inner.state)
            .running
            .iter()
            .map(|(id, running)| (id.clone(), Arc::clone(running)))
            .collect();
        all.sort_by_key(|(_, running)| running.manifest.order);
        all
    }

    pub(crate) fn status(&self, id: &str) -> Option<Status> {
        lock(&self.inner.state).statuses.get(id).copied()
    }

    /// 命令清单变化后调用 `callback`。
    pub fn on_commands_changed(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        *lock(&self.inner.on_commands) = Some(callback);
    }

    /// 启用中的插件命令。
    #[must_use]
    pub fn commands(&self) -> Vec<ActiveCommand> {
        self.all_running()
            .into_iter()
            .filter(|(_, running)| running.plugin().enabled())
            .flat_map(|(id, running)| {
                running
                    .manifest
                    .commands
                    .iter()
                    .map(move |command| ActiveCommand {
                        instance_id: id.clone(),
                        command: *command,
                    })
            })
            .collect()
    }

    /// 运行时摘要（`GET /plugin/runtime`），前端按代次刷新插件列表。
    #[must_use]
    pub fn summary(&self) -> Value {
        let activity = self.inner.admission.activity();
        let state = lock(&self.inner.state);
        let count = |wanted: &[Status]| {
            let statuses = state.statuses.values();
            statuses.filter(|status| wanted.contains(status)).count()
        };
        json!({
            "ready": !state.settling && activity.is_null(),
            "generation": state.generation,
            "pending_count": count(&[Status::Ready]),
            "failed_count": count(&[Status::BlockedByPolicy, Status::LoadFailed]),
            "restart_required_plugin_ids": [],
            "gil_enabled_plugin_ids": [],
            "active_operation": activity,
        })
    }

    // ------------------------------------------------------------------
    // 变更
    // ------------------------------------------------------------------

    /// 取得执行权后在独立任务里执行变更。
    async fn change<T, F, Fut>(&self, operation: String, work: F) -> Result<T, ChangeError>
    where
        T: Send + 'static,
        F: FnOnce(Self, Lease) -> Fut,
        Fut: Future<Output = Result<T, ChangeError>> + Send + 'static,
    {
        let lease = self.inner.admission.begin(&operation)?;
        let work = work(self.clone(), lease);
        match tokio::spawn(work).await {
            Ok(result) => result,
            Err(_) => Err(ChangeError::Refused(format!("{operation}时发生内部错误"))),
        }
    }

    /// 启动时加载所有应当启用的插件，单个插件失败不影响其他插件。
    ///
    /// 只加载在安装清单里、且实例行标记启用的内置插件：没有装过的保持停用，其中插件自己的开关仍按原配置。
    pub async fn start(&self) {
        lock(&self.inner.state).settling = true;
        self.warm_log_levels().await;
        if let Ok(lease) = self.inner.admission.wait("启动后同步插件").await {
            match self.targets().await {
                Ok(targets) => {
                    for target in targets {
                        self.launch(&target, &lease).await;
                    }
                }
                Err(cause) => error!("读取插件清单失败，没有加载插件：{cause}"),
            }
            self.listen_stopped().await;
        }
        let mut state = lock(&self.inner.state);
        state.settling = false;
        state.generation += 1;
        drop(state);
        self.inner.loaded.send_replace(true);
    }

    /// 站点认证等级变化后：加载已经够级的插件，停下不再够级的。
    pub async fn auth_changed(&self) {
        let Ok(lease) = self.inner.admission.wait("初始化插件配置").await else {
            return;
        };
        match self.targets().await {
            Ok(targets) => {
                for target in targets {
                    if self.allowed(target.registration.manifest) {
                        self.launch(&target, &lease).await;
                    } else {
                        self.halt(&target.id, Some(&lease)).await;
                        self.set_status(&target.id, Status::BlockedByPolicy);
                    }
                }
            }
            Err(cause) => error!("读取插件清单失败：{cause}"),
        }
    }

    /// 应当加载的实例：本体要在安装清单里并标记启用，分身还要源插件已安装。
    async fn targets(&self) -> Result<Vec<Target>, sqlx::Error> {
        if self.inner.registrations.is_empty() {
            return Ok(Vec::new());
        }
        let installed = self.inner.store.installed().await?;
        let rows = self.inner.store.instances().await?;
        let mut targets = Vec::new();
        for registration in &self.inner.registrations {
            let source = registration.manifest.id;
            if !installed.iter().any(|id| id == source) {
                continue;
            }
            let mine = rows
                .iter()
                .filter(|row| row.is_enabled && row.source_id == source);
            let (host, clones): (Vec<_>, Vec<_>) = mine.partition(|row| !row.is_clone());
            targets.extend(host.into_iter().chain(clones).map(|row| {
                Target {
                    id: row.instance_id.clone(),
                    name: row
                        .display_name()
                        .unwrap_or(registration.manifest.name)
                        .into(),
                    registration: registration.clone(),
                }
            }));
        }
        Ok(targets)
    }

    async fn target(&self, id: &str) -> Result<Option<Target>, sqlx::Error> {
        Ok(self
            .targets()
            .await?
            .into_iter()
            .find(|target| target.id == id))
    }

    /// 实例行；只有分身才需要行，本体没有行也算存在。
    async fn row(&self, id: &str) -> Result<Option<InstanceRow>, sqlx::Error> {
        let rows = self.inner.store.instances().await?;
        Ok(rows.into_iter().find(|row| row.instance_id == id))
    }

    /// 实例对应的内置插件。
    async fn source(&self, id: &str) -> Result<Option<&Registration>, sqlx::Error> {
        if let Some(found) = self.registration(id) {
            return Ok(Some(found));
        }
        let row = self.row(id).await?;
        Ok(row.and_then(|row| self.registration(&row.source_id)))
    }

    /// 启用或停用一个实例；启用没有装过的内置插件即安装。返回是否有变化。
    pub async fn set_enabled(&self, id: &str, enabled: bool) -> Result<bool, ChangeError> {
        let verb = if enabled { "启用" } else { "停用" };
        let id = id.to_owned();
        self.change(
            format!("{verb}插件实例 {id}"),
            move |this, lease| async move {
                let store = &this.inner.store;
                let is_host = this.registration(&id).is_some();
                if !enabled {
                    if !store.disable(&id).await? {
                        return Ok(false);
                    }
                    this.halt(&id, Some(&lease)).await;
                    lock(&this.inner.state).clear_status(&id);
                    // 等级不够而没加载过的，停用后不再等。
                    if let Some(manifest) = this.known(&id) {
                        this.listen(&id, manifest);
                    }
                    if let Some(log) = this.log() {
                        log.clear_plugin_instance_log_level(&id);
                    }
                    return Ok(true);
                }
                // 没有内置的插件不能启用，也不为它建立实例行。
                let changed = if is_host {
                    store.enable_host(&id).await?
                } else if this.source(&id).await?.is_some() {
                    store.enable(&id).await?
                } else {
                    false
                };
                if changed && let Some(target) = this.target(&id).await? {
                    this.launch(&target, &lease).await;
                }
                Ok(changed)
            },
        )
        .await
    }

    /// 重新加载插件与它的分身，返回插件本体的状态；没有启用时为 [`Status::LoadFailed`]。
    pub async fn reload(&self, id: &str) -> Result<Status, ChangeError> {
        let id = id.to_owned();
        self.change(format!("重载插件 {id}"), move |this, lease| async move {
            let targets = this.targets().await?;
            let tree: Vec<_> = targets
                .into_iter()
                .filter(|target| target.id == id || target.registration.manifest.id == id)
                .collect();
            let mut status = Status::LoadFailed;
            for target in &tree {
                this.halt(&target.id, Some(&lease)).await;
                let loaded = this.launch(target, &lease).await;
                if target.id == id {
                    status = loaded;
                }
                this.inner.bus.post(
                    EventType::PluginReload,
                    Some(json!({"plugin_id": target.id})),
                    None,
                );
            }
            Ok(status)
        })
        .await
    }

    /// 保存业务配置，并按新配置重新构造正在运行的插件；启用了却没能加载的（多半是原来的配置有误）再加载一次。
    pub async fn update_config(
        &self,
        id: &str,
        config: Map<String, Value>,
    ) -> Result<(), ChangeError> {
        let id = id.to_owned();
        self.change(
            format!("更新插件 {id} 配置"),
            move |this, lease| async move {
                let store = &this.inner.store;
                let Some(registration) = this.source(&id).await?.cloned() else {
                    return Err(ChangeError::Refused("插件配置保存失败".into()));
                };
                if config.is_empty() && !store.config(&id).await?.is_empty() {
                    return Err(ChangeError::Refused(
                        "不能用空对象覆盖已有插件配置，请提交完整配置".into(),
                    ));
                }
                store
                    .save_config(&id, registration.manifest.id, &config)
                    .await?;
                let Some(running) = this.running(&id) else {
                    if let Some(target) = this.target(&id).await?
                        && this.launch(&target, &lease).await == Status::LoadFailed
                    {
                        return Err(ChangeError::Refused(
                            "配置已保存，但插件仍然没能加载，请查看插件日志".into(),
                        ));
                    }
                    return Ok(());
                };
                lease.step(&id, "init_plugin");
                let target = Target {
                    id,
                    name: running.name.clone(),
                    registration,
                };
                match this.build(&target, &running.scope, config).await {
                    Ok(current) => {
                        let was = running.plugin().enabled();
                        let old = std::mem::replace(
                            &mut *running
                                .current
                                .write()
                                .unwrap_or_else(std::sync::PoisonError::into_inner),
                            current,
                        );
                        drop(old);
                        if was != running.plugin().enabled() {
                            lock(&this.inner.state).generation += 1;
                        }
                        this.register(&target.id, &running);
                        Ok(())
                    }
                    Err(cause) => {
                        plugin_span(&target.id)
                            .in_scope(|| error!("插件 {} 应用新配置出错：{cause}", target.id));
                        Err(ChangeError::Refused(
                            "配置已保存，但插件应用新配置时出错，仍按原配置运行，请查看插件日志"
                                .into(),
                        ))
                    }
                }
            },
        )
        .await
    }

    /// 清空配置与数据后重新加载；没有内置的插件只清空留下的配置与数据。
    pub async fn reset(&self, id: &str) -> Result<(), ChangeError> {
        let id = id.to_owned();
        self.change(
            format!("重置插件 {id} 配置和数据"),
            move |this, lease| async move {
                this.halt(&id, Some(&lease)).await;
                this.inner.store.reset(&id).await?;
                if let Some(target) = this.target(&id).await? {
                    this.launch(&target, &lease).await;
                }
                Ok(())
            },
        )
        .await
    }

    /// 停机：不再接受变更，停下全部插件。事件总线与 Outbox 应当已经结算。
    pub async fn stop(&self) {
        if !self.inner.admission.seal(TASK_GRACE).await {
            warn!("插件变更没有及时结束，继续停机");
        }
        let running = self.all_running();
        let stops: Vec<_> = running
            .into_iter()
            .map(|(id, _)| {
                let this = self.clone();
                tokio::spawn(async move { this.halt(&id, None).await })
            })
            .collect();
        for stop in stops {
            let _ = stop.await;
        }
    }

    // ------------------------------------------------------------------
    // 单个实例
    // ------------------------------------------------------------------

    fn set_status(&self, id: &str, status: Status) {
        lock(&self.inner.state).set_status(id, status);
    }

    /// 停用的、没有安装的（含分身）也登记监听，留给它们的事件子投递直接跳过；等级不够的稍后可能加载，继续等待（见 `delivery`）。
    async fn listen_stopped(&self) {
        let clones = match self.inner.store.instances().await {
            Ok(rows) => rows.into_iter().filter(InstanceRow::is_clone).collect(),
            Err(cause) => {
                error!("读取插件实例失败，留给停用分身的事件要等下次启动才处理：{cause}");
                Vec::new()
            }
        };
        let clones = clones
            .into_iter()
            .filter_map(|row| Some((row.instance_id, self.manifest(&row.source_id)?)));
        let hosts = self.inner.registrations.iter();
        let hosts = hosts.map(|found| (found.manifest.id.to_owned(), found.manifest));
        for (id, manifest) in hosts.chain(clones) {
            if self.status(&id) != Some(Status::BlockedByPolicy) {
                self.listen(&id, manifest);
            }
        }
    }

    /// 加载一个实例；已在运行时不变。
    async fn launch(&self, target: &Target, lease: &Lease) -> Status {
        let id = &target.id;
        let manifest = target.registration.manifest;
        if self.running(id).is_some() {
            return Status::Active;
        }
        lock(&self.inner.known).insert(id.clone(), manifest);
        self.set_status(id, Status::Ready);
        if !self.allowed(manifest) {
            info!("插件 {id} 需要更高的站点认证等级，没有加载");
            self.set_status(id, Status::BlockedByPolicy);
            return Status::BlockedByPolicy;
        }
        lease.step(id, "init_plugin");
        let scope = TaskScope::new(id);
        let built = match self.inner.store.config(id).await {
            Ok(config) => self.build(target, &scope, config).await,
            Err(cause) => Err(cause.into()),
        };
        let current = match built {
            Ok(current) => current,
            Err(cause) => {
                plugin_span(id).in_scope(|| error!("加载插件 {id} 出错：{cause}"));
                scope.close(Duration::ZERO).await;
                self.set_status(id, Status::LoadFailed);
                return Status::LoadFailed;
            }
        };
        let running = Arc::new(Running {
            manifest,
            name: target.name.clone(),
            scope,
            current: RwLock::new(current),
        });
        self.listen(id, manifest);
        lock(&self.inner.state)
            .running
            .insert(id.clone(), Arc::clone(&running));
        self.register(id, &running);
        plugin_span(id).in_scope(|| info!("加载插件：{id} 版本：{}", manifest.version));
        self.set_status(id, Status::Active);
        Status::Active
    }

    /// 按配置构造插件对象。
    async fn build(
        &self,
        target: &Target,
        scope: &Arc<TaskScope>,
        config: Map<String, Value>,
    ) -> PluginResult<Current> {
        let (retire, retired) = watch::channel(false);
        let context = PluginContext::new(ContextParts {
            manifest: target.registration.manifest,
            instance_id: target.id.clone(),
            store: self.inner.store.clone(),
            bus: self.inner.bus.clone(),
            host: Arc::clone(&self.inner.host),
            scope: Arc::clone(scope),
            retired,
        });
        let factory = Arc::clone(&target.registration.factory);
        // 工厂闭包也在任务里调用，它在返回 future 之前崩溃同样被隔离。
        let building = scope.call("初始化", async move { factory(context, config).await });
        let plugin = tokio::time::timeout(INIT_TIMEOUT, building)
            .await
            .map_err(|_| PluginError::new("初始化超时"))??;
        Ok(Current {
            plugin,
            _retire: retire,
        })
    }

    /// 停下一个实例：先停止投递事件与定时任务，再释放资源、结束在途任务。
    async fn halt(&self, id: &str, lease: Option<&Lease>) {
        self.inner.bus.disable_class(&class_id(id));
        self.unschedule(id);
        let Some(running) = lock(&self.inner.state).running.shift_remove(id) else {
            return;
        };
        if let Some(lease) = lease {
            lease.step(id, "stop_service");
        }
        let plugin = running.plugin();
        let closing = running.scope.call("停止", async move {
            plugin.close().await;
            Ok(())
        });
        let span = plugin_span(id);
        match tokio::time::timeout(CLOSE_TIMEOUT, closing).await {
            Ok(Ok(())) => {}
            Ok(Err(cause)) => span.in_scope(|| error!("插件 {id} 停止出错：{cause}")),
            Err(_) => span.in_scope(|| warn!("插件 {id} 没有及时释放资源，继续停止")),
        }
        running.scope.close(TASK_GRACE).await;
        span.in_scope(|| info!("插件停止完成"));
        self.commands_changed(running.manifest);
    }

    fn commands_changed(&self, manifest: &Manifest) {
        let callback = lock(&self.inner.on_commands).clone();
        if !manifest.commands.is_empty()
            && let Some(callback) = callback
        {
            callback();
        }
    }

    /// 按插件当前是否启用登记事件、定时服务与命令。
    fn register(&self, id: &str, running: &Running) {
        if running.plugin().enabled() {
            self.inner.bus.enable_class(&class_id(id));
        } else {
            self.inner.bus.disable_class(&class_id(id));
        }
        self.schedule(id);
        self.commands_changed(running.manifest);
    }
}

fn upgrade(runtime: &Weak<Inner>) -> Option<PluginRuntime> {
    runtime.upgrade().map(|inner| PluginRuntime { inner })
}

/// 事件处理器的类标识，写法同 Python（模块为 `app.plugins.<小写标识>`）。
fn class_id(id: &str) -> String {
    format!("app.plugins.{}.{id}", id.to_lowercase())
}

/// 处理器标识：类标识加 Python 方法名，按实例区分（分身与本体不同）。
fn handler_id(id: &str, method: &str) -> String {
    format!("{}.{method}", class_id(id))
}
