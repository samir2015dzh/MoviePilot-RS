//! 浏览器仿真（工单 #70）：每次页面渲染或站点登录拉起一个 Python 工作进程（`helper/browser_worker.py`），
//! 在其中按需导入 `CloakBrowser`；本模块负责排队、时限与整棵进程树的清理。
//!
//! # 为什么单独起进程
//!
//! 站点资源辅助进程常驻并持有认证状态，只有少量线程处理资源包调用。同步 Playwright 绑定创建它的线程，一次操作可达
//! 数分钟；放进同一进程会占满这些线程，驱动卡死时也只能连辅助进程一起杀掉。单独进程互不影响，平时也不占内存。
//!
//! # 时限与清理
//!
//! 工作进程报告当前阶段，计时在本进程：启动与每次浏览器操作不超过 `operation_timeout`，关闭不超过 `close_timeout`，
//! 两次操作之间不超过 [`BrowserSettings::idle_timeout`]。操作完成、超时、工作进程崩溃、调用方放弃或系统停止时，
//! 都强杀整棵进程树并确认没有存活成员后才归还名额。本进程自己崩溃时，工作进程发现连接断开后自行清理。

use std::collections::VecDeque;
use std::hash::{BuildHasher, Hasher};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

use crate::conn::Conn;
use crate::error::BridgeError;
use crate::helper_files::{BROWSER_ENTRY, install_helper};
use crate::host::{
    BoxFuture, HelperLogLevel, HostError, HostErrorKind, HostServices, HttpRequest, HttpResponse,
    SiteOperReply,
};
use crate::proctree::{OWNER_ENV, kill_tree};

/// 清理进程树的时限。
const CLEAN_TIMEOUT: Duration = Duration::from_secs(10);
/// 本模块的 future 被直接丢弃（运行时退出）时，同步清理的时限。
const DROP_CLEAN_TIMEOUT: Duration = Duration::from_secs(2);
/// 单次 `run` 调用的上限；实际时限由各阶段决定。
const RUN_LIMIT: Duration = Duration::from_hours(24);
/// 排队期间重新读取并发上限的间隔。
const LIMIT_REFRESH: Duration = Duration::from_secs(1);
/// 工作进程异常退出时附带的标准错误行数。
const STDERR_TAIL: usize = 5;

/// 并发上限与时限（`CLOAKBROWSER_*` 配置），每次任务与排队时读取，支持热更新。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserLimits {
    /// 同时存活的浏览器实例上限（至少 1）
    pub max_concurrency: usize,
    /// 等待名额的时限
    pub queue_timeout: Duration,
    /// 启动及单次浏览器操作的时限
    pub operation_timeout: Duration,
    /// 关闭宽限
    pub close_timeout: Duration,
}

impl BrowserLimits {
    /// 从部署配置读取。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        let seconds = |value: i64| Duration::from_secs(u64::try_from(value).unwrap_or(1).max(1));
        Self {
            max_concurrency: usize::try_from(settings.cloakbrowser_max_concurrency)
                .unwrap_or(1)
                .max(1),
            queue_timeout: seconds(settings.cloakbrowser_queue_timeout),
            operation_timeout: seconds(settings.cloakbrowser_operation_timeout),
            close_timeout: seconds(settings.cloakbrowser_close_timeout),
        }
    }
}

/// 读取当前并发上限与时限。
pub type LimitsSource = Arc<dyn Fn() -> BrowserLimits + Send + Sync>;

/// 部署参数。
#[derive(Debug, Clone)]
pub struct BrowserSettings {
    /// 装有 `cloakbrowser`、`lxml`（容器内另需 `pyvirtualdisplay`）的 Python 解释器
    pub python: PathBuf,
    /// 工作进程脚本写入的目录（每次启动前用内嵌版本覆盖）
    pub helper_dir: PathBuf,
    /// 两次浏览器操作之间的最长空闲时间（验证码识别、挑战页等待等）
    pub idle_timeout: Duration,
    /// 额外的 Python 模块目录（只供测试放替身 `cloakbrowser`，生产保持为空）
    pub python_path: Vec<PathBuf>,
}

impl BrowserSettings {
    /// 按默认时限构造。
    #[must_use]
    pub fn new(python: PathBuf, helper_dir: PathBuf) -> Self {
        Self {
            python,
            helper_dir,
            idle_timeout: Duration::from_mins(15),
            python_path: Vec::new(),
        }
    }
}

