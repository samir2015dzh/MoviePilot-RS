//! 豆瓣客户端与模块的错误，对应 Python 会向调用方抛出的几类异常。
//!
//! Python 的 `AsyncRequestUtils` 把连接失败吞成 `None`，因此这里没有“连接错误”：网络失败、非 200
//! 状态与业务错误码都表现为 `Ok(None)`。真正会抛出的只有响应正文解码失败与限流两类。

/// 豆瓣请求或匹配失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DoubanError {
    /// 响应正文不是合法 JSON（`json.JSONDecodeError`），消息与 Python 相同。
    #[error("{0}")]
    InvalidJson(String),
    /// 响应正文不是合法 UTF-8（`UnicodeDecodeError`），消息与 Python 相同。
    #[error("{0}")]
    InvalidEncoding(String),
    /// 豆瓣返回速率限制响应（`APIRateLimitException`）。
    #[error("{0}")]
    RateLimited(String),
    /// 限流器冷却期间被跳过的调用（`RateLimitExceededException`）。
    #[error("{0}")]
    RateLimitExceeded(String),
}

impl DoubanError {
    /// 对应的 Python 异常类名。
    #[must_use]
    pub fn python_class(&self) -> &'static str {
        match self {
            Self::InvalidJson(_) => "JSONDecodeError",
            Self::InvalidEncoding(_) => "UnicodeDecodeError",
            Self::RateLimited(_) => "APIRateLimitException",
            Self::RateLimitExceeded(_) => "RateLimitExceededException",
        }
    }

    /// 是否为限流类异常（Python `LimitException` 子类，同时是 `ImmediateException`：
    /// `@retry` 不重试，直接抛给调用方）。
    #[must_use]
    pub fn is_limit(&self) -> bool {
        matches!(self, Self::RateLimited(_) | Self::RateLimitExceeded(_))
    }
}
