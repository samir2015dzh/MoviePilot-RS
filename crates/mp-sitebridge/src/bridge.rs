//! 辅助进程监管：拉起、自检、心跳、崩溃重启，以及 `SitesHelper` 9 个接口的调用入口。

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixListener;
use tokio::process::{Child, Command};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::conn::Conn;
use crate::error::BridgeError;
use crate::helper_files::install_helper;
use crate::host::HostServices;

/// 辅助进程协议版本（与 `sitebridge_helper.py` 的 `PROTOCOL_VERSION` 一致）。
pub const PROTOCOL_VERSION: i64 = 1;

/// 监管参数。
#[derive(Debug, Clone)]
pub struct SiteBridgeSettings {
    /// Python 解释器；版本必须与资源包的编译版本一致（目前 3.14）
    pub python: PathBuf,
    /// 辅助进程脚本写入的目录（每次启动前用内嵌版本覆盖）
    pub helper_dir: PathBuf,
    /// 资源包目录（`sites.cpython-*.so` 与 `user.sites.v3.bin`）
    pub resource_dir: PathBuf,
    /// 放 Unix socket 的目录（路径总长不能超过约 100 字节）
    pub socket_dir: PathBuf,
    /// 等待连接与自检的时限
    pub start_timeout: Duration,
    /// 单次调用时限
    pub call_timeout: Duration,
    /// 心跳间隔
    pub heartbeat_interval: Duration,
    /// 心跳响应时限，超时判定辅助进程卡死并重启
    pub heartbeat_timeout: Duration,
    /// 重启退避的起点与上限（失败后翻倍；稳定运行一分钟后归零）
    pub restart_backoff: (Duration, Duration),
    /// 辅助进程并发处理请求的线程数
    pub workers: usize,
    /// 资源目录没有编译扩展时接受 `sites.py`（只供测试用合成扩展，生产保持 `false`）
    pub allow_source_extension: bool,
}

impl SiteBridgeSettings {
    /// 按默认时限构造。
    #[must_use]
    pub fn new(python: PathBuf, helper_dir: PathBuf, resource_dir: PathBuf) -> Self {
        Self {
            python,
            helper_dir,
            resource_dir,
            socket_dir: std::env::temp_dir(),
            start_timeout: Duration::from_mins(1),
            call_timeout: Duration::from_mins(1),
            heartbeat_interval: Duration::from_secs(15),
            heartbeat_timeout: Duration::from_secs(5),
            restart_backoff: (Duration::from_secs(1), Duration::from_mins(1)),
            workers: 4,
            allow_source_extension: false,
        }
    }
}

/// 辅助进程自检结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfCheck {
    /// 辅助进程的 Python 版本
    pub python: String,
    /// 加载的扩展文件名
    pub extension: String,
    /// 认证资源版本
    pub auth_version: Option<String>,
    /// 站点资源版本
    pub indexer_version: Option<String>,
    /// 当前可用的站点索引数（未认证时为 0）
    pub indexer_count: u64,
    /// 辅助进程 PID
    pub pid: Option<u32>,
}

/// 监管状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeState {
    /// 正在拉起或自检
    Starting,
    /// 就绪
    Ready(SelfCheck),
    /// 最近一次启动或运行失败，等待退避后重试
    Failed(String),
    /// 已停止
    Stopped,
}

struct Inner {
    settings: SiteBridgeSettings,
    host: Arc<dyn HostServices>,
    state: watch::Sender<BridgeState>,
    conn: StdMutex<Option<Arc<Conn>>>,
    wake: Notify,
    stop: watch::Sender<bool>,
    restarts: AtomicU64,
    launches: AtomicU64,
}

/// 站点资源辅助进程。克隆共享同一个进程。
#[derive(Clone)]
pub struct SiteBridge {
    inner: Arc<Inner>,
    supervisor: Arc<StdMutex<Option<JoinHandle<()>>>>,
}

impl std::fmt::Debug for SiteBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SiteBridge")
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

fn pair(value: Value) -> Result<(bool, String), BridgeError> {
    match value {
        Value::Array(items) if items.len() == 2 => Ok((
            items[0].as_bool().unwrap_or(false),
            items[1].as_str().unwrap_or_default().to_owned(),
        )),
        other => Err(BridgeError::Protocol(format!(
            "期望 (bool, str)，得到 {other}"
        ))),
    }
}