/// 浏览器代理（Python `PROXY_SERVER`）。
#[derive(Clone, PartialEq, Eq)]
pub struct BrowserProxy {
    /// 不含账号的代理地址
    pub server: String,
    /// 用户名
    pub username: Option<String>,
    /// 密码
    pub password: Option<String>,
}

impl std::fmt::Debug for BrowserProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserProxy")
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

impl BrowserProxy {
    /// 交给浏览器或 `FlareSolverr` 的形态：没有账号时只有地址。
    #[must_use]
    pub fn to_json(&self, server_key: &str) -> Value {
        let mut object = Map::new();
        object.insert(server_key.into(), json!(self.server));
        for (key, value) in [("username", &self.username), ("password", &self.password)] {
            if let Some(value) = value.as_ref().filter(|v| !v.is_empty()) {
                object.insert(key.into(), json!(value));
            }
        }
        Value::Object(object)
    }
}

/// 一次浏览器任务打开的页面。
#[derive(Clone, PartialEq, Eq)]
pub struct BrowserPage {
    /// 页面地址
    pub url: String,
    /// 附加的 Cookie 请求头
    pub cookies: Option<String>,
    /// User-Agent；`None` 用浏览器默认值
    pub ua: Option<String>,
    /// 代理
    pub proxy: Option<BrowserProxy>,
    /// 是否无界面（Python 版默认有界面）
    pub headless: bool,
    /// 打开页面的时限（秒）
    pub timeout: u64,
    /// 拟人化输入
    pub humanize: bool,
    /// 拟人化输入预设
    pub human_preset: String,
    /// 登录时页面必须仍在 `url` 的主机上才填写账号
    pub same_host: bool,
}

impl std::fmt::Debug for BrowserPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserPage")
            .field("headless", &self.headless)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// 站点登录凭据。
#[derive(Clone, PartialEq, Eq)]
pub struct BrowserCredentials {
    /// 用户名
    pub username: String,
    /// 密码
    pub password: String,
    /// 二步验证码或密钥
    pub two_step_code: Option<String>,
}

impl std::fmt::Debug for BrowserCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BrowserCredentials")
    }
}

/// 登录结果（Python 的 Cookie、User-Agent、错误说明三元组）。
#[derive(Clone, PartialEq, Eq)]
pub struct BrowserLogin {
    /// Cookie 请求头文本；登录失败时为 `None`
    pub cookie: Option<String>,
    /// 浏览器 User-Agent
    pub ua: Option<String>,
    /// 失败说明；成功时为空
    pub message: String,
}

impl std::fmt::Debug for BrowserLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserLogin")
            .field("success", &self.cookie.is_some())
            .field("message", &self.message)
            .finish_non_exhaustive()
    }
}

/// 验证码图片请求。
#[derive(Clone, PartialEq, Eq)]
pub struct CaptchaRequest {
    /// 图片绝对地址
    pub url: String,
    /// 当前会话 Cookie
    pub cookie: String,
    /// 浏览器 User-Agent
    pub ua: String,
}

impl std::fmt::Debug for CaptchaRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CaptchaRequest")
    }
}

/// 下载并识别验证码；识别不出时为空字符串，`Err` 的说明会出现在登录失败文案里。
pub type CaptchaPort =
    Arc<dyn Fn(CaptchaRequest) -> BoxFuture<'static, Result<String, String>> + Send + Sync>;

/// 浏览器任务没有得出结果。页面打不开等操作失败不在此列（按 Python 版记日志并返回空结果）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrowserError {
    /// 解释器不可用或缺少需要的包
    #[error("浏览器仿真功能不可用：{0}")]
    Unavailable(String),
    /// 等待名额超时
    #[error("等待浏览器名额超时，已有实例仍被占用，请稍后重试")]
    QueueTimeout,
    /// 系统正在停止或调用方已放弃
    #[error("浏览器请求已取消或系统正在停止")]
    Cancelled,
    /// 启动超时
    #[error("浏览器启动超时或被中断，实例已撤销")]
    LaunchTimeout,
    /// 单次浏览器操作（或操作间隔）超时
    #[error("浏览器操作超时或被中断，实际执行结果未知，实例已撤销")]
    OperationTimeout {
        /// 页面已打开、正在填写登录表单
        in_login: bool,
    },
    /// 工作进程异常退出
    #[error("浏览器工作进程异常退出：{0}")]
    Crashed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Launch,
    Page,
    Login,
    Close,
}

