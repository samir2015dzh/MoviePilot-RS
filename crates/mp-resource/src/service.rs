//! 站点资源服务：常驻辅助进程（`mp-sitebridge`）、认证等级与资源版本缓存、用户站点认证（定时任务
//! `user_auth` 与启动认证）、资源包更新（[`UpdateManager`]）与安装后的辅助进程重启。
//!
//! # 认证等级
//!
//! Python 每次读 `SitesHelper().auth_level`。`mp-auth` 的认证等级端口是同步的，这里缓存最近一次从辅助进程读到的
//! 等级：每次认证、自检与辅助进程重启后刷新。辅助进程（崩溃或资源包更新后）重启时扩展里的认证状态随之丢失，监视任务
//! 发现新进程后先把缓存降为 1，再按 Python 启动流程（`app/startup/initializers/modules.py` 的 `user_auth`）重新认证。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use mp_sitebridge::{BridgeError, BridgeState, HostServices, SiteBridge, SiteBridgeSettings};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, watch};

use crate::auth::normalize_site_auth_config;
use crate::transport::BoxFuture;
use crate::update::{Trial, UpdateManager};

/// 认证失败的最大重试次数（Python `__max_try__`）。
pub const MAX_AUTH_TRY: u32 = 30;

/// 闭源资源包的 `SitesHelper` 接口（生产为辅助进程，测试为替身）。
pub trait SitesApi: Send + Sync + std::fmt::Debug {
    /// `auth_level`。
    fn auth_level(&self) -> BoxFuture<'_, Result<i64, BridgeError>>;
    /// `get_authsites()`。
    fn authsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>>;
    /// `get_indexsites()`。
    fn indexsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>>;
    /// `get_indexer(domain)`；未认证或不支持时为空对象。
    fn indexer<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, Result<Value, BridgeError>>;
    /// `get_indexers()`：全部可用站点的索引配置；未认证时为空。
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, BridgeError>>;
    /// `check(domain)`：站点流控检查，返回是否受限及原因。
    fn check<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, Result<(bool, String), BridgeError>>;
    /// `check_user(site, params)`。
    fn check_user<'a>(
        &'a self,
        site: Option<&'a str>,
        params: Option<Value>,
    ) -> BoxFuture<'a, Result<(bool, String), BridgeError>>;
}

impl SitesApi for SiteBridge {
    fn auth_level(&self) -> BoxFuture<'_, Result<i64, BridgeError>> {
        Box::pin(SiteBridge::auth_level(self))
    }
    fn authsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(self.get_authsites())
    }
    fn indexsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(self.get_indexsites())
    }
    fn indexer<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, Result<Value, BridgeError>> {
        Box::pin(async move { Ok(self.get_indexer(domain).await?.unwrap_or(Value::Null)) })
    }
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, BridgeError>> {
        Box::pin(self.get_indexers())
    }
    fn check<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(SiteBridge::check(self, domain))
    }
    fn check_user<'a>(
        &'a self,
        site: Option<&'a str>,
        params: Option<Value>,
    ) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(SiteBridge::check_user(self, site, params))
    }
}

/// 认证过程中发出的系统消息（Python `put_message` 与 `post_message`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthMessage {
    /// 系统消息（消息中心）：`title`、`message`
    System {
        /// 标题
        title: String,
        /// 内容
        message: String,
    },
    /// 警告级别的系统消息：`title`、`message`
    Warning {
        /// 标题
        title: String,
        /// 内容
        message: String,
    },
    /// 手动处理类通知：`title`、`text`、`link`
    Notify {
        /// 标题
        title: String,
        /// 内容
        text: String,
        /// 链接
        link: String,
    },
}

/// 定时任务 `user_auth` 的计数状态（Python 调度器的 `_auth_count`、`_auth_message`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthJobState {
    /// 连续失败次数
    pub count: u32,
    /// 是否已发过“失败次数过多”
    pub message_sent: bool,
    /// 失败过多之后已跳过的轮数
    pub skipped: u32,
}

/// 按存储的认证配置或 `AUTH_SITE` 发起一次认证（定时任务与启动共用）。
async fn authenticate(sites: &dyn SitesApi, stored: &Value, auth_site: &str) -> (bool, String) {
    let result = if auth_site.is_empty() {
        let authsites = match sites.authsites().await {
            Ok(value) => value,
            Err(error) => return (false, error.to_string()),
        };
        match normalize_site_auth_config(stored, &authsites) {
            Some(config) => {
                let site = config
                    .get("site")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let params = config.get("params").cloned();
                sites.check_user(site.as_deref(), params).await
            }
            None => sites.check_user(None, None).await,
        }
    } else {
        sites.check_user(None, None).await
    };
    result.unwrap_or_else(|error| (false, error.to_string()))
}