impl SiteBridge {
    /// 启动监管任务（需要在 tokio 运行时内调用）。
    #[must_use]
    pub fn start(settings: SiteBridgeSettings, host: Arc<dyn HostServices>) -> Self {
        let inner = Arc::new(Inner {
            settings,
            host,
            state: watch::channel(BridgeState::Starting).0,
            conn: StdMutex::new(None),
            wake: Notify::new(),
            stop: watch::channel(false).0,
            restarts: AtomicU64::new(0),
            launches: AtomicU64::new(0),
        });
        let handle = tokio::spawn(supervise(Arc::clone(&inner)));
        Self {
            inner,
            supervisor: Arc::new(StdMutex::new(Some(handle))),
        }
    }

    /// 当前状态。
    #[must_use]
    pub fn state(&self) -> BridgeState {
        self.inner.state.borrow().clone()
    }

    /// 异常退出或卡死后被重启的次数（不含首次启动）。
    #[must_use]
    pub fn restart_count(&self) -> u64 {
        self.inner.restarts.load(Ordering::SeqCst)
    }

    fn connection_alive(&self) -> bool {
        self.inner
            .conn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|conn| !conn.is_closed())
    }

    /// 等待就绪。
    ///
    /// # Errors
    ///
    /// 超时未就绪返回 [`BridgeError::Unavailable`]（附最近失败原因）。
    pub async fn wait_ready(&self, timeout: Duration) -> Result<SelfCheck, BridgeError> {
        let mut state = self.inner.state.subscribe();
        let waited = tokio::time::timeout(timeout, async {
            loop {
                let current = state.borrow_and_update().clone();
                match current {
                    // 连接已断而监管任务尚未更新状态时，等它重启后的新状态
                    BridgeState::Ready(check) if self.connection_alive() => return Ok(check),
                    BridgeState::Stopped => {
                        return Err(BridgeError::Unavailable("已停止".into()));
                    }
                    _ => {}
                }
                if state.changed().await.is_err() {
                    return Err(BridgeError::Unavailable("已停止".into()));
                }
            }
        })
        .await;
        waited.unwrap_or_else(|_| {
            Err(BridgeError::Unavailable(match self.state() {
                BridgeState::Failed(reason) => reason,
                BridgeState::Stopped => "已停止".into(),
                _ => "正在启动".into(),
            }))
        })
    }

    /// 结束当前辅助进程并立即重新拉起（资源包更新后调用）。
    pub fn restart(&self) {
        let conn = self
            .inner
            .conn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(conn);
        self.inner.state.send_replace(BridgeState::Starting);
        self.inner.wake.notify_one();
    }

    /// 停止辅助进程与监管任务。
    pub async fn shutdown(&self) {
        self.inner.stop.send_replace(true);
        let handle = self
            .supervisor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
        self.inner.state.send_replace(BridgeState::Stopped);
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, BridgeError> {
        let timeout = self.inner.settings.call_timeout;
        self.wait_ready(timeout).await?;
        let conn = self
            .inner
            .conn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| BridgeError::Unavailable("正在重启".into()))?;
        conn.call(method, params, timeout).await
    }

    /// 全部可用站点索引配置（`SitesHelper.get_indexers`）；未认证时为空。
    ///
    /// # Errors
    ///
    /// 见 [`BridgeError`]。
    pub async fn get_indexers(&self) -> Result<Vec<Value>, BridgeError> {
        match self.call("get_indexers", json!({})).await? {
            Value::Array(items) => Ok(items),
            Value::Null => Ok(Vec::new()),
            other => Err(BridgeError::Protocol(format!("get_indexers 返回 {other}"))),
        }
    }

    /// 按规范域名取单个索引配置（`get_indexer`）。扩展在未认证或不存在时返回空字典 `{}`，
    /// 这里原样返回（调用方按 Python 的真值判断处理）。
    ///
    /// # Errors
    ///
    /// 见 [`BridgeError`]。
    pub async fn get_indexer(&self, domain: &str) -> Result<Option<Value>, BridgeError> {
        let value = self.call("get_indexer", json!({"domain": domain})).await?;
        Ok((!value.is_null()).then_some(value))
    }

    /// 内置站点索引目录（`get_indexsites`）。
    ///
    /// # Errors
    ///
    /// 见 [`BridgeError`]。
    pub async fn get_indexsites(&self) -> Result<Value, BridgeError> {
        self.call("get_indexsites", json!({})).await
    }

    /// 认证站点配置（`get_authsites`）。
    ///
    /// # Errors
    ///
    /// 见 [`BridgeError`]。
    pub async fn get_authsites(&self) -> Result<Value, BridgeError> {
        self.call("get_authsites", json!({})).await
    }

    /// 用户站点认证（`check_user`）：`site` 与 `params` 都为空时按 `AUTH_SITE` 与环境变量认证。
    /// `params` 的键要先按 Python `normalize_site_auth_params` 规范成 `站点_字段` 大写形态。
    ///
    /// # Errors
    ///
    /// 见 [`BridgeError`]；认证失败本身是 `Ok((false, 原因))`。
    pub async fn check_user(
        &self,
        site: Option<&str>,
        params: Option<Value>,
    ) -> Result<(bool, String), BridgeError> {
        pair(
            self.call(
                "check_user",
                json!({"site": site, "params": params.unwrap_or(Value::Null)}),
            )
            .await?,
        )
    }

    /// 站点流控检查（`check(domain)`）：`domain` 必须是规范域名键。返回是否受限及原因。
    ///
    /// # Errors
    ///
    /// 见 [`BridgeError`]。
    pub async fn check(&self, domain: &str) -> Result<(bool, String), BridgeError> {
        pair(self.call("check", json!({"domain": domain})).await?)
    }

    /// 用户认证等级（`auth_level`，未认证为 1）。
    ///
    /// # Errors
    ///
    /// 见 [`BridgeError`]。
    pub async fn auth_level(&self) -> Result<i64, BridgeError> {
        let value = self.call("auth_level", json!({})).await?;
        value
            .as_i64()
            .ok_or_else(|| BridgeError::Protocol(format!("auth_level 返回 {value}")))
    }

    /// 认证资源版本（`auth_version`）。
    ///
    /// # Errors
    ///
    /// 见 [`BridgeError`]。
    pub async fn auth_version(&self) -> Result<Option<String>, BridgeError> {
        Ok(text(&self.call("auth_version", json!({})).await?))
    }

    /// 站点资源版本（`indexer_version`）。
    ///
    /// # Errors
    ///
    /// 见 [`BridgeError`]。
    pub async fn indexer_version(&self) -> Result<Option<String>, BridgeError> {
        Ok(text(&self.call("indexer_version", json!({})).await?))
    }
}

