//! 资源包请求的传输端口：生产用 [`MpHttpTransport`]（`mp-http`），契约与单元测试用替身。
//!
//! 失败带上 Python `requests` 的异常类名（`ConnectionError`、`ReadTimeout`、`ChunkedEncodingError`……），
//! 重试判定与错误文案与 Python `ResourceHelper._request_with_retry` 一致。

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use mp_http::{ClientOptions, ErrorKind, HttpClient, HttpError, Method, RequestOptions, Verify};

/// 装箱的 `Send` future。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 一次资源请求（GitHub 原始文件或目录 API）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceRequest {
    /// 最终地址（已按 `GITHUB_PROXY` 加前缀）
    pub url: String,
    /// 代理地址；`None` 时直连
    pub proxy: Option<String>,
    /// 请求头（`GITHUB_HEADERS`）
    pub headers: Vec<(String, String)>,
    /// 超时
    pub timeout: Duration,
}

/// 传输失败的类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// 连接失败（`requests.ConnectionError`）：可重试
    Connection,
    /// 超时（`requests.Timeout`）：可重试
    Timeout,
    /// 流中断（`requests.ChunkedEncodingError`）：可重试
    Stream,
    /// 其他请求错误（地址无效等）：不重试
    Other,
}

/// 传输失败：Python 异常类名与文案。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportFailure {
    /// 类别（决定是否重试）
    pub kind: FailureKind,
    /// Python 异常类名（写进错误文案）
    pub name: String,
    /// 异常文案
    pub message: String,
}

impl TransportFailure {
    /// 构造。
    #[must_use]
    pub fn new(kind: FailureKind, name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind,
            name: name.into(),
            message: message.into(),
        }
    }

    /// 读流中断（`ChunkedEncodingError`）。
    #[must_use]
    pub fn stream(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Stream, "ChunkedEncodingError", message)
    }
}

/// 完整读完的响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedResponse {
    /// 状态码
    pub status: u16,
    /// 正文
    pub body: Vec<u8>,
}

/// 流式下载的响应体。
pub trait ByteStream: Send {
    /// 状态码。
    fn status(&self) -> u16;
    /// 下一块数据；结束时为 `None`。
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportFailure>>;
}

/// 资源请求的传输。
pub trait ResourceTransport: Send + Sync {
    /// 读取完整响应（`RequestUtils(...).get_res(url, raise_exception=True)`）。
    fn get(
        &self,
        request: ResourceRequest,
    ) -> BoxFuture<'_, Result<FetchedResponse, TransportFailure>>;
    /// 打开流式下载（`get_stream(url, raise_exception=True)`）。
    fn stream(
        &self,
        request: ResourceRequest,
    ) -> BoxFuture<'_, Result<Box<dyn ByteStream>, TransportFailure>>;
}

/// `mp-http` 错误换成 Python `requests` 的异常类。
fn failure(error: &HttpError, reading: bool) -> TransportFailure {
    let message = error.to_string();
    match error.kind() {
        ErrorKind::Timeout => TransportFailure::new(FailureKind::Timeout, "ReadTimeout", message),
        ErrorKind::Protocol if reading => TransportFailure::stream(message),
        ErrorKind::Connect | ErrorKind::Protocol => {
            TransportFailure::new(FailureKind::Connection, "ConnectionError", message)
        }
        ErrorKind::Other => TransportFailure::new(FailureKind::Other, "RequestException", message),
    }
}

fn client(request: &ResourceRequest) -> HttpClient {
    HttpClient::new(ClientOptions {
        headers: Some(
            request
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), Some(v.clone())))
                .collect(),
        ),
        proxy: request.proxy.clone(),
        timeout: Some(request.timeout),
        // 资源包是会被执行的程序文件，必须核对对方的证书。
        verify: Verify::System,
        ..ClientOptions::default()
    })
}

/// 用 `mp-http` 发送资源请求。
#[derive(Debug, Default, Clone, Copy)]
pub struct MpHttpTransport;

struct ReqwestStream(reqwest::Response);

impl ByteStream for ReqwestStream {
    fn status(&self) -> u16 {
        self.0.status().as_u16()
    }

    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportFailure>> {
        Box::pin(async move {
            match self.0.chunk().await {
                Ok(chunk) => Ok(chunk.map(|bytes| bytes.to_vec())),
                Err(error) if error.is_timeout() => Err(TransportFailure::new(
                    FailureKind::Timeout,
                    "ReadTimeout",
                    error.to_string(),
                )),
                Err(error) => Err(TransportFailure::stream(error.to_string())),
            }
        })
    }
}

impl ResourceTransport for MpHttpTransport {
    fn get(
        &self,
        request: ResourceRequest,
    ) -> BoxFuture<'_, Result<FetchedResponse, TransportFailure>> {
        Box::pin(async move {
            let response = client(&request)
                .request(Method::GET, &request.url, RequestOptions::default())
                .await
                .map_err(|e| failure(&e, false))?;
            Ok(FetchedResponse {
                status: response.status().as_u16(),
                body: response.into_bytes(),
            })
        })
    }

    fn stream(
        &self,
        request: ResourceRequest,
    ) -> BoxFuture<'_, Result<Box<dyn ByteStream>, TransportFailure>> {
        Box::pin(async move {
            let response = client(&request)
                .request_stream(Method::GET, &request.url, RequestOptions::default())
                .await
                .map_err(|e| failure(&e, false))?;
            Ok(Box::new(ReqwestStream(response)) as Box<dyn ByteStream>)
        })
    }
}