#[derive(Debug, Clone, Copy)]
struct Phase {
    stage: Stage,
    deadline: Instant,
}

impl Phase {
    fn expired(self) -> BrowserError {
        match self.stage {
            Stage::Launch => BrowserError::LaunchTimeout,
            stage => BrowserError::OperationTimeout {
                in_login: stage == Stage::Login,
            },
        }
    }
}

/// 日志脱敏：任务带入的凭据（工作进程自己产生的验证码、会话 Cookie 由它在发出前去掉）。
#[derive(Clone, Default)]
struct Secrets(Vec<String>);

impl Secrets {
    fn new<'a>(values: impl IntoIterator<Item = Option<&'a String>>) -> Self {
        let mut secrets: Vec<String> = values
            .into_iter()
            .flatten()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .collect();
        secrets.sort_by_key(|value| std::cmp::Reverse(value.len()));
        Self(secrets)
    }

    fn clean(&self, text: &str) -> String {
        self.0
            .iter()
            .fold(text.to_owned(), |text, secret| text.replace(secret, "***"))
    }
}

/// 工作进程回调的宿主端。
struct WorkerHost {
    phase: watch::Sender<Phase>,
    result: StdMutex<Option<Value>>,
    secrets: Secrets,
    captcha: Option<CaptchaPort>,
}

impl WorkerHost {
    fn take_result(&self) -> Option<Value> {
        self.result
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

impl HostServices for WorkerHost {
    fn config(&self, _name: &str) -> Option<Value> {
        None
    }

    fn site_oper<'a>(
        &'a self,
        method: &'a str,
        _args: &'a [Value],
        _kwargs: &'a Map<String, Value>,
    ) -> BoxFuture<'a, Result<SiteOperReply, HostError>> {
        Box::pin(async move { Err(HostError::unsupported(&format!("SiteOper.{method}"))) })
    }

    fn http(&self, _request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, HostError>> {
        Box::pin(async { Err(HostError::unsupported("HTTP 请求")) })
    }

    fn callback<'a>(
        &'a self,
        method: &'a str,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            let Some(captcha) = self
                .captcha
                .as_ref()
                .filter(|_| method == "browser.captcha")
            else {
                return Err(HostError::unsupported(&format!("回调 {method}")));
            };
            let text = |key: &str| {
                params
                    .get(key)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            captcha(CaptchaRequest {
                url: text("url"),
                cookie: text("cookie"),
                ua: text("ua"),
            })
            .await
            .map(Value::String)
            .map_err(|message| HostError::new(HostErrorKind::Other, message))
        })
    }

    fn notification(&self, method: &str, params: &Value) {
        match method {
            "browser.phase" => {
                let stage = match params.get("stage").and_then(Value::as_str) {
                    Some("launch") => Stage::Launch,
                    Some("callback") => Stage::Login,
                    Some("close") => Stage::Close,
                    _ => Stage::Page,
                };
                let timeout = params
                    .get("timeout")
                    .and_then(Value::as_f64)
                    .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                    .unwrap_or_default();
                self.phase.send_replace(Phase {
                    stage,
                    deadline: Instant::now() + timeout,
                });
            }
            "browser.result" => {
                *self.result.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(params.get("value").cloned().unwrap_or(Value::Null));
            }
            _ => tracing::debug!(target: "browser", "忽略浏览器工作进程通知 {method}"),
        }
    }

    fn log(&self, level: HelperLogLevel, message: &str) {
        let message = self.secrets.clean(message);
        match level {
            HelperLogLevel::Debug => tracing::debug!(target: "browser", "{message}"),
            HelperLogLevel::Info => tracing::info!(target: "browser", "{message}"),
            HelperLogLevel::Warning => tracing::warn!(target: "browser", "{message}"),
            HelperLogLevel::Error => tracing::error!(target: "browser", "{message}"),
        }
    }
}

#[derive(Default)]
struct GateState {
    active: usize,
    next: u64,
    queue: VecDeque<(u64, oneshot::Sender<Permit>)>,
}

/// 先来先得的浏览器名额。调低上限不撤销已在运行的实例。
struct Gate {
    limits: LimitsSource,
    state: StdMutex<GateState>,
    active: watch::Sender<usize>,
}

/// 一个名额，覆盖实例从启动到确认清理完成的整个存活期。
struct Permit(Arc<Gate>);