struct Running {
    child: Child,
    conn: Arc<Conn>,
    check: SelfCheck,
}

async fn supervise(inner: Arc<Inner>) {
    let (min_backoff, max_backoff) = inner.settings.restart_backoff;
    let mut backoff = min_backoff;
    let mut stop = inner.stop.subscribe();
    let mut after_failure = false;
    loop {
        if *stop.borrow() {
            break;
        }
        inner.state.send_replace(BridgeState::Starting);
        inner.launches.fetch_add(1, Ordering::SeqCst);
        if after_failure {
            inner.restarts.fetch_add(1, Ordering::SeqCst);
        }
        let reason = match launch(&inner).await {
            Ok(mut running) => {
                tracing::info!(
                    target: "sitebridge",
                    "站点资源辅助进程就绪：Python {}，认证资源 {}，站点资源 {}，可用站点 {} 个",
                    running.check.python,
                    running.check.auth_version.as_deref().unwrap_or("-"),
                    running.check.indexer_version.as_deref().unwrap_or("-"),
                    running.check.indexer_count
                );
                *inner.conn.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(Arc::clone(&running.conn));
                inner
                    .state
                    .send_replace(BridgeState::Ready(running.check.clone()));
                let started = Instant::now();
                let reason = monitor(&inner, &mut running, &mut stop).await;
                inner
                    .conn
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                let _ = running.child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(5), running.child.wait()).await;
                if started.elapsed() >= Duration::from_mins(1) {
                    backoff = min_backoff;
                }
                reason
            }
            Err(reason) => Some(reason),
        };
        if *stop.borrow() {
            break;
        }
        let Some(reason) = reason else {
            // 主动 restart()：不退避
            after_failure = false;
            continue;
        };
        after_failure = true;
        tracing::warn!(target: "sitebridge", "站点资源辅助进程不可用：{reason}，{} 秒后重试", backoff.as_secs_f64());
        inner.state.send_replace(BridgeState::Failed(reason));
        tokio::select! {
            () = tokio::time::sleep(backoff) => {}
            () = inner.wake.notified() => {}
            _ = stop.changed() => {}
        }
        backoff = (backoff * 2).min(max_backoff);
    }
    inner.state.send_replace(BridgeState::Stopped);
}

