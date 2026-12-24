//! 站点 HTTP 端口与基于 `mp-http` 的实现（Python `_SiteHttpAdapter`、`_DownloadHttpAdapter`）。
//!
//! 站点页面与换票的 GET 逐跳跟随重定向：跨来源后不再携带 Cookie、认证头与 Referer。连接测试另外允许同主机默认端口的
//! HTTP 到 HTTPS 升级保留凭据。

use std::collections::HashSet;
use std::time::Duration;

use mp_http::{Body, ClientOptions, HttpClient, Method, RequestOptions, cookie_parse};
use mp_torrent::pyurl::{self, Netloc, normalize_http_url, same_origin, urljoin};
use mp_torrent::transport::BoxFuture;
use serde_json::Value;

/// 重定向最多请求的跳数。
const MAX_HOPS: usize = 9;
/// 跨来源时清除的请求头。
const CREDENTIAL_HEADERS: [&str; 4] = ["cookie", "authorization", "proxy-authorization", "referer"];

/// 请求正文。
#[derive(Debug, Clone, Default, PartialEq)]
pub enum SiteBody {
    /// 无正文
    #[default]
    Empty,
    /// 表单
    Form(Vec<(String, String)>),
    /// JSON
    Json(Value),
    /// 原始字节
    Bytes(Vec<u8>),
}

/// 一次站点请求（Python `RequestUtils(...)` 的构造参数加请求参数）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SiteRequest {
    /// 是否 POST（站点访问只用 GET 与 POST）
    pub post: bool,
    /// 地址
    pub url: String,
    /// 请求头；给出且非空时替换默认请求头（同 Python，`ua` 与 `referer` 不再附加）
    pub headers: Vec<(String, String)>,
    /// 追加到最终请求头的项（Python `update_headers`）
    pub extra_headers: Vec<(String, String)>,
    /// Cookie 文本
    pub cookie: Option<String>,
    /// User-Agent
    pub ua: Option<String>,
    /// Referer
    pub referer: Option<String>,
    /// 代理地址
    pub proxy: Option<String>,
    /// 超时秒数；`None` 用客户端默认值（20 秒）
    pub timeout: Option<u64>,
    /// 追加的查询参数
    pub params: Vec<(String, String)>,
    /// 正文
    pub body: SiteBody,
    /// 是否由客户端自动跟随重定向
    pub follow_redirects: bool,
}

/// 站点响应。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SiteResponse {
    /// 状态码
    pub status: u16,
    /// 状态原因短语（按状态码取标准短语，非标准状态码为空）
    pub reason: String,
    /// 响应头
    pub headers: Vec<(String, String)>,
    /// 原始正文
    pub content: Vec<u8>,
    /// 按响应头字符集解码的正文
    pub text: String,
}

impl SiteResponse {
    /// 按名称（忽略大小写）取第一个响应头。
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// 响应可用（Python `requests.Response` 的真值：状态码小于 400）。
pub(crate) fn usable(response: SiteResponse) -> Option<SiteResponse> {
    (response.status < 400).then_some(response)
}

/// 没有拿到响应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HttpError {
    /// 请求地址或响应 `Location` 无效（Python `ValueError`）
    #[error("站点请求地址或重定向目标无效")]
    Invalid,
    /// 网络错误或超时（Python 返回 `None`）
    #[error("站点无响应（网络错误或超时）")]
    NoResponse,
}

/// 站点 HTTP 端口：发送一次请求。
pub trait SiteHttp: Send + Sync {
    /// 发送请求并读完正文。
    fn send(&self, request: SiteRequest) -> BoxFuture<'_, Result<SiteResponse, HttpError>>;
}

/// `mp-http` 实现。
#[derive(Debug, Clone, Copy, Default)]
pub struct HttpSite;