impl Drop for Permit {
    fn drop(&mut self) {
        {
            let mut state = self.0.lock();
            state.active -= 1;
            self.0.active.send_replace(state.active);
        }
        self.0.pump();
    }
}

/// 排队票据：离开作用域即撤销。
struct Ticket<'a>(&'a Arc<Gate>, u64);

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        self.0.lock().queue.retain(|(id, _)| *id != self.1);
    }
}

impl Gate {
    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 按到达顺序把空闲名额交给等待者。
    fn pump(self: &Arc<Self>) {
        let limit = (self.limits)().max_concurrency.max(1);
        loop {
            let waiter = {
                let mut state = self.lock();
                if state.active >= limit {
                    return;
                }
                let Some((_, waiter)) = state.queue.pop_front() else {
                    return;
                };
                state.active += 1;
                self.active.send_replace(state.active);
                waiter
            };
            // 等待者恰好放弃时，名额随返回的 Permit 释放。
            let _ = waiter.send(Permit(Arc::clone(self)));
        }
    }

    async fn acquire(self: &Arc<Self>, timeout: Duration) -> Option<Permit> {
        let (sender, mut receiver) = oneshot::channel();
        let ticket = {
            let mut state = self.lock();
            let id = state.next;
            state.next += 1;
            state.queue.push_back((id, sender));
            Ticket(self, id)
        };
        let wait = async {
            loop {
                self.pump();
                if let Ok(permit) = tokio::time::timeout(LIMIT_REFRESH, &mut receiver).await {
                    return permit.ok();
                }
            }
        };
        let permit = tokio::time::timeout(timeout, wait).await.ok().flatten();
        drop(ticket);
        permit
    }
}

struct Inner {
    settings: BrowserSettings,
    gate: Arc<Gate>,
    stop: watch::Sender<bool>,
    install: StdMutex<()>,
    sequence: AtomicU64,
}

/// 浏览器任务池。克隆共享名额。
#[derive(Clone)]
pub struct BrowserPool {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for BrowserPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserPool")
            .field("active", &self.active())
            .finish_non_exhaustive()
    }
}

/// 进程树的归属标记；没有正常清理就离开作用域时同步清理。
struct Tree {
    owner: String,
    cleaned: bool,
}

impl Tree {
    async fn clean(mut self) {
        let owner = self.owner.clone();
        let result = tokio::task::spawn_blocking(move || kill_tree(&owner, CLEAN_TIMEOUT)).await;
        self.cleaned = result.is_ok();
        if let Ok(Err(count)) = result {
            tracing::error!(target: "browser", "仍有 {count} 个浏览器进程未能终止");
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if !self.cleaned {
            let _ = kill_tree(&self.owner, DROP_CLEAN_TIMEOUT);
        }
    }
}

/// 工作进程标准错误的末尾几行（已脱敏）。
type StderrTail = Arc<StdMutex<VecDeque<String>>>;

struct Task {
    request: Value,
    secrets: Secrets,
    captcha: Option<CaptchaPort>,
    limits: BrowserLimits,
}

impl BrowserPool {
    /// 建立任务池；第一次任务前不启动任何进程。
    #[must_use]
    pub fn new(settings: BrowserSettings, limits: LimitsSource) -> Self {
        Self {
            inner: Arc::new(Inner {
                settings,
                gate: Arc::new(Gate {
                    limits,
                    state: StdMutex::default(),
                    active: watch::channel(0).0,
                }),
                stop: watch::channel(false).0,
                install: StdMutex::new(()),
                sequence: AtomicU64::new(0),
            }),
        }
    }

    /// 占用名额的实例数。
    #[must_use]
    pub fn active(&self) -> usize {
        self.inner.gate.lock().active
    }

    /// 渲染页面并返回源码；页面打不开时为 `None`（原因已写日志）。
    ///
    /// # Errors
    ///
    /// 见 [`BrowserError`]。
    pub async fn render(&self, page: &BrowserPage) -> Result<Option<String>, BrowserError> {
        let value = self.run("render", page, None, None).await?;
        Ok(value.as_str().map(str::to_owned))
    }

    /// 打开登录页完成登录，取回 Cookie；页面打不开时为 `None`（原因已写日志）。
    ///
    /// # Errors
    ///
    /// 见 [`BrowserError`]。
    pub async fn login(
        &self,
        page: &BrowserPage,
        credentials: &BrowserCredentials,
        captcha: CaptchaPort,
    ) -> Result<Option<BrowserLogin>, BrowserError> {
        let value = self
            .run("login", page, Some(credentials), Some(captcha))
            .await?;
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        Ok(value.is_object().then(|| BrowserLogin {
            cookie: text("cookie"),
            ua: text("ua"),
            message: text("message").unwrap_or_default(),
        }))
    }