/// 监视运行中的辅助进程；返回 `None` 表示主动重启，`Some(原因)` 表示异常。
async fn monitor(
    inner: &Inner,
    running: &mut Running,
    stop: &mut watch::Receiver<bool>,
) -> Option<String> {
    let mut closed = running.conn.closed_watch();
    let mut ticker = tokio::time::interval(inner.settings.heartbeat_interval);
    ticker.tick().await;
    loop {
        tokio::select! {
            status = running.child.wait() => {
                return Some(match status {
                    Ok(status) => format!("辅助进程退出（{status}）"),
                    Err(error) => format!("辅助进程状态未知：{error}"),
                });
            }
            _ = closed.changed() => {
                return Some("与辅助进程的连接断开".into());
            }
            () = inner.wake.notified() => {
                return None;
            }
            _ = stop.changed() => {
                return None;
            }
            _ = ticker.tick() => {
                let ping = running
                    .conn
                    .call("ping", json!({}), inner.settings.heartbeat_timeout)
                    .await;
                if let Err(error) = ping {
                    return Some(format!("心跳失败：{error}"));
                }
            }
        }
    }
}

fn socket_path(inner: &Inner) -> PathBuf {
    let seq = inner.launches.load(Ordering::SeqCst);
    inner
        .settings
        .socket_dir
        .join(format!("mp-sitebridge-{}-{seq}.sock", std::process::id()))
}

async fn launch(inner: &Inner) -> Result<Running, String> {
    let settings = &inner.settings;
    let entry =
        install_helper(&settings.helper_dir).map_err(|e| format!("写入辅助进程脚本失败：{e}"))?;
    let path = socket_path(inner);
    let _ = std::fs::remove_file(&path);
    let listener =
        UnixListener::bind(&path).map_err(|e| format!("无法监听 {}：{e}", path.display()))?;
    let mut command = Command::new(&settings.python);
    if settings.allow_source_extension {
        command.arg("-B");
    }
    command
        .arg("-I")
        .arg(&entry)
        .arg("--socket")
        .arg(&path)
        .arg("--resources")
        .arg(&settings.resource_dir)
        .arg("--workers")
        .arg(settings.workers.max(1).to_string());
    if settings.allow_source_extension {
        command.arg("--allow-source-extension");
    }
    let spawned = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        // 单独成组：发给整组的停止信号只由主进程处理，收尾期间辅助进程仍然可用。
        .process_group(0)
        .kill_on_drop(true)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            let _ = std::fs::remove_file(&path);
            return Err(format!(
                "无法启动 Python 解释器 {}：{error}",
                settings.python.display()
            ));
        }
    };
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::warn!(target: "sitebridge", "{line}");
            }
        });
    }
    let accepted = tokio::select! {
        accepted = tokio::time::timeout(settings.start_timeout, listener.accept()) => accepted,
        status = child.wait() => {
            let _ = std::fs::remove_file(&path);
            return Err(format!("辅助进程启动即退出（{}）", status.map_or_else(|e| e.to_string(), |s| s.to_string())));
        }
    };
    let _ = std::fs::remove_file(&path);
    let stream = match accepted {
        Ok(Ok((stream, _))) => stream,
        Ok(Err(error)) => return Err(format!("接受辅助进程连接失败：{error}")),
        Err(_) => return Err("辅助进程未在时限内连接".into()),
    };
    let conn = Conn::start(stream, Arc::clone(&inner.host));
    let reply = tokio::select! {
        reply = conn.call("selfcheck", json!({}), settings.start_timeout) => reply,
        status = child.wait() => {
            return Err(format!("辅助进程自检时退出（{}）", status.map_or_else(|e| e.to_string(), |s| s.to_string())));
        }
    };
    let reply = reply.map_err(|e| format!("自检失败：{e}"))?;
    let protocol = reply.get("protocol").and_then(Value::as_i64);
    if protocol != Some(PROTOCOL_VERSION) {
        return Err(format!("辅助进程协议版本不符：{protocol:?}"));
    }
    let pid = conn
        .hello()
        .and_then(|hello| hello.get("pid").and_then(Value::as_u64))
        .and_then(|pid| u32::try_from(pid).ok())
        .or_else(|| child.id());
    let check = SelfCheck {
        python: reply
            .get("python")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        extension: reply
            .get("extension")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        auth_version: reply.get("auth_version").and_then(text),
        indexer_version: reply.get("indexer_version").and_then(text),
        indexer_count: reply
            .get("indexer_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        pid,
    };
    Ok(Running { child, conn, check })
}
