//! 网络测试的传输端口。

use std::net::IpAddr;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mp_http::{Body, ClientOptions, HttpClient, HttpError, Method, RequestOptions, Url, Verify};
use mp_image::dns::BoxFuture;
use sha1::{Digest as _, Sha1};

/// 核对文本时最多读取的正文（解压后）。
pub const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// 请求走哪条线路。
#[derive(Clone, PartialEq, Eq)]
pub enum Route {
    /// 直连，只连接这些已核对的地址
    Direct(Vec<IpAddr>),
    /// 经系统代理，域名由代理解析
    Proxy(String),
    /// 按进程环境里的代理设置，与其他直连业务相同
    Environment,
}

/// 单次 HTTP 请求。地址、代理与请求头可能带密钥，因此不实现 `Debug`。
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// 是否为 POST（正文为空的 JSON 对象），否则为 GET
    pub post: bool,
    /// 已通过检查的地址
    pub url: Url,
    /// 线路
    pub route: Route,
    /// 全部请求头
    pub headers: Vec<(String, String)>,
    /// 需要在这些状态码的正文里查找的文本
    pub expected: Option<(&'static str, &'static [u16])>,
    /// 单次请求时限
    pub timeout: Duration,
}

/// 单次请求的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HttpReply {
    /// 状态码
    pub status: u16,
    /// 重定向地址
    pub location: Option<String>,
    /// 正文是否含有要找的文本；没有查找时为假
    pub found: bool,
}

/// 传输端口；失败原因可能带地址，只返回没有响应。
pub trait Transport: Send + Sync {
    /// 发送一次请求，不跟随重定向；没有取得响应时为 `None`。
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Option<HttpReply>>;
    /// 进行一次 WebSocket 握手，成功后立即断开；地址为对应的 `https` 地址。
    fn handshake(&self, request: HttpRequest) -> BoxFuture<'_, bool>;
}

/// 用 `mp-http` 发送的正式实现。
#[derive(Debug, Clone)]
pub struct HttpTransport {
    verify: Verify,
}

impl HttpTransport {
    /// 指定证书的校验方式；正式环境用系统信任库（[`Self::default`]），测试只信任本机替身的证书。
    #[must_use]
    pub fn new(verify: Verify) -> Self {
        Self { verify }
    }
}

impl Default for HttpTransport {
    fn default() -> Self {
        Self::new(Verify::System)
    }
}

impl Transport for HttpTransport {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Option<HttpReply>> {
        Box::pin(async move {
            let kind = |error: HttpError| tracing::debug!("网络测试请求失败：{:?}", error.kind());
            send(request, self.verify.clone()).await.map_err(kind).ok()
        })
    }

    fn handshake(&self, request: HttpRequest) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let kind = |error: HttpError| tracing::debug!("网络测试握手失败：{:?}", error.kind());
            handshake(request, self.verify.clone())
                .await
                .map_err(kind)
                .unwrap_or(false)
        })
    }
}

fn client(request: &HttpRequest, verify: Verify, http2: bool) -> HttpClient {
    let headers = request.headers.iter();
    let (mut proxy, mut pin, mut trust_env) = (None, None, false);
    match &request.route {
        Route::Direct(addresses) => {
            pin = Some(mp_http::Pin {
                host: request.url.host_str().unwrap_or_default().to_owned(),
                addresses: addresses.clone(),
            });
        }
        Route::Proxy(address) => proxy = Some(address.clone()),
        Route::Environment => trust_env = true,
    }
    HttpClient::new(ClientOptions {
        headers: Some(
            headers
                .map(|(name, value)| (name.clone(), Some(value.clone())))
                .collect(),
        ),
        proxy,
        timeout: Some(request.timeout),
        verify,
        follow_redirects: false,
        http2,
        trust_env,
        pin,
        ..ClientOptions::default()
    })
}

async fn send(request: HttpRequest, verify: Verify) -> Result<HttpReply, HttpError> {
    let (method, body) = if request.post {
        (Method::POST, Body::Json(serde_json::json!({})))
    } else {
        (Method::GET, Body::Empty)
    };
    let options = RequestOptions {
        body,
        ..RequestOptions::default()
    };
    let mut response = client(&request, verify, true)
        .request_stream(method, request.url.as_str(), options)
        .await?;
    let mut reply = HttpReply {
        status: response.status().as_u16(),
        location: response
            .headers()
            .get("location")
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned()),
        found: false,
    };
    // 不需要核对的正文不读，随连接一起丢弃。
    let Some((text, _)) = request
        .expected
        .filter(|(_, statuses)| statuses.contains(&reply.status))
    else {
        return Ok(reply);
    };
    let mut finder = Finder::new(text);
    let mut size = 0;
    while let Some(chunk) = response.chunk().await? {
        size += chunk.len();
        if finder.push(&chunk) {
            reply.found = true;
            break;
        }
        if size > MAX_BODY_BYTES {
            tracing::debug!("网络测试的响应超过 {MAX_BODY_BYTES} 字节，停止读取");
            break;
        }
    }
    Ok(reply)
}

/// 分段查找文本，不区分 ASCII 大小写；只保留跨段匹配所需的末尾。
struct Finder {
    needle: Vec<u8>,
    tail: Vec<u8>,
}

impl Finder {
    fn new(text: &str) -> Self {
        Self {
            needle: text.to_ascii_lowercase().into_bytes(),
            tail: Vec::new(),
        }
    }

    fn push(&mut self, chunk: &[u8]) -> bool {
        self.tail.extend(chunk.iter().map(u8::to_ascii_lowercase));
        let found = self
            .tail
            .windows(self.needle.len())
            .any(|window| window == self.needle);
        let keep = self.needle.len().saturating_sub(1);
        self.tail.drain(..self.tail.len().saturating_sub(keep));
        found
    }
}

/// 发送升级请求（RFC 6455），核对 101 与 `Sec-WebSocket-Accept`。
async fn handshake(mut request: HttpRequest, verify: Verify) -> Result<bool, HttpError> {
    let mut nonce = [0_u8; 16];
    if getrandom::fill(&mut nonce).is_err() {
        return Ok(false);
    }
    let key = STANDARD.encode(nonce);
    let origin = request.url.origin().ascii_serialization();
    for (name, value) in [
        ("Origin", origin.as_str()),
        ("Connection", "Upgrade"),
        ("Upgrade", "websocket"),
        ("Sec-WebSocket-Version", "13"),
        ("Sec-WebSocket-Key", &key),
    ] {
        request.headers.push((name.to_owned(), value.to_owned()));
    }
    let response = client(&request, verify, false)
        .request_stream(Method::GET, request.url.as_str(), RequestOptions::default())
        .await?;
    let accepted = response
        .headers()
        .get("sec-websocket-accept")
        .is_some_and(|value| value.as_bytes() == accept_key(&key).as_bytes());
    Ok(response.status().as_u16() == 101 && accepted)
}

/// 服务端应返回的 `Sec-WebSocket-Accept`。
fn accept_key(key: &str) -> String {
    const MAGIC: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    let mut hash = Sha1::new();
    hash.update(key.as_bytes());
    hash.update(MAGIC.as_bytes());
    STANDARD.encode(hash.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_text_across_chunks() {
        let mut finder = Finder::new("MoviePilot");
        assert!(!finder.push(b"xx movie"));
        assert!(!finder.push(b"P"));
        assert!(finder.push(b"ILOT yy"));
        let mut finder = Finder::new("MoviePilot");
        assert!(!finder.push(b"movie"));
        assert!(!finder.push(b" pilot"));
    }

    #[test]
    fn accept_key_matches_the_specification() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }
}
