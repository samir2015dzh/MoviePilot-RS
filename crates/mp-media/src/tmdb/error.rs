//! TMDB 客户端错误，对应 Python `tmdbv3api.exceptions` 与少数由 Python 内建异常体现的失败。

/// TMDB 请求或解析失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TmdbError {
    /// 请求与重试均未取得响应（`TMDbConnectionError`）。
    #[error("{0}")]
    Connection(String),
    /// 密钥缺失、限流、响应结构无效或服务端报告业务错误（`TMDbException`）。
    #[error("{0}")]
    Api(String),
    /// Python 侧以内建异常体现的失败（如年份不是整数时的 `ValueError`、业务失败响应缺少
    /// `status_message` 时的 `KeyError`），保留异常类名与消息。
    #[error("{message}")]
    Python {
        /// Python 异常类名
        class: &'static str,
        /// `str(exception)`
        message: String,
    },
}

impl TmdbError {
    /// 对应的 Python 异常类名。
    #[must_use]
    pub fn python_class(&self) -> &'static str {
        match self {
            Self::Connection(_) => "TMDbConnectionError",
            Self::Api(_) => "TMDbException",
            Self::Python { class, .. } => class,
        }
    }

    /// 是否为连接失败（`TMDbConnectionError`）。
    #[must_use]
    pub fn is_connection(&self) -> bool {
        matches!(self, Self::Connection(_))
    }

    pub(crate) fn value_error(message: String) -> Self {
        Self::Python {
            class: "ValueError",
            message,
        }
    }
}

/// 连接失败的固定消息。
pub(crate) const CONNECTION_FAILED: &str = "无法连接TheMovieDb，请检查网络连接！";
/// 限流的固定消息。
pub(crate) const RATE_LIMITED: &str = "达到请求频率限制，请稍后再试！";
/// 缺少 API Key 的固定消息。
pub(crate) const API_KEY_MISSING: &str = "TheMovieDb API Key 未设置！";
