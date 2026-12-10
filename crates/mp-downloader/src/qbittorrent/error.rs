//! qBittorrent Web API 错误（`qbittorrentapi.exceptions` 的对应）。

use super::version::InvalidVersion;

/// API 调用失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApiError {
    /// 登录失败（`LoginFailed`，属于 `APIConnectionError`）
    #[error("登录失败")]
    LoginFailed,
    /// 服务端返回 4xx/5xx（按状态码对应 `Forbidden403Error` 等）
    #[error("HTTP {status}：{text}")]
    Http {
        /// 状态码
        status: u16,
        /// 响应文本
        text: String,
    },
    /// 两次尝试后仍无法连接（`APIConnectionError`）
    #[error("Failed to connect to qBittorrent. {0}")]
    Connection(String),
    /// 响应无法按接口约定解析（`APIError`）
    #[error("{0}")]
    Parse(String),
    /// Web API 版本号无法解析（`packaging.version.InvalidVersion`）
    #[error("{0}")]
    InvalidVersion(String),
}

impl From<InvalidVersion> for ApiError {
    fn from(err: InvalidVersion) -> Self {
        Self::InvalidVersion(err.to_string())
    }
}

impl ApiError {
    /// 对应的 Python 异常类名。
    #[must_use]
    pub fn class_name(&self) -> &'static str {
        match self {
            Self::LoginFailed => "LoginFailed",
            Self::Http { status, text } => match status {
                400 if text.is_empty()
                    || text == "Bad Request"
                    || text.starts_with("Missing required parameters") =>
                {
                    "MissingRequiredParameters400Error"
                }
                400 => "InvalidRequest400Error",
                401 => "Unauthorized401Error",
                403 => "Forbidden403Error",
                404 => "NotFound404Error",
                405 => "MethodNotAllowed405Error",
                409 => "Conflict409Error",
                415 => "UnsupportedMediaType415Error",
                500.. => "InternalServerError500Error",
                _ => "HTTPError",
            },
            Self::Connection(_) => "APIConnectionError",
            Self::Parse(_) => "APIError",
            Self::InvalidVersion(_) => "InvalidVersion",
        }
    }

    /// 5xx（`HTTP5XXError`），请求管理器会重试一次。
    #[must_use]
    pub fn is_server_error(&self) -> bool {
        matches!(self, Self::Http { status, .. } if *status >= 500)
    }

    /// 认证失败（`LoginFailed`、401、403），登录时按凭据错误提示。
    #[must_use]
    pub fn is_auth_failure(&self) -> bool {
        matches!(
            self,
            Self::LoginFailed
                | Self::Http {
                    status: 401 | 403,
                    ..
                }
        )
    }
}