/// 失败过多之后，隔多少轮（每轮 10 分钟）再试一次。
const SLOW_AUTH_ROUNDS: u32 = 36;

/// 定时任务 `user_auth`（Python `SchedulerReconcileOwner.user_auth`）：已认证（等级 ≥ 2）时什么都不做；
/// 失败计数超过 30 次后只发一次“失败次数过多”，之后每 6 小时试一次。返回本轮发出的消息。
pub async fn user_auth_job(
    sites: &dyn SitesApi,
    state: &mut AuthJobState,
    stored: &Value,
    auth_site: &str,
    site_link: &str,
) -> Vec<AuthMessage> {
    let mut messages = Vec::new();
    match sites.auth_level().await {
        Ok(level) if level >= 2 => {
            *state = AuthJobState::default();
            return messages;
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!("站点资源不可用，跳过用户认证检查：{error}");
            return messages;
        }
    }
    if state.count > MAX_AUTH_TRY {
        if !state.message_sent {
            messages.push(AuthMessage::System {
                title: "用户认证失败".into(),
                message: "用户认证失败次数过多，之后每 6 小时尝试一次。".into(),
            });
            state.message_sent = true;
        }
        // 站点或网络恢复后要能自己好，不必等重启。
        state.skipped += 1;
        if state.skipped < SLOW_AUTH_ROUNDS {
            return messages;
        }
        state.skipped = 0;
    }
    tracing::info!("用户未认证，正在尝试认证...");
    let (status, message) = authenticate(sites, stored, auth_site).await;
    if status {
        *state = AuthJobState::default();
        tracing::info!("{message} 用户认证成功");
        messages.push(AuthMessage::Notify {
            title: "MoviePilot用户认证成功".into(),
            text: format!("使用站点：{message}，如有插件使用异常，请重启MoviePilot。"),
            link: site_link.to_owned(),
        });
    } else {
        state.count += 1;
        tracing::error!("用户认证失败，{message}，共失败 {} 次", state.count);
        if state.count == MAX_AUTH_TRY {
            tracing::error!("用户认证失败次数过多，之后每 6 小时尝试一次");
        }
    }
    messages
}

/// 启动时的用户认证（Python `app/startup/initializers/modules.py` 的 `user_auth`）：不计数、不发消息。
pub async fn startup_user_auth(sites: &dyn SitesApi, stored: &Value, auth_site: &str) {
    if sites.auth_level().await.is_ok_and(|level| level >= 2) {
        return;
    }
    let (status, message) = authenticate(sites, stored, auth_site).await;
    if status {
        tracing::info!("{message} 用户认证成功");
    } else {
        tracing::info!("用户认证失败，{message}");
    }
}

/// `GET /site/category/{site_id}` 的分类：排除搜索参数（非列表值），按配置顺序合并去重。
#[must_use]
pub fn site_categories(indexer: &Value) -> Vec<Value> {
    let mut result: Vec<Value> = Vec::new();
    let Some(Value::Object(categories)) = indexer.get("category") else {
        return result;
    };
    for cats in categories.values() {
        let Value::Array(cats) = cats else {
            continue;
        };
        for cat in cats {
            if cat.is_object() && !result.contains(cat) {
                result.push(cat.clone());
            }
        }
    }
    result
}

/// pydantic `SiteCategory` 投影：`id` 先按整数（数字文本转整数）再按文本，`cat`、`desc` 为文本。
#[must_use]
pub fn category_schema(cat: &Value) -> Value {
    let id = match cat.get("id") {
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => Value::Number(n.clone()),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.fract() == 0.0)
            .and_then(|f| format!("{f:.0}").parse::<i64>().ok())
            .map_or_else(|| Value::String(n.to_string()), Value::from),
        Some(Value::Bool(b)) => json!(i64::from(*b)),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .ok()
            .map_or_else(|| Value::String(s.clone()), Value::from),
        _ => Value::Null,
    };
    let text = |key: &str| match cat.get(key) {
        Some(Value::String(s)) => Value::String(s.clone()),
        _ => Value::Null,
    };
    json!({"id": id, "cat": text("cat"), "desc": text("desc")})
}

/// `check_auth()`：启动认证之后仍未认证时的提示，每次启动只发一次。
fn unauthenticated_messages(site_link: &str) -> [AuthMessage; 2] {
    let text = "用户认证失败，站点相关功能将无法使用！";
    [
        AuthMessage::Warning {
            title: "用户认证".into(),
            message: format!("注意：{text}"),
        },
        AuthMessage::Notify {
            title: "MoviePilot用户认证".into(),
            text: text.into(),
            link: site_link.to_owned(),
        },
    ]
}