    /// 通知停止：拒绝新任务，中断排队与运行中的任务。不等待清理完成，见 [`Self::shutdown`]。
    pub fn begin_shutdown(&self) {
        self.inner.stop.send_replace(true);
    }

    /// 停止并等到所有浏览器进程清理完毕。
    pub async fn shutdown(&self) {
        self.begin_shutdown();
        let mut active = self.inner.gate.active.subscribe();
        let _ = active.wait_for(|count| *count == 0).await;
    }

    async fn run(
        &self,
        operation: &str,
        page: &BrowserPage,
        credentials: Option<&BrowserCredentials>,
        captcha: Option<CaptchaPort>,
    ) -> Result<Value, BrowserError> {
        let limits = (self.inner.gate.limits)();
        let mut stop = self.inner.stop.subscribe();
        let permit = tokio::select! {
            biased;
            () = stopped(&mut stop) => return Err(BrowserError::Cancelled),
            permit = self.inner.gate.acquire(limits.queue_timeout) => {
                permit.ok_or(BrowserError::QueueTimeout)?
            }
        };
        let proxy = page.proxy.as_ref();
        let task = Task {
            secrets: Secrets::new([
                page.cookies.as_ref(),
                credentials.map(|c| &c.password),
                credentials.and_then(|c| c.two_step_code.as_ref()),
                proxy.and_then(|p| p.username.as_ref()),
                proxy.and_then(|p| p.password.as_ref()),
            ]),
            request: json!({
                "operation": operation,
                "url": page.url,
                "cookies": page.cookies,
                "ua": page.ua,
                "proxy": proxy.map(|p| p.to_json("server")),
                "headless": page.headless,
                "timeout": page.timeout,
                "humanize": page.humanize,
                "human_preset": page.human_preset,
                "username": credentials.map(|c| &c.username),
                "password": credentials.map(|c| &c.password),
                "two_step_code": credentials.and_then(|c| c.two_step_code.as_ref()),
                "same_host": page.same_host,
                "limits": {
                    "operation": limits.operation_timeout.as_secs_f64(),
                    "close": limits.close_timeout.as_secs_f64(),
                    "idle": self.inner.settings.idle_timeout.as_secs_f64(),
                },
            }),
            captcha,
            limits,
        };
        // 任务放进独立的异步任务：调用方中途放弃时（`abandon` 随之丢弃），清理仍会做完。
        let (abandon, abandoned) = oneshot::channel::<()>();
        let inner = Arc::clone(&self.inner);
        let outcome =
            tokio::spawn(async move { inner.execute(permit, task, stop, abandoned).await }).await;
        drop(abandon);
        outcome.unwrap_or_else(|error| Err(BrowserError::Crashed(error.to_string())))
    }
}

impl Inner {
    fn owner(&self) -> String {
        let random = || std::hash::RandomState::new().build_hasher().finish();
        format!(
            "{}-{}-{:016x}{:016x}",
            std::process::id(),
            self.sequence.fetch_add(1, Ordering::SeqCst),
            random(),
            random()
        )
    }