impl SiteHttp for HttpSite {
    fn send(&self, request: SiteRequest) -> BoxFuture<'_, Result<SiteResponse, HttpError>> {
        Box::pin(async move {
            let headers = (!request.headers.is_empty()).then(|| {
                request
                    .headers
                    .into_iter()
                    .map(|(k, v)| (k, Some(v)))
                    .collect()
            });
            let client = HttpClient::new(ClientOptions {
                headers,
                ua: request.ua,
                cookies: request
                    .cookie
                    .as_deref()
                    .filter(|c| !c.is_empty())
                    .map(cookie_parse),
                referer: request.referer,
                proxy: request.proxy,
                timeout: request.timeout.map(Duration::from_secs),
                follow_redirects: request.follow_redirects,
                ..ClientOptions::default()
            });
            client.update_headers(request.extra_headers);
            let response = client
                .request(
                    if request.post {
                        Method::POST
                    } else {
                        Method::GET
                    },
                    &request.url,
                    RequestOptions {
                        params: request.params,
                        body: match request.body {
                            SiteBody::Empty => Body::Empty,
                            SiteBody::Form(fields) => Body::Form(fields),
                            SiteBody::Json(value) => Body::Json(value),
                            SiteBody::Bytes(bytes) => Body::Bytes(bytes),
                        },
                        follow_redirects: Some(request.follow_redirects),
                        ..RequestOptions::default()
                    },
                )
                .await
                .map_err(|error| match error {
                    mp_http::HttpError::InvalidUrl(_) => HttpError::Invalid,
                    _ => HttpError::NoResponse,
                })?;
            Ok(SiteResponse {
                status: response.status().as_u16(),
                reason: response
                    .status()
                    .canonical_reason()
                    .unwrap_or("")
                    .to_owned(),
                headers: response
                    .headers()
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.as_str().to_owned(),
                            String::from_utf8_lossy(v.as_bytes()).into_owned(),
                        )
                    })
                    .collect(),
                text: response.text(),
                content: response.into_bytes(),
            })
        })
    }
}

/// `url_origin_for_log`：只保留协议、主机与端口。
#[must_use]
pub fn url_origin_for_log(url: &str) -> String {
    let invalid = || "（地址无法解析）".to_owned();
    let Ok(split) = pyurl::urlsplit_raw(url) else {
        return invalid();
    };
    let netloc = split.netloc.unwrap_or_default();
    let netloc = Netloc(&netloc);
    let Ok(port) = netloc.port() else {
        return invalid();
    };
    format!(
        "{}://{}{}",
        split.scheme.unwrap_or_default(),
        netloc.hostname().unwrap_or_default(),
        port.filter(|p| *p != 0)
            .map_or_else(String::new, |p| format!(":{p}"))
    )
}

/// 跳转目标：只接受不带账号的 HTTP(S) 地址。
fn redirect_destination(url: &str, location: Option<&str>) -> Result<String, &'static str> {
    let Some(location) = location.filter(|l| !l.is_empty()) else {
        return Err("站点请求重定向缺少目标地址");
    };
    let invalid = "站点请求重定向目标无效";
    let destination = urljoin(url, location).map_err(|_| invalid)?;
    let split = pyurl::urlsplit_raw(&destination).map_err(|_| invalid)?;
    let netloc = split.netloc.unwrap_or_default();
    let netloc = Netloc(&netloc);
    let plain = |v: Option<&str>| v.is_none_or(str::is_empty);
    if !matches!(split.scheme.as_deref(), Some("http" | "https"))
        || netloc.hostname().is_none_or(|h| h.is_empty())
        || !plain(netloc.username())
        || !plain(netloc.password())
    {
        return Err(invalid);
    }
    Ok(destination)
}

/// `_redirect_keeps_credentials`：同源，或同主机从默认 HTTP 端口升级到默认 HTTPS 端口。
#[must_use]
pub fn redirect_keeps_credentials(source: &str, destination: &str) -> bool {
    if same_origin(source, destination) {
        return true;
    }
    let part = |url: &str| {
        let url = normalize_http_url(url)?;
        let split = pyurl::urlsplit_raw(&url).ok()?;
        let netloc = split.netloc?;
        let netloc = Netloc(&netloc);
        if netloc.username().is_some_and(|u| !u.is_empty())
            || netloc.password().is_some_and(|p| !p.is_empty())
        {
            return None;
        }
        Some((split.scheme?, netloc.hostname()?, netloc.port().ok()?))
    };
    let (Some(origin), Some(target)) = (part(source), part(destination)) else {
        return false;
    };
    origin.0 == "http"
        && target.0 == "https"
        && origin.1 == target.1
        && matches!(origin.2, None | Some(80))
        && matches!(target.2, None | Some(443))
}