/// 资源服务的部署参数。
#[derive(Debug, Clone)]
pub struct SiteResourcesSettings {
    /// 辅助进程参数（`resource_dir` 即站点资源目录）
    pub bridge: SiteBridgeSettings,
    /// `TEMP_PATH`（更新状态与下载包）
    pub temp_path: PathBuf,
}

/// 认证配置来源：存储的 `UserSiteAuthParams`、`AUTH_SITE`、站点页链接（`MP_DOMAIN#/site`）。
pub trait AuthContext: Send + Sync {
    /// 系统配置 `UserSiteAuthParams`。
    fn stored_params(&self) -> BoxFuture<'_, Value>;
    /// `AUTH_SITE`。
    fn auth_site(&self) -> String;
    /// 站点页链接。
    fn site_link(&self) -> String;
    /// 发出认证消息；默认只写日志。
    fn publish(&self, message: AuthMessage) -> BoxFuture<'_, ()> {
        tracing::info!("用户认证消息：{message:?}");
        Box::pin(async {})
    }
}

/// 监视任务最近处理过的辅助进程。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    Never,
    Pid(Option<u32>),
}

struct Inner {
    bridge: SiteBridge,
    settings: SiteResourcesSettings,
    host: Arc<dyn HostServices>,
    context: Arc<dyn AuthContext>,
    level: AtomicI64,
    /// 最近一次读到的等级；辅助进程重启、重新认证期间保持原值。
    settled: watch::Sender<i64>,
    versions: StdMutex<(String, String)>,
    seen_pid: StdMutex<Seen>,
    job: Mutex<AuthJobState>,
    /// 是否已做过启动时的认证状态检查。
    startup_checked: AtomicBool,
    update: StdMutex<Option<UpdateManager>>,
    monitor: StdMutex<Option<tokio::task::JoinHandle<()>>>,
}

/// 站点资源服务。克隆共享同一个辅助进程。
#[derive(Clone)]
pub struct SiteResources {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for SiteResources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SiteResources")
            .field("auth_level", &self.auth_level())
            .field("versions", &self.versions())
            .finish_non_exhaustive()
    }
}

fn version_text(value: Option<&String>) -> String {
    value.cloned().unwrap_or_else(|| "0".into())
}