    /// 拉起工作进程，返回进程、连接与标准错误末尾几行。
    fn spawn(
        &self,
        owner: &str,
        host: Arc<WorkerHost>,
    ) -> Result<(Child, Arc<Conn>, StderrTail), BrowserError> {
        let unavailable = |what: &str, error: &dyn std::fmt::Display| {
            BrowserError::Unavailable(format!("{what}：{error}"))
        };
        let settings = &self.settings;
        {
            let _guard = self.install.lock().unwrap_or_else(PoisonError::into_inner);
            install_helper(&settings.helper_dir)
                .map_err(|e| unavailable("写入工作进程脚本失败", &e))?;
        }
        let (ours, theirs) =
            StdUnixStream::pair().map_err(|e| unavailable("无法建立进程间连接", &e))?;
        let stream = ours
            .set_nonblocking(true)
            .and_then(|()| UnixStream::from_std(ours))
            .map_err(|e| unavailable("无法建立进程间连接", &e))?;
        let mut command = Command::new(&settings.python);
        command
            .arg("-I")
            .arg(settings.helper_dir.join(BROWSER_ENTRY));
        for path in &settings.python_path {
            command.arg("--path").arg(path);
        }
        let mut child = command
            .env(OWNER_ENV, owner)
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| unavailable("无法启动 Python 解释器", &e))?;
        // 关闭本进程手里的对端，否则工作进程退出后读不到连接断开。
        drop(command);
        let tail = Arc::new(StdMutex::new(VecDeque::new()));
        if let Some(stderr) = child.stderr.take() {
            let tail = Arc::clone(&tail);
            let secrets = host.secrets.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let line = secrets.clean(&line);
                    tracing::debug!(target: "browser", "{line}");
                    let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
                    if tail.len() == STDERR_TAIL {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
            });
        }
        Ok((child, Conn::start(stream, host), tail))
    }

    async fn execute(
        &self,
        permit: Permit,
        task: Task,
        stop: watch::Receiver<bool>,
        abandoned: oneshot::Receiver<()>,
    ) -> Result<Value, BrowserError> {
        let tree = Tree {
            owner: self.owner(),
            cleaned: false,
        };
        let host = Arc::new(WorkerHost {
            phase: watch::channel(Phase {
                stage: Stage::Launch,
                deadline: Instant::now() + task.limits.operation_timeout,
            })
            .0,
            result: StdMutex::new(None),
            secrets: task.secrets,
            captcha: task.captcha,
        });
        let (mut child, conn, stderr) = match self.spawn(&tree.owner, Arc::clone(&host)) {
            Ok(spawned) => spawned,
            Err(error) => {
                tree.clean().await;
                return Err(error);
            }
        };
        let outcome = drive(&mut child, &conn, &host, task.request, stop, abandoned).await;
        tree.clean().await;
        let _ = child.start_kill();
        let _ = tokio::time::timeout(CLEAN_TIMEOUT, child.wait()).await;
        drop(permit);
        // 结果在关闭浏览器之前发出：关闭超时或随后崩溃都不影响已取得的结果。
        if let Some(result) = host.take_result() {
            if let Err(error) = &outcome {
                tracing::warn!(target: "browser", "浏览器关闭异常，已强制回收本次实例：{error}");
            }
            return Ok(result);
        }
        match outcome {
            Err(BrowserError::Crashed(reason)) => {
                let tail: Vec<String> = stderr
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .cloned()
                    .collect();
                Err(BrowserError::Crashed(if tail.is_empty() {
                    reason
                } else {
                    format!("{reason}（{}）", tail.join(" | "))
                }))
            }
            other => other.map(|()| Value::Null),
        }
    }
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopped| *stopped).await;
}

/// 发出任务并按阶段计时，直到工作进程答复、退出、超时或任务被取消。
async fn drive(
    child: &mut Child,
    conn: &Conn,
    host: &WorkerHost,
    request: Value,
    mut stop: watch::Receiver<bool>,
    mut abandoned: oneshot::Receiver<()>,
) -> Result<(), BrowserError> {
    let mut phase = host.phase.subscribe();
    let call = conn.call("run", request, RUN_LIMIT);
    tokio::pin!(call);
    loop {
        let current = *phase.borrow_and_update();
        tokio::select! {
            reply = &mut call => {
                return match reply {
                    Ok(reply) => match reply.get("unavailable").and_then(Value::as_str) {
                        Some(reason) => Err(BrowserError::Unavailable(reason.to_owned())),
                        None => Ok(()),
                    },
                    Err(BridgeError::Closed) => Err(exited(child).await),
                    Err(error) => Err(BrowserError::Crashed(host.secrets.clean(&error.to_string()))),
                };
            }
            _ = child.wait() => {
                // 等读任务收完缓冲里的消息，已发出的结果不能丢。
                let mut closed = conn.closed_watch();
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    closed.wait_for(|closed| *closed),
                )
                .await;
                return Err(exited(child).await);
            }
            _ = phase.changed() => {}
            () = tokio::time::sleep_until(current.deadline) => return Err(current.expired()),
            () = stopped(&mut stop) => return Err(BrowserError::Cancelled),
            _ = &mut abandoned => return Err(BrowserError::Cancelled),
        }
    }
}

async fn exited(child: &mut Child) -> BrowserError {
    let status = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
    BrowserError::Crashed(match status {
        Ok(Ok(status)) => status.to_string(),
        Ok(Err(error)) => error.to_string(),
        Err(_) => "连接断开".to_owned(),
    })
}
