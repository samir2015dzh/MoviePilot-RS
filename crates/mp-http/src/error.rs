//! HTTP 客户端错误与重试分类。

/// 错误类别，决定是否重试（对应 Python 侧捕获的 httpx 异常族）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// 连接、读取超时：不重试（`httpx.TimeoutException`）
    Timeout,
    /// 建立连接失败，含 TLS 握手与代理握手（`ConnectError`）
    Connect,
    /// 已建连后的协议或读写错误，如复用了对端刚关闭的长连接（`RemoteProtocolError`、
    /// `ReadError`、`WriteError`）
    Protocol,
    /// 其他（URL、请求头、重定向、解码等）
    Other,
}

/// HTTP 请求失败。
#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    /// URL 无法解析或协议不受支持
    #[error("URL 无效：{0}")]
    InvalidUrl(String),
    /// 请求头名或值不合法（只列字段名，不含可能带凭据的值）
    #[error("HTTP 请求头无效，异常字段：{}", names.join(", "))]
    InvalidHeader {
        /// 不合法的字段名
        names: Vec<String>,
    },
    /// 代理地址无效
    #[error("代理地址无效：{0}")]
    InvalidProxy(String),
    /// 证书文件无法读取或解析
    #[error("证书文件无效：{0}")]
    InvalidCertificate(String),
    /// 重定向超过上限
    #[error("重定向次数超过 {0} 次")]
    TooManyRedirects(usize),
    /// 响应正文超过上限
    #[error("响应超过 {} MB，已停止接收", .0 / 1024 / 1024)]
    TooLarge(usize),
    /// 底层传输错误
    #[error("{0}")]
    Transport(#[source] reqwest::Error),
    /// 响应正文不是期望的 JSON
    #[error("响应不是有效的 JSON：{0}")]
    Json(#[from] serde_json::Error),
}

impl From<reqwest::Error> for HttpError {
    /// 去掉地址里的查询参数、账号与口令：API key 与 passkey 在那里，错误文本会写进日志。
    fn from(mut error: reqwest::Error) -> Self {
        if let Some(url) = error.url_mut() {
            url.set_query(None);
            let _ = url.set_username("");
            let _ = url.set_password(None);
        }
        Self::Transport(error)
    }
}

impl HttpError {
    /// 错误类别。
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Transport(e) if e.is_timeout() => ErrorKind::Timeout,
            Self::Transport(e) if e.is_connect() => ErrorKind::Connect,
            Self::Transport(e) if e.is_request() || e.is_body() || e.is_decode() => {
                ErrorKind::Protocol
            }
            _ => ErrorKind::Other,
        }
    }

    /// 复用长连接失败等可对幂等方法重放一次的错误（Python `_ASYNC_STALE_CONNECTION_ERRORS`）。
    #[must_use]
    pub fn is_stale_connection(&self) -> bool {
        self.kind() == ErrorKind::Protocol
    }

    /// 代理下可以改用 TLS 1.2 重试的错误（`_ASYNC_PROXY_TLS_FALLBACK_ERRORS`）。
    #[must_use]
    pub fn is_tls_fallback(&self) -> bool {
        matches!(self.kind(), ErrorKind::Connect | ErrorKind::Protocol)
    }

    /// 代理 HTTP/2 隧道被打断的特征错误（`_H2_TUNNEL_BREAK_ERRORS`），触发熔断并回落 HTTP/1.1。
    #[must_use]
    pub fn is_h2_tunnel_break(&self) -> bool {
        self.kind() == ErrorKind::Protocol
    }
}