impl SiteResources {
    /// 拉起辅助进程并启动监视任务（需在 tokio 运行时内调用）。更新管理器随后用 [`Self::set_update_manager`] 接入。
    #[must_use]
    pub fn start(
        settings: SiteResourcesSettings,
        host: Arc<dyn HostServices>,
        context: Arc<dyn AuthContext>,
    ) -> Self {
        let bridge = SiteBridge::start(settings.bridge.clone(), Arc::clone(&host));
        let this = Self {
            inner: Arc::new(Inner {
                bridge,
                settings,
                host,
                context,
                level: AtomicI64::new(1),
                settled: watch::Sender::new(1),
                versions: StdMutex::new(("0".into(), "0".into())),
                seen_pid: StdMutex::new(Seen::Never),
                job: Mutex::new(AuthJobState::default()),
                startup_checked: AtomicBool::new(false),
                update: StdMutex::new(None),
                monitor: StdMutex::new(None),
            }),
        };
        let weak = Arc::downgrade(&this.inner);
        let handle = tokio::spawn(async move {
            loop {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                SiteResources { inner }.observe().await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
        *this
            .inner
            .monitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(handle);
        this
    }

    /// 辅助进程。
    #[must_use]
    pub fn bridge(&self) -> &SiteBridge {
        &self.inner.bridge
    }

    /// 站点资源目录。
    #[must_use]
    pub fn site_dir(&self) -> PathBuf {
        self.inner.settings.bridge.resource_dir.clone()
    }

    /// `TEMP_PATH`。
    #[must_use]
    pub fn temp_path(&self) -> PathBuf {
        self.inner.settings.temp_path.clone()
    }

    /// 接入资源包更新管理器（版本来源取 [`Self::versions`]）。
    pub fn set_update_manager(&self, manager: UpdateManager) {
        *self
            .inner
            .update
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(manager);
    }

    /// 资源包更新管理器。
    #[must_use]
    pub fn update_manager(&self) -> Option<UpdateManager> {
        self.inner
            .update
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 缓存的认证等级（`mp-auth` 的 `with_auth_level` 用）。
    #[must_use]
    pub fn auth_level(&self) -> i64 {
        self.inner.level.load(Ordering::SeqCst)
    }

    /// 当前已加载的（认证, 索引）资源版本；辅助进程未就绪时为 `("0", "0")`。
    #[must_use]
    pub fn versions(&self) -> (String, String) {
        self.inner
            .versions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 更新管理器用的版本来源（不持有服务本身，避免循环引用）。
    #[must_use]
    pub fn versions_source(&self) -> crate::update::VersionSource {
        let weak = Arc::downgrade(&self.inner);
        Arc::new(move || {
            weak.upgrade().map_or_else(
                || ("0".into(), "0".into()),
                |inner| {
                    inner
                        .versions
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone()
                },
            )
        })
    }

    /// 读辅助进程状态：新进程就绪时刷新版本，认证等级降为 1 并做一次启动认证。
    async fn observe(&self) {
        let BridgeState::Ready(check) = self.inner.bridge.state() else {
            return;
        };
        let fresh = {
            let mut seen = self
                .inner
                .seen_pid
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let fresh = *seen != Seen::Pid(check.pid);
            *seen = Seen::Pid(check.pid);
            fresh
        };
        if !fresh {
            return;
        }
        *self
            .inner
            .versions
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = (
            version_text(check.auth_version.as_ref()),
            version_text(check.indexer_version.as_ref()),
        );
        self.inner.level.store(1, Ordering::SeqCst);
        let stored = self.inner.context.stored_params().await;
        startup_user_auth(&self.inner.bridge, &stored, &self.inner.context.auth_site()).await;
        if self.refresh_level().await < 2 && !self.inner.startup_checked.load(Ordering::SeqCst) {
            for message in unauthenticated_messages(&self.inner.context.site_link()) {
                self.inner.context.publish(message).await;
            }
        }
        self.inner.startup_checked.store(true, Ordering::SeqCst);
    }

    /// 从辅助进程重新读认证等级。
    pub async fn refresh_level(&self) -> i64 {
        if let Ok(level) = self.inner.bridge.auth_level().await {
            self.inner.level.store(level, Ordering::SeqCst);
            self.inner.settled.send_if_modified(|settled| {
                let changed = *settled != level;
                *settled = level;
                changed
            });
        }
        self.auth_level()
    }

    /// 等待认证等级变化（内置插件按等级加载）；辅助进程重启后重新认证的过程不算变化。
    #[must_use]
    pub fn level_changes(&self) -> watch::Receiver<i64> {
        self.inner.settled.subscribe()
    }

    /// `GET /site/auth`：认证站点。
    ///
    /// # Errors
    ///
    /// 辅助进程不可用。
    pub async fn authsites(&self) -> Result<Value, BridgeError> {
        self.inner.bridge.get_authsites().await
    }

    /// `GET /site/supporting`：内置站点目录。
    ///
    /// # Errors
    ///
    /// 辅助进程不可用。
    pub async fn indexsites(&self) -> Result<Value, BridgeError> {
        self.inner.bridge.get_indexsites().await
    }

    /// 站点索引定义（未认证或不支持时为空对象）。
    ///
    /// # Errors
    ///
    /// 辅助进程不可用。
    pub async fn indexer(&self, domain: &str) -> Result<Value, BridgeError> {
        SitesApi::indexer(&self.inner.bridge, domain).await
    }

    /// `check_user(site, params)`（参数已规范化），认证后刷新等级缓存。
    ///
    /// # Errors
    ///
    /// 辅助进程不可用。
    pub async fn check_user(
        &self,
        site: Option<&str>,
        params: Option<Value>,
    ) -> Result<(bool, String), BridgeError> {
        let result = self.inner.bridge.check_user(site, params).await;
        self.refresh_level().await;
        result
    }

    /// 定时任务 `user_auth`：每 10 分钟。
    pub async fn run_user_auth_job(&self) {
        let stored = self.inner.context.stored_params().await;
        let auth_site = self.inner.context.auth_site();
        let link = self.inner.context.site_link();
        let mut state = self.inner.job.lock().await;
        let messages =
            user_auth_job(&self.inner.bridge, &mut state, &stored, &auth_site, &link).await;
        drop(state);
        self.refresh_level().await;
        for message in messages {
            self.inner.context.publish(message).await;
        }
    }

    /// 用暂存目录试运行辅助进程：能加载扩展并通过自检即可。
    fn trial(&self) -> impl Fn(PathBuf) -> BoxFuture<'static, Result<(), String>> + Send + Sync {
        let base = self.inner.settings.bridge.clone();
        let host = Arc::clone(&self.inner.host);
        move |dir: PathBuf| {
            let mut settings = base.clone();
            settings.resource_dir = dir;
            // 与常驻辅助进程的 socket 分开放（文件名按本进程 PID 与启动序号，两个监管任务的序号会重复）
            settings.socket_dir = base.socket_dir.join("mp-sitebridge-trial");
            let _ = std::fs::create_dir_all(&settings.socket_dir);
            settings.restart_backoff = (Duration::from_hours(1), Duration::from_hours(1));
            let host = Arc::clone(&host);
            Box::pin(async move {
                let bridge = SiteBridge::start(settings.clone(), host);
                // 自检失败即结束（不等启动时限，也不按退避重试）
                let deadline = tokio::time::Instant::now() + settings.start_timeout;
                let result = loop {
                    match bridge.state() {
                        BridgeState::Ready(_) => {
                            break bridge.wait_ready(settings.start_timeout).await;
                        }
                        BridgeState::Failed(reason) => break Err(BridgeError::Unavailable(reason)),
                        BridgeState::Stopped => {
                            break Err(BridgeError::Unavailable("已停止".into()));
                        }
                        BridgeState::Starting if tokio::time::Instant::now() >= deadline => {
                            break Err(BridgeError::Unavailable("启动超时".into()));
                        }
                        BridgeState::Starting => {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                };
                bridge.shutdown().await;
                result
                    .map(|check| {
                        tracing::info!(
                            "站点资源包自检通过：{}，认证资源 {:?}，站点资源 {:?}",
                            check.extension,
                            check.auth_version,
                            check.indexer_version
                        );
                    })
                    .map_err(|e| e.to_string())
            })
        }
    }

    /// `POST /system/update/install`：确认安装。校验后立即返回，后台自检、替换资源目录并重启辅助进程。
    pub async fn install(&self) -> (bool, String) {
        let Some(manager) = self.update_manager() else {
            return (false, "当前运行环境不支持升级操作！".into());
        };
        let (prepared, message) = manager.request_install().await;
        if !prepared {
            return (false, message);
        }
        let this = self.clone();
        tokio::spawn(async move {
            let trial = this.trial();
            let trial: Trial<'_> = &trial;
            let (installed, message) = manager.apply_prepared_update(trial).await;
            if !installed {
                return;
            }
            tracing::info!("{message}，正在重启站点资源辅助进程");
            this.inner.bridge.restart();
            let timeout = this.inner.settings.bridge.start_timeout;
            match this.inner.bridge.wait_ready(timeout).await {
                Ok(_) => {
                    this.observe().await;
                    let _ = manager.get_status().await;
                }
                Err(error) => {
                    manager.mark_install_failed(&format!(
                        "站点资源包已安装，但辅助进程未能启动：{error}"
                    ));
                }
            }
        });
        (true, message)
    }

    /// 停止监视任务与辅助进程。
    pub async fn shutdown(&self) {
        let handle = self
            .inner
            .monitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            handle.abort();
        }
        if let Some(manager) = self.update_manager() {
            manager.wait_download().await;
        }
        self.inner.bridge.shutdown().await;
    }
}

/// 新增站点要的索引定义来源（`mp_site::SiteIndexerCatalog`）：未认证或不支持时为 `None`。
#[derive(Debug, Clone)]
pub struct ResourceCatalog(pub SiteResources);

impl mp_site::SiteIndexerCatalog for ResourceCatalog {
    fn indexer<'a>(
        &'a self,
        domain: &'a str,
    ) -> mp_site::mutation::BoxFuture<'a, Option<Map<String, Value>>> {
        Box::pin(async move {
            match self.0.indexer(domain).await {
                Ok(Value::Object(map)) if !map.is_empty() => Some(map),
                Ok(_) => None,
                Err(error) => {
                    tracing::warn!("读取站点 {domain} 的索引定义失败：{error}");
                    None
                }
            }
        })
    }
}

impl SitesApi for SiteResources {
    fn auth_level(&self) -> BoxFuture<'_, Result<i64, BridgeError>> {
        Box::pin(async move { Ok(self.refresh_level().await) })
    }
    fn authsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(SiteResources::authsites(self))
    }
    fn indexsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(SiteResources::indexsites(self))
    }
    fn indexer<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, Result<Value, BridgeError>> {
        Box::pin(SiteResources::indexer(self, domain))
    }
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, BridgeError>> {
        Box::pin(self.bridge().get_indexers())
    }
    fn check<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(self.bridge().check(domain))
    }
    fn check_user<'a>(
        &'a self,
        site: Option<&'a str>,
        params: Option<Value>,
    ) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(SiteResources::check_user(self, site, params))
    }
}
