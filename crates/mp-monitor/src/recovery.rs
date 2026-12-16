//! 监控恢复动作的有限等待执行单元（Python `app/monitor/recovery.py`）。
//!
//! FUSE/网络挂载的 block 型故障里，调用既不返回错误也不返回结果；任何超时参数都救不回一个已经发出的
//! `stat`。因此会触碰挂载的恢复动作一律放进独立任务执行，调用方只等待有限时间：超时后本轮不再等待，
//! 但任务句柄由执行器持有到真实终态，同一个 key 的上一个动作没结束前不再提交新的（避免在同一个死挂载
//! 上每个周期多泄漏一个任务）。挂载探测用可以被杀死的子进程。

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use indexmap::IndexMap;
use tokio::sync::watch;
use tracing::{error, warn};

/// 探测子进程超时后等待它响应 `SIGKILL` 的宽限秒数。
pub const PROBE_KILL_GRACE: u64 = 5;

/// 一次恢复动作的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryState {
    /// 在限定时间内执行完毕（内部失败也算完成，错误已记录）。
    Completed,
    /// 超时仍未返回，判定为 block 型挂载故障，本轮不再等待但继续持有任务。
    Timeout,
    /// 同 key 的上一个动作仍未结束（或执行器已封口），本次未提交。
    Busy,
}

impl RecoveryState {
    /// 稳定编码（Python 枚举值）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Timeout => "timeout",
            Self::Busy => "busy",
        }
    }
}

/// 一个恢复动作：返回 `Err` 时记录错误。
pub type RecoveryAction = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'static>>;

#[derive(Debug, Clone)]
struct Running {
    done: watch::Receiver<bool>,
}

impl Running {
    fn is_alive(&self) -> bool {
        !*self.done.borrow()
    }
}

#[derive(Debug, Default)]
struct State {
    running: HashMap<String, Running>,
    closed: bool,
}

/// 按 key 隔离的恢复任务执行器（Python `RecoveryExecutor`）。
#[derive(Debug, Default)]
pub struct RecoveryExecutor {
    state: Mutex<State>,
}

impl RecoveryExecutor {
    /// 新建（接受提交）。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn start(&self, key: &str, action: RecoveryAction) -> Option<Running> {
        let mut state = self.lock();
        if state.closed {
            return None;
        }
        if state.running.get(key).is_some_and(Running::is_alive) {
            return None;
        }
        let (tx, rx) = watch::channel(false);
        let running = Running { done: rx };
        state.running.insert(key.to_owned(), running.clone());
        let key = key.to_owned();
        // 登记与启动在同一临界区内完成，封口方必然能看到并等待这个任务。
        tokio::spawn(async move {
            match tokio::spawn(action).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => error!("执行目录监控恢复动作失败: {key} - {e}"),
                Err(e) => error!("执行目录监控恢复动作失败: {key} - {e}"),
            }
            let _ = tx.send(true);
        });
        Some(running)
    }

    /// 并发执行一批恢复动作，整批最多等待 `timeout`。
    pub async fn run(
        &self,
        actions: IndexMap<String, RecoveryAction>,
        timeout: Duration,
    ) -> IndexMap<String, RecoveryState> {
        let mut results = IndexMap::new();
        let mut started = Vec::new();
        for (key, action) in actions {
            match self.start(&key, action) {
                None => {
                    warn!("上一次恢复动作仍未返回，本轮跳过以避免线程泄漏: {key}");
                    results.insert(key, RecoveryState::Busy);
                }
                Some(running) => started.push((key, running)),
            }
        }
        let deadline = tokio::time::Instant::now() + timeout;
        for (key, mut running) in started {
            let finished = tokio::time::timeout_at(deadline, running.done.wait_for(|d| *d))
                .await
                .is_ok();
            if finished {
                results.insert(key, RecoveryState::Completed);
            } else {
                error!(
                    "恢复动作超过 {} 秒未返回，判定挂载无响应，本轮不再等待: {key}",
                    timeout.as_secs_f64()
                );
                results.insert(key, RecoveryState::Timeout);
            }
        }
        results
    }

    /// 清理已结束的记录，仍存活的任务继续持有。
    pub fn clear(&self) {
        self.lock().running.retain(|_, r| r.is_alive());
    }

    /// 封住新动作提交。
    pub fn request_stop(&self) {
        self.lock().closed = true;
    }

    /// 在截止时间前等待全部任务结束；超时返回假并继续持有存活任务。
    pub async fn close(&self, deadline: tokio::time::Instant) -> bool {
        self.request_stop();
        let running: Vec<Running> = self.lock().running.values().cloned().collect();
        for mut task in running {
            let _ = tokio::time::timeout_at(deadline, task.done.wait_for(|d| *d)).await;
        }
        self.clear();
        self.lock().running.is_empty()
    }

    /// 旧任务全部结束后为新的生命周期恢复提交。
    pub fn reopen(&self) -> bool {
        self.clear();
        let mut state = self.lock();
        if !state.running.is_empty() {
            return false;
        }
        state.closed = false;
        true
    }

    /// 仍存活的任务数。
    #[must_use]
    pub fn running(&self) -> usize {
        self.lock()
            .running
            .values()
            .filter(|r| r.is_alive())
            .count()
    }
}

/// 挂载探测（Python `probe_path`；测试替身用于契约回放）。
pub trait PathProber: Send + Sync {
    /// 路径是否仍能在 `timeout` 内被访问。
    fn probe<'a>(
        &'a self,
        path: &'a Path,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;
}

/// 用可放弃的子进程探测路径（`stat` 一次）。
///
/// 每次探测新起一个文件系统代理子进程（`moviepilot fsworker`，Python 用 `sys.executable -c os.stat(...)`），
/// 强制走代理、超时为探测超时；超时后代理杀掉子进程，探测结果为失败，不会把调用方挂住。
#[derive(Debug, Clone)]
pub struct FsProxyProber {
    program: std::path::PathBuf,
    args: Vec<std::ffi::OsString>,
}

impl FsProxyProber {
    /// 用代理子进程的程序与参数构造。
    #[must_use]
    pub fn new(program: std::path::PathBuf, args: Vec<std::ffi::OsString>) -> Self {
        Self { program, args }
    }

    /// 当前可执行文件的 `fsworker` 子命令。
    pub fn current_exe() -> std::io::Result<Self> {
        Ok(Self::new(std::env::current_exe()?, vec!["fsworker".into()]))
    }
}

impl PathProber for FsProxyProber {
    fn probe<'a>(
        &'a self,
        path: &'a Path,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            let seconds = timeout.as_secs_f64();
            let proxy = mp_fsworker::FsProxy::new(
                self.program.clone(),
                self.args.clone(),
                Arc::new(move || mp_fsworker::FsProxySettings {
                    enabled: true,
                    timeout: seconds,
                    ..mp_fsworker::FsProxySettings::default()
                }),
            );
            let guard = timeout + Duration::from_secs(PROBE_KILL_GRACE);
            let result = tokio::time::timeout(guard, proxy.stat(path)).await;
            let ok = match result {
                Ok(Ok(_)) => true,
                Ok(Err(e)) => {
                    if e.errno() == 110 {
                        warn!(
                            "挂载探测 {seconds} 秒无响应，判定挂载仍未恢复: {}",
                            path.display()
                        );
                    }
                    false
                }
                Err(_) => {
                    warn!(
                        "挂载探测子进程未能及时退出，交由系统回收: {}",
                        path.display()
                    );
                    false
                }
            };
            proxy.close().await;
            ok
        })
    }
}

/// 共享的恢复执行器。
pub type SharedRecovery = Arc<RecoveryExecutor>;
