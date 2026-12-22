//! 单次图片请求的网络端口。

use std::net::IpAddr;
use std::time::Duration;

use mp_http::{ClientOptions, ErrorKind, HttpClient, Method, RequestOptions, Url};

use crate::dns::BoxFuture;

/// 图片正文上限（解压后），超出即停止读取。
pub const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// 一次请求，不跟随重定向。
#[derive(Debug, Clone)]
pub struct TransportRequest {
    /// 地址
    pub url: Url,
    /// 检查过的地址；直连时只能连接其中之一，经代理时由代理自行解析
    pub addresses: Vec<IpAddr>,
    /// 代理，`None` 为直连
    pub proxy: Option<String>,
    /// 浏览器标识
    pub user_agent: String,
    /// `Referer`
    pub referer: Option<String>,
    /// `Cookie`
    pub cookie: Option<String>,
    /// 连接与单次读取的超时
    pub timeout: Duration,
}

/// 响应；正文只在状态码为 200 时读取。
#[derive(Debug, Clone, Default)]
pub struct TransportResponse {
    /// 状态码
    pub status: u16,
    /// `Location`
    pub location: Option<String>,
    /// 各条 `Set-Cookie`
    pub set_cookie: Vec<String>,
    /// 正文
    pub body: Vec<u8>,
}

/// 请求失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportError {
    /// 网络错误，可重试
    Network(ErrorKind),
    /// 直连但没有可用的地址
    Unresolved,
    /// 正文超过 [`MAX_IMAGE_BYTES`]
    TooLarge,
}

/// 发送图片请求。
pub trait Transport: Send + Sync {
    /// 请求一次。
    fn get(
        &self,
        request: TransportRequest,
    ) -> BoxFuture<'_, Result<TransportResponse, TransportError>>;
}

/// 用 [`HttpClient`] 发送：直连时固定到检查过的地址，不读环境代理。
#[derive(Debug, Clone, Copy, Default)]
pub struct HttpTransport;

impl Transport for HttpTransport {
    fn get(
        &self,
        request: TransportRequest,
    ) -> BoxFuture<'_, Result<TransportResponse, TransportError>> {
        Box::pin(send(request))
    }
}

async fn send(request: TransportRequest) -> Result<TransportResponse, TransportError> {
    let network = |error: mp_http::HttpError| TransportError::Network(error.kind());
    let pin = if request.proxy.is_some() {
        None
    } else {
        if request.addresses.is_empty() {
            return Err(TransportError::Unresolved);
        }
        Some(mp_http::Pin {
            host: request.url.host_str().unwrap_or_default().to_owned(),
            addresses: request.addresses,
        })
    };
    let client = HttpClient::new(ClientOptions {
        ua: Some(request.user_agent),
        accept_type: Some("image/avif,image/webp,image/apng,*/*".to_owned()),
        referer: request.referer,
        proxy: request.proxy,
        timeout: Some(request.timeout),
        follow_redirects: false,
        trust_env: false,
        pin,
        ..ClientOptions::default()
    });
    if let Some(cookie) = request.cookie {
        client.update_headers([("Cookie".to_owned(), cookie)]);
    }
    let mut response = client
        .request_stream(Method::GET, request.url.as_str(), RequestOptions::default())
        .await
        .map_err(network)?;
    let text = |value: &[u8]| {
        String::from_utf8(value.to_vec())
            .unwrap_or_else(|_| value.iter().copied().map(char::from).collect())
    };
    let headers = response.headers();
    let mut out = TransportResponse {
        status: response.status().as_u16(),
        location: headers.get("location").map(|v| text(v.as_bytes())),
        set_cookie: headers
            .get_all("set-cookie")
            .iter()
            .map(|v| text(v.as_bytes()))
            .collect(),
        body: Vec::new(),
    };
    if out.status != 200 {
        return Ok(out);
    }
    if response
        .content_length()
        .is_some_and(|n| n > MAX_IMAGE_BYTES as u64)
    {
        return Err(TransportError::TooLarge);
    }
    // 读到的是解压后的数据，按它计数才能挡住解压炸弹。
    while let Some(chunk) = response.chunk().await.map_err(|e| network(e.into()))? {
        if out.body.len() + chunk.len() > MAX_IMAGE_BYTES {
            return Err(TransportError::TooLarge);
        }
        out.body.extend_from_slice(&chunk);
    }
    Ok(out)
}
