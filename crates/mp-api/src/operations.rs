//! 仪表盘、日志与运行控制接口（#92）的可替换依赖。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mp_diagnosis::nettest::NetworkTest;
use mp_http::{ClientOptions, HttpClient};
use mp_runtime::event::BoxFuture;

pub use crate::live::StreamSlots;
use crate::subscriptions::LogStreamTiming;

/// 日志类连接（实时流、全文与下载）的默认名额。
const LOG_STREAMS: usize = 32;
/// 进度流的默认名额；登录用户都能打开，与日志分开计算。
const PROGRESS_STREAMS: usize = 128;

/// 部署不支持重启时的说明，接口与聊天命令共用。
pub(crate) const RESTART_UNSUPPORTED: &str = "当前运行环境不支持重启操作！";

/// 重启控制（Python `SystemControlPort`）。
pub trait RestartControl: Send + Sync {
    /// 当前进程退出后是否会被重新拉起。
    fn can_restart(&self) -> bool;
    /// 请求重启，立即返回是否受理及说明；受理后由进程自己走停机流程。
    fn restart(&self) -> (bool, String);
}

/// 不支持重启；未注入正式实现时使用。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoRestart;

impl RestartControl for NoRestart {
    fn can_restart(&self) -> bool {
        false
    }

    fn restart(&self) -> (bool, String) {
        (false, String::new())
    }
}

/// 一次连通性探测。地址可能带密钥，因此不实现 `Debug`。
#[derive(Clone, PartialEq, Eq)]
pub struct ProbeRequest {
    /// 请求地址
    pub url: String,
    /// User-Agent
    pub user_agent: Option<String>,
    /// 代理地址
    pub proxy: Option<String>,
}

/// 模块连接测试对外部站点的 GET 请求。
pub trait ConnectivityProbe: Send + Sync {
    /// 响应状态码；没有取得响应时为 `None`。
    fn status(&self, request: ProbeRequest) -> BoxFuture<'_, Option<u16>>;
}

/// 真实的 HTTP 探测。失败原因可能带请求地址，不记录也不返回。
#[derive(Debug, Clone, Copy, Default)]
pub struct HttpProbe;

impl ConnectivityProbe for HttpProbe {
    fn status(&self, request: ProbeRequest) -> BoxFuture<'_, Option<u16>> {
        Box::pin(async move {
            let client = HttpClient::new(ClientOptions {
                ua: request.user_agent,
                proxy: request.proxy,
                ..ClientOptions::default()
            });
            let response = client.get(&request.url).await.ok()?;
            Some(response.status().as_u16())
        })
    }
}

/// 仪表盘、日志与运行控制接口的可替换依赖；时钟与停止标志取自 [`crate::subscriptions::SubscriptionRuntime`]。
#[derive(Clone)]
pub struct OperationsRuntime {
    /// 日志与进度流的时间参数。
    pub timing: LogStreamTiming,
    /// 日志类连接的名额。
    pub log_streams: StreamSlots,
    /// 进度流的名额。
    pub progress_streams: StreamSlots,
    /// 重启控制。
    pub restart: Arc<dyn RestartControl>,
    /// 模块连接测试的外部请求。
    pub probe: Arc<dyn ConnectivityProbe>,
    /// 网络连通性测试（#93）。
    pub network_test: NetworkTest,
    /// `procfs` 挂载点。
    pub procfs: PathBuf,
    /// 两次网络流量采样的间隔。
    pub network_interval: Duration,
}

impl std::fmt::Debug for OperationsRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OperationsRuntime").finish_non_exhaustive()
    }
}

impl Default for OperationsRuntime {
    fn default() -> Self {
        Self {
            timing: LogStreamTiming::default(),
            log_streams: StreamSlots::new(LOG_STREAMS),
            progress_streams: StreamSlots::new(PROGRESS_STREAMS),
            restart: Arc::new(NoRestart),
            probe: Arc::new(HttpProbe),
            network_test: NetworkTest::default(),
            procfs: PathBuf::from("/proc"),
            network_interval: Duration::from_secs(1),
        }
    }
}