/// 重定向凭据策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectPolicy {
    /// 站点页面：允许同主机的默认端口 HTTPS 升级保留凭据
    Page,
    /// 换票：只有同源保留凭据
    Download,
}

/// 逐跳跟随重定向的 GET；重定向无效、出现环路或超过上限时记录来源地址的告警并返回 `None`，与请求失败一致。
pub async fn open_get(
    http: &dyn SiteHttp,
    request: SiteRequest,
    policy: RedirectPolicy,
) -> Option<SiteResponse> {
    let landed = open_get_at(http, request, policy).await;
    landed.map(|(response, _)| response)
}

/// 同 [`open_get`]，另外说明途中有没有离开站点自己的地址：离开过为 `true`，这时最后的应答是没有带凭据请求来的。
pub async fn open_get_at(
    http: &dyn SiteHttp,
    mut request: SiteRequest,
    policy: RedirectPolicy,
) -> Option<(SiteResponse, bool)> {
    request.post = false;
    request.follow_redirects = false;
    let mut seen = HashSet::new();
    let mut failure = "站点请求重定向次数超过上限";
    let mut away = false;
    for _ in 0..MAX_HOPS {
        if !seen.insert(request.url.clone()) {
            failure = "站点请求重定向出现环路";
            break;
        }
        let response = match http.send(request.clone()).await {
            Ok(response) => response,
            Err(HttpError::NoResponse) => return None,
            Err(HttpError::Invalid) => {
                failure = "站点请求地址或重定向目标无效";
                break;
            }
        };
        if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            return Some((response, away));
        }
        match follow(&mut request, &response, policy) {
            Ok(kept) => away |= !kept,
            Err(reason) => {
                failure = reason;
                break;
            }
        }
    }
    tracing::warn!("{failure}：{}", url_origin_for_log(&request.url));
    None
}

/// 把请求改到跳转目标；凭据按策略保留或清除，返回是否保留。
fn follow(
    request: &mut SiteRequest,
    response: &SiteResponse,
    policy: RedirectPolicy,
) -> Result<bool, &'static str> {
    let destination = redirect_destination(&request.url, response.header("location"))?;
    let keep = match policy {
        RedirectPolicy::Page => redirect_keeps_credentials(&request.url, &destination),
        RedirectPolicy::Download => same_origin(&request.url, &destination),
    };
    if !keep {
        request.cookie = None;
        request.referer = None;
        for headers in [&mut request.headers, &mut request.extra_headers] {
            headers.retain(|(name, _)| {
                !CREDENTIAL_HEADERS
                    .iter()
                    .any(|credential| name.eq_ignore_ascii_case(credential))
            });
        }
    }
    request.params.clear();
    request.url = destination;
    Ok(keep)
}

/// 只发送一次的 POST。站点用 301、302、303 应答时接着按 [`open_get`] 的规则取结果页；307 与 308 要求把表单再发一遍，这里不发，
/// 原样返回这个应答。
pub async fn open_post(
    http: &dyn SiteHttp,
    mut request: SiteRequest,
    policy: RedirectPolicy,
) -> Option<SiteResponse> {
    request.post = true;
    request.follow_redirects = false;
    let response = http.send(request.clone()).await.ok()?;
    if !matches!(response.status, 301..=303) {
        return Some(response);
    }
    if let Err(reason) = follow(&mut request, &response, policy) {
        tracing::warn!("{reason}：{}", url_origin_for_log(&request.url));
        return None;
    }
    request.body = SiteBody::Empty;
    for headers in [&mut request.headers, &mut request.extra_headers] {
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("content-type"));
    }
    open_get(http, request, policy).await
}
