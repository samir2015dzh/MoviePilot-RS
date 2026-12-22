//! 主进程为替身模块提供的宿主能力：读配置、站点表操作、发 HTTP、收日志。
//!
//! 辅助进程里的替身模块（`helper/app/...`）把这些调用经 socket 交给主进程，由 [`HostServices`]
//! 实现执行。组装时由调用方把配置、站点仓储与 HTTP 客户端接进来（站点仓储在 #60 合并后接入）。

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde_json::{Map, Value};

/// 装箱的 `Send` future（与 `mp-torrent` 的端口写法相同）。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 宿主能力失败的类别；HTTP 类会被替身映射成 `requests` 的同类异常。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostErrorKind {
    /// 主进程不支持该操作（替身抛 `NotImplementedError`）
    Unsupported,
    /// 超时（`requests.exceptions.ReadTimeout`）
    Timeout,
    /// 建连失败（`requests.exceptions.ConnectionError`）
    Connect,
    /// 请求头不合法（`requests.exceptions.InvalidHeader`）
    InvalidHeader,
    /// 地址不合法（`requests.exceptions.InvalidURL`）
    InvalidUrl,
    /// 其他失败（`requests.exceptions.RequestException` 或一般异常）
    Other,
}

impl HostErrorKind {
    /// 协议里的类别名（替身据此选择异常类型）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::Timeout => "timeout",
            Self::Connect => "connect",
            Self::InvalidHeader => "invalid_header",
            Self::InvalidUrl => "invalid_url",
            Self::Other => "other",
        }
    }
}

/// 宿主能力失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct HostError {
    /// 类别
    pub kind: HostErrorKind,
    /// 说明（会出现在辅助进程的异常文本里，不要放凭据）
    pub message: String,
}

impl HostError {
    /// 构造错误。
    pub fn new(kind: HostErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// 主进程不支持的 `SiteOper` 方法。
    #[must_use]
    pub fn unsupported(what: &str) -> Self {
        Self::new(HostErrorKind::Unsupported, format!("主进程不支持 {what}"))
    }
}

/// 替身 `RequestUtils` 准备好的请求（方法、最终地址、请求头与请求体都已与 Python 版一致）。
#[derive(Debug, Clone, PartialEq)]
pub struct HttpRequest {
    /// 大写方法名
    pub method: String,
    /// 含查询串的最终地址
    pub url: String,
    /// 请求头（已合并 Cookie；不含 `Accept-Encoding`/`Connection`/`Content-Length`/`Host`）
    pub headers: Vec<(String, String)>,
    /// 请求体
    pub body: Option<Vec<u8>>,
    /// 整次请求的超时；`None` 用客户端默认值
    pub timeout: Option<Duration>,
    /// `requests` 形态的代理：`null`、字符串或 `{"http": ..., "https": ...}`
    pub proxies: Value,
    /// 证书校验：`false`、`true` 或 CA 文件路径
    pub verify: Value,
    /// 是否跟随重定向
    pub allow_redirects: bool,
}

/// 发给替身的响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// 状态码
    pub status: u16,
    /// 状态短语
    pub reason: String,
    /// 跟随重定向后的最终地址
    pub url: String,
    /// 响应头（重复的头逐项保留）
    pub headers: Vec<(String, String)>,
    /// 已解压的正文
    pub body: Vec<u8>,
    /// 耗时
    pub elapsed: Duration,
}

/// `SiteOper` 方法的返回值形态（替身据此还原 Python 对象）。
#[derive(Debug, Clone, PartialEq)]
pub enum SiteOperReply {
    /// `list[Site]`：每项是站点表一行（列名同 Python `Site`）
    Sites(Vec<Map<String, Value>>),
    /// `Optional[Site]`
    Site(Option<Map<String, Value>>),
    /// 普通值
    Value(Value),
    /// 元组（如 `(bool, str)`）
    Tuple(Vec<Value>),
}

impl SiteOperReply {
    /// 协议里的 JSON 形态。
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        match self {
            Self::Sites(rows) => {
                object.insert(
                    "sites".into(),
                    Value::Array(rows.iter().cloned().map(Value::Object).collect()),
                );
            }
            Self::Site(row) => {
                object.insert(
                    "site".into(),
                    row.clone().map_or(Value::Null, Value::Object),
                );
            }
            Self::Value(value) => {
                object.insert("value".into(), value.clone());
            }
            Self::Tuple(items) => {
                object.insert("value".into(), Value::Array(items.clone()));
                object.insert("tuple".into(), Value::Bool(true));
            }
        }
        Value::Object(object)
    }
}

/// 辅助进程日志等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperLogLevel {
    /// debug
    Debug,
    /// info
    Info,
    /// warning
    Warning,
    /// error / critical
    Error,
}

impl HelperLogLevel {
    /// 由替身传来的等级名解析；未知按 info。
    #[must_use]
    pub fn parse(name: &str) -> Self {
        match name {
            "debug" => Self::Debug,
            "warning" | "warn" => Self::Warning,
            "error" | "critical" => Self::Error,
            _ => Self::Info,
        }
    }
}

/// 主进程提供给替身模块的能力。
pub trait HostServices: Send + Sync {
    /// 按 Python `settings` 属性名读配置；没有该名称时返回 `None`（替身抛 `AttributeError`）。
    fn config(&self, name: &str) -> Option<Value>;

    /// 执行 `SiteOper` 方法；不支持的方法返回 [`HostErrorKind::Unsupported`]。
    fn site_oper<'a>(
        &'a self,
        method: &'a str,
        args: &'a [Value],
        kwargs: &'a Map<String, Value>,
    ) -> BoxFuture<'a, Result<SiteOperReply, HostError>>;

    /// 发送替身准备好的 HTTP 请求（见 [`crate::send_with_mp_http`]）。
    fn http(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, HostError>>;

    /// 其他回调（浏览器工作进程的验证码识别）；默认不支持。
    fn callback<'a>(
        &'a self,
        method: &'a str,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<Value, HostError>> {
        let _ = params;
        Box::pin(async move { Err(HostError::unsupported(&format!("回调 {method}"))) })
    }

    /// 其他通知（浏览器工作进程的阶段与结果）；默认忽略。按收到的先后顺序在读任务里调用，不能阻塞。
    fn notification(&self, method: &str, params: &Value) {
        let _ = params;
        tracing::debug!(target: "sitebridge", "忽略辅助进程通知 {method}");
    }

    /// 扩展与替身的日志；默认写进 `tracing`。
    fn log(&self, level: HelperLogLevel, message: &str) {
        match level {
            HelperLogLevel::Debug => tracing::debug!(target: "sitebridge", "{message}"),
            HelperLogLevel::Info => tracing::info!(target: "sitebridge", "{message}"),
            HelperLogLevel::Warning => tracing::warn!(target: "sitebridge", "{message}"),
            HelperLogLevel::Error => tracing::error!(target: "sitebridge", "{message}"),
        }
    }
}
