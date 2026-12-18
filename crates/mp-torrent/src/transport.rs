//! 种子下载的 HTTP 窄端口（Python `TorrentHttpPort`/`TorrentResponsePort`/`TorrentRequestError`）
//! 与基于 `mp-http` 的实现（Python `_TorrentHttpAdapter`）。

use std::future::Future;
use std::pin::Pin;

use mp_http::{
    Body, ClientOptions, ErrorKind, HttpClient, HttpError, Method, RequestOptions, cookie_parse,
};

/// 装箱的 `Send` future。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 种子下载用例实际读取的响应字段。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TorrentResponse {
    /// HTTP 状态码
    pub status: u16,
    /// 响应头（原样顺序）
    pub headers: Vec<(String, String)>,
    /// 原始字节
    pub content: Vec<u8>,
    /// 解码后的正文（requests `Response.text` 语义）
    pub text: String,
    /// 状态原因短语
    pub reason: String,
}

impl TorrentResponse {
    /// 按名称（大小写不敏感）取第一个响应头。
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// 请求方法（种子下载只用 GET 与确认 POST）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TorrentMethod {
    /// GET
    Get,
    /// POST（首次下载确认表单）
    Post,
}

/// 一次种子请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentRequest {
    /// 方法
    pub method: TorrentMethod,
    /// 地址
    pub url: String,
    /// 站点 Cookie；`None` 不附加
    pub cookie: Option<String>,
    /// User-Agent；`None` 使用传输端默认值
    pub ua: Option<String>,
    /// Referer；`None` 不附加
    pub referer: Option<String>,
    /// 代理地址；`None` 不显式配置代理
    pub proxy: Option<String>,
    /// 是否跟随重定向
    pub follow_redirects: bool,
    /// POST 表单字段
    pub data: Option<Vec<(String, String)>>,
}

/// 传输失败的安全诊断，不含下载地址、Cookie 或代理凭据。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TorrentRequestError(pub String);

/// 种子下载 HTTP 端口。
pub trait TorrentTransport: Send + Sync {
    /// 发送请求；没有响应时为 `Ok(None)`。
    fn request(
        &self,
        request: TorrentRequest,
    ) -> BoxFuture<'_, Result<Option<TorrentResponse>, TorrentRequestError>>;
}

/// 用 `mp-http` 实现的种子传输（Python `_TorrentHttpAdapter`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct HttpTorrentTransport;

/// 传输错误映射为面向用户的故障类别。
///
/// `mp-http` 只区分超时、建连、协议与其他四类：代理握手与 TLS 握手失败都归入建连失败，
/// 只有代理地址本身无效时报告代理故障。
#[must_use]
pub fn request_error_reason(err: &HttpError) -> &'static str {
    if matches!(err, HttpError::InvalidProxy(_)) {
        return "代理连接失败，请检查站点代理配置";
    }
    match err.kind() {
        ErrorKind::Timeout => "请求超时",
        ErrorKind::Connect => "网络连接失败",
        _ => "网络请求失败",
    }
}

impl TorrentTransport for HttpTorrentTransport {
    fn request(
        &self,
        request: TorrentRequest,
    ) -> BoxFuture<'_, Result<Option<TorrentResponse>, TorrentRequestError>> {
        Box::pin(async move {
            let client = HttpClient::new(ClientOptions {
                ua: request.ua.clone(),
                cookies: request
                    .cookie
                    .as_deref()
                    .filter(|c| !c.is_empty())
                    .map(cookie_parse),
                referer: request.referer.clone(),
                proxy: request.proxy.clone(),
                follow_redirects: request.follow_redirects,
                ..ClientOptions::default()
            });
            let (method, body) = match request.method {
                TorrentMethod::Post => (
                    Method::POST,
                    request.data.clone().map_or(Body::Empty, Body::Form),
                ),
                TorrentMethod::Get => (Method::GET, Body::Empty),
            };
            let response = client
                .request(
                    method,
                    &request.url,
                    RequestOptions {
                        body,
                        follow_redirects: Some(request.follow_redirects),
                        ..RequestOptions::default()
                    },
                )
                .await
                .map_err(|err| {
                    TorrentRequestError(format!("无法打开链接：{}", request_error_reason(&err)))
                })?;
            let status = response.status();
            let headers = response
                .headers()
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_owned(),
                        String::from_utf8_lossy(v.as_bytes()).into_owned(),
                    )
                })
                .collect();
            let text = response.text();
            Ok(Some(TorrentResponse {
                status: status.as_u16(),
                headers,
                content: response.bytes().to_vec(),
                text,
                reason: status.canonical_reason().unwrap_or("").to_owned(),
            }))
        })
    }
}
