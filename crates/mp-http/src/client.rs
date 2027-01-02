//! HTTP 客户端（Python `AsyncRequestUtils`，会话模式对应同步 `RequestUtils(use_session=True)`）。

use std::sync::{Mutex, PoisonError, RwLock};
use std::time::Duration;

use cookie_store::{CookieStore, RawCookie};
use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, COOKIE, HeaderMap, HeaderName, HeaderValue, LOCATION, SET_COOKIE,
};
use reqwest::{Method, StatusCode, Url};

use crate::cookies::{Cookies, cookie_header};
use crate::error::HttpError;
use crate::response::Response;
use crate::transport::{self, MAX_REDIRECTS, Pin, TransportKey, Verify};

/// 默认超时（连接与每次读取各自的上限，Python `timeout or 20`）。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);
/// 未指定时的 `Content-Type`。
pub const DEFAULT_CONTENT_TYPE: &str = "application/x-www-form-urlencoded; charset=UTF-8";
/// 关联 ID 请求头（Python `CORRELATION_ID_HEADER`）。
pub const CORRELATION_ID_HEADER: &str = "X-Request-ID";
/// 允许在连接失效时重放一次的方法（Python `_REQUESTS_RETRY_IDEMPOTENT_METHODS`）。
pub const IDEMPOTENT_METHODS: [Method; 3] = [Method::GET, Method::HEAD, Method::OPTIONS];

/// 客户端选项，字段与默认值对应 Python `AsyncRequestUtils.__init__`。
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct ClientOptions {
    /// 完整请求头；非空时忽略 `ua`/`content_type`/`accept_type`/`referer`，值为 `None` 的项丢弃
    pub headers: Option<Vec<(String, Option<String>)>>,
    /// User-Agent（去首尾空白，空串视为不设置）
    pub ua: Option<String>,
    /// 实例级 Cookie，发往所有主机
    pub cookies: Option<Cookies>,
    /// 代理地址（`http://`、`https://`、`socks5://`、`socks5h://`），见 [`convert_proxies`]
    pub proxy: Option<String>,
    /// 超时，`None` 或 0 为 20 秒
    pub timeout: Option<Duration>,
    /// 单独的建连超时（requests `timeout=(connect, read)` 的第一项），`None` 或 0 时与 `timeout` 相同
    pub connect_timeout: Option<Duration>,
    /// Referer
    pub referer: Option<String>,
    /// Content-Type，空为 [`DEFAULT_CONTENT_TYPE`]
    pub content_type: Option<String>,
    /// Accept，空则不设置（由底层默认 `*/*`）
    pub accept_type: Option<String>,
    /// 证书校验，默认不校验（与 Python 宿主一致）
    pub verify: Verify,
    /// 默认是否跟随重定向
    pub follow_redirects: bool,
    /// 是否允许 HTTP/2（TLS ALPN 协商，不支持时自动用 HTTP/1.1）
    pub http2: bool,
    /// 未指定代理时是否读取 `HTTP(S)_PROXY`/`ALL_PROXY`/`NO_PROXY` 环境变量
    pub trust_env: bool,
    /// 会话模式：服务端设置的 Cookie 跨请求保留（`requests.Session`）；默认每次请求独立
    pub persist_cookies: bool,
    /// 只连接到给定地址（见 [`Pin`]）。设置后不用代理、不读环境代理、不跟随重定向，请求其他主机报错
    pub pin: Option<Pin>,
    /// 非流式响应正文（解压后）的字节数上限，超过时为 [`HttpError::TooLarge`]
    pub max_body: usize,
}

/// 响应正文的缺省上限。
pub const DEFAULT_MAX_BODY: usize = 128 * 1024 * 1024;

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            headers: None,
            ua: None,
            cookies: None,
            proxy: None,
            timeout: None,
            connect_timeout: None,
            referer: None,
            content_type: None,
            accept_type: None,
            verify: Verify::Disabled,
            follow_redirects: true,
            http2: true,
            trust_env: true,
            persist_cookies: false,
            pin: None,
            max_body: DEFAULT_MAX_BODY,
        }
    }
}

impl ClientOptions {
    /// 实例默认请求头（Python `AsyncRequestUtils._headers`），按插入顺序。
    #[must_use]
    pub fn default_headers(&self) -> Vec<(String, String)> {
        if let Some(headers) = self.headers.as_ref().filter(|h| !h.is_empty()) {
            return headers
                .iter()
                .filter_map(|(k, v)| v.as_ref().map(|v| (k.clone(), v.clone())))
                .collect();
        }
        let mut out = Vec::new();
        if let Some(ua) = self
            .ua
            .as_deref()
            .map(mp_config::py_strip)
            .filter(|s| !s.is_empty())
        {
            out.push(("User-Agent".to_owned(), ua.to_owned()));
        }
        let content_type = self
            .content_type
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_CONTENT_TYPE);
        out.push(("Content-Type".to_owned(), content_type.to_owned()));
        if let Some(accept) = self.accept_type.as_deref().filter(|s| !s.is_empty()) {
            out.push(("Accept".to_owned(), accept.to_owned()));
        }
        if let Some(referer) = self.referer.as_deref().filter(|s| !s.is_empty()) {
            out.push(("referer".to_owned(), referer.to_owned()));
        }
        out
    }
}

/// requests 风格的代理配置（字符串或 `{"http": ..., "https": ...}`）。
#[derive(Debug, Clone, Copy)]
pub enum ProxyInput<'a> {
    /// 单个代理地址
    Url(&'a str),
    /// 分协议的代理
    Map {
        /// `http` 项
        http: Option<&'a str>,
        /// `https` 项
        https: Option<&'a str>,
    },
}

/// 转成单个代理地址（Python `_convert_proxies_for_httpx`）：字符串去空白；字典优先 `https`，
/// 其次 `http`；空白视为未设置。
#[must_use]
pub fn convert_proxies(input: ProxyInput<'_>) -> Option<String> {
    let clean = |s: Option<&str>| {
        s.map(mp_config::py_strip)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    match input {
        ProxyInput::Url(url) => clean(Some(url)),
        ProxyInput::Map { http, https } => clean(https).or_else(|| clean(http)),
    }
}

/// 系统代理（`PROXY_HOST` 或环境变量，见 `Settings::proxy`）转成客户端代理地址。
#[must_use]
pub fn proxy_from_settings(settings: &mp_config::Settings) -> Option<String> {
    let proxy = settings.proxy()?;
    convert_proxies(ProxyInput::Map {
        http: Some(&proxy.http),
        https: Some(&proxy.https),
    })
}

/// 请求正文。
#[derive(Debug, Clone, Default)]
pub enum Body {
    /// 无正文
    #[default]
    Empty,
    /// 表单（`data=dict`）
    Form(Vec<(String, String)>),
    /// JSON（`json=`）；实例已有 `Content-Type` 时沿用它（与 httpx 一致）
    Json(serde_json::Value),
    /// 原始字节
    Bytes(Vec<u8>),
}

/// 单次请求的选项。
#[derive(Debug, Clone, Default)]
pub struct RequestOptions {
    /// 追加到 URL 的查询参数
    pub params: Vec<(String, String)>,
    /// 替换实例请求头（Python `headers=` 关键字参数）
    pub headers: Option<Vec<(String, String)>>,
    /// 额外的 Cookie，与实例 Cookie 合并（同名覆盖）
    pub cookies: Option<Cookies>,
    /// 正文
    pub body: Body,
    /// 覆盖实例的重定向设置（`allow_redirects=`）
    pub follow_redirects: Option<bool>,
    /// 覆盖实例超时；作为整次请求的总时限（底层客户端不支持按请求设置读超时）
    pub timeout: Option<Duration>,
}

/// HTTP 客户端。底层连接池按（代理、证书、HTTP/2、环境代理、超时）在进程内共享，
/// 因此按调用创建实例的开销很小。
#[derive(Debug)]
pub struct HttpClient {
    headers: RwLock<Vec<(String, String)>>,
    cookies: Mutex<Cookies>,
    jar: Option<Mutex<CookieStore>>,
    proxy: Option<String>,
    timeout: Duration,
    connect_timeout: Duration,
    verify: Verify,
    follow_redirects: bool,
    http2: bool,
    trust_env: bool,
    pin: Option<Pin>,
    max_body: usize,
}

struct Prepared {
    method: Method,
    url: Url,
    headers: HeaderMap,
    cookies: Cookies,
    body: Body,
    follow: bool,
    timeout: Option<Duration>,
    idempotent: bool,
}

enum Outcome {
    Full(Response),
    Stream(reqwest::Response),
}

impl HttpClient {
    /// 按选项创建。
    #[must_use]
    pub fn new(options: ClientOptions) -> Self {
        let headers = options.default_headers();
        let timeout = options
            .timeout
            .filter(|t| !t.is_zero())
            .unwrap_or(DEFAULT_TIMEOUT);
        let connect_timeout = options
            .connect_timeout
            .filter(|t| !t.is_zero())
            .unwrap_or(timeout);
        let pinned = options.pin.is_some();
        Self {
            headers: RwLock::new(headers),
            cookies: Mutex::new(options.cookies.unwrap_or_default()),
            jar: options
                .persist_cookies
                .then(|| Mutex::new(CookieStore::default())),
            proxy: options
                .proxy
                .filter(|_| !pinned)
                .and_then(|p| convert_proxies(ProxyInput::Url(&p))),
            timeout,
            connect_timeout,
            verify: options.verify,
            follow_redirects: options.follow_redirects,
            http2: options.http2,
            trust_env: options.trust_env && !pinned,
            pin: options.pin,
            max_body: options.max_body,
        }
    }

    /// 当前实例请求头。
    #[must_use]
    pub fn headers(&self) -> Vec<(String, String)> {
        self.headers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 更新实例请求头（同名项替换值，大小写敏感，与 Python 字典一致）。
    pub fn update_headers(&self, headers: impl IntoIterator<Item = (String, String)>) {
        let mut current = self.headers.write().unwrap_or_else(PoisonError::into_inner);
        for (name, value) in headers {
            match current.iter_mut().find(|(n, _)| *n == name) {
                Some(slot) => slot.1 = value,
                None => current.push((name, value)),
            }
        }
    }

    /// 实例 Cookie 加上会话模式下服务端设置且未过期的 Cookie。
    #[must_use]
    pub fn get_cookies(&self) -> Cookies {
        let mut out = self
            .cookies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(jar) = &self.jar {
            for cookie in jar
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter_unexpired()
            {
                out.insert(cookie.name().to_owned(), cookie.value().to_owned());
            }
        }
        out
    }

    /// 代理地址。
    #[must_use]
    pub fn proxy(&self) -> Option<&str> {
        self.proxy.as_deref()
    }

    /// GET（`get_res`）。
    pub async fn get(&self, url: &str) -> Result<Response, HttpError> {
        self.request(Method::GET, url, RequestOptions::default())
            .await
    }

    /// GET 并按 httpx 规则取文本（`AsyncRequestUtils.get`）。
    pub async fn get_text(&self, url: &str) -> Result<String, HttpError> {
        Ok(self.get(url).await?.text())
    }

    /// GET 并解析 JSON（`get_json`，不检查状态码）。
    pub async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
    ) -> Result<T, HttpError> {
        self.get(url).await?.json()
    }

    /// POST JSON 并解析 JSON 响应（`post_json`，`json` 为 `None` 时发送 `{}`）。
    pub async fn post_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        json: Option<serde_json::Value>,
    ) -> Result<T, HttpError> {
        let body = Body::Json(json.unwrap_or_else(|| serde_json::json!({})));
        self.request(
            Method::POST,
            url,
            RequestOptions {
                body,
                ..RequestOptions::default()
            },
        )
        .await?
        .json()
    }

    /// POST（`post_res`）。
    pub async fn post(&self, url: &str, body: Body) -> Result<Response, HttpError> {
        self.request(
            Method::POST,
            url,
            RequestOptions {
                body,
                ..RequestOptions::default()
            },
        )
        .await
    }

    /// 发起请求并读完正文。
    ///
    /// 重试策略与 Python 相同：幂等方法（GET/HEAD/OPTIONS）遇到连接失效类错误重放一次；
    /// 走代理的 HTTPS 幂等请求在连接或协议错误后改用 TLS 1.2 重试一次；走代理且允许 HTTP/2 的
    /// 幂等请求遇到隧道中断时熔断该（代理, 主机）30 分钟并回落 HTTP/1.1。非幂等请求不重放。
    pub async fn request(
        &self,
        method: Method,
        url: &str,
        options: RequestOptions,
    ) -> Result<Response, HttpError> {
        match self.run(method, url, options, false).await? {
            Outcome::Full(response) => Ok(response),
            Outcome::Stream(_) => unreachable!("非流式请求总是读完正文"),
        }
    }

    /// 发起请求但不读取正文（大文件下载，`get_stream`）。重定向与重试同 [`Self::request`]，
    /// 重放只覆盖到收到响应头为止。
    pub async fn request_stream(
        &self,
        method: Method,
        url: &str,
        options: RequestOptions,
    ) -> Result<reqwest::Response, HttpError> {
        match self.run(method, url, options, true).await? {
            Outcome::Stream(response) => Ok(response),
            Outcome::Full(_) => unreachable!("流式请求不读取正文"),
        }
    }

    async fn run(
        &self,
        method: Method,
        url: &str,
        options: RequestOptions,
        stream: bool,
    ) -> Result<Outcome, HttpError> {
        let request = self.prepare(method, url, options)?;
        let proxy = self.proxy.as_deref();
        let tls_fallback = proxy.is_some() && request.url.scheme() == "https" && request.idempotent;
        let http2 = self.http2 && transport::h2_allowed(proxy, &request.url);

        if !(http2 && proxy.is_some() && request.idempotent) {
            let first = self.dispatch(&request, http2, false, stream).await;
            return match first {
                Err(e) if tls_fallback && e.is_tls_fallback() => {
                    self.dispatch(&request, http2, true, stream).await
                }
                other => other,
            };
        }
        match self.dispatch(&request, true, false, stream).await {
            Err(e) if e.is_h2_tunnel_break() => {
                if let Some(proxy) = proxy {
                    transport::trip_h2_breaker(proxy, &request.url);
                }
                match self.dispatch(&request, false, false, stream).await {
                    Err(e) if tls_fallback && e.is_tls_fallback() => {
                        self.dispatch(&request, false, true, stream).await
                    }
                    other => other,
                }
            }
            Err(e) if tls_fallback && e.is_tls_fallback() => {
                self.dispatch(&request, true, true, stream).await
            }
            other => other,
        }
    }

    fn prepare(
        &self,
        method: Method,
        url: &str,
        options: RequestOptions,
    ) -> Result<Prepared, HttpError> {
        let mut parsed = Url::parse(url).map_err(|e| HttpError::InvalidUrl(format!("{e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(HttpError::InvalidUrl(format!(
                "不支持的协议 {}",
                parsed.scheme()
            )));
        }
        if let Some(pin) = &self.pin
            && parsed.host_str() != Some(pin.host.as_str())
        {
            return Err(HttpError::InvalidUrl("主机与固定的地址不对应".to_owned()));
        }
        if !options.params.is_empty() {
            parsed.query_pairs_mut().extend_pairs(&options.params);
        }
        let mut pairs = options.headers.unwrap_or_else(|| self.headers());
        if !pairs
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(CORRELATION_ID_HEADER))
            && let Some(id) = mp_log::current_correlation_id()
        {
            pairs.push((CORRELATION_ID_HEADER.to_owned(), id));
        }
        let headers = build_headers(&pairs).inspect_err(|e| {
            if let HttpError::InvalidHeader { names } = e {
                tracing::warn!(
                    "HTTP 请求头无效（InvalidHeader），异常字段：{}，目标：{}",
                    names.join(", "),
                    origin(&parsed)
                );
            }
        })?;
        let mut cookies = self
            .cookies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for (name, value) in options.cookies.unwrap_or_default() {
            cookies.insert(name, value);
        }
        let idempotent = IDEMPOTENT_METHODS.contains(&method);
        Ok(Prepared {
            method,
            url: parsed,
            headers,
            cookies,
            body: options.body,
            // 重定向目标可能是别的主机，不在检查过的地址范围内，由调用方逐跳处理。
            follow: self.pin.is_none() && options.follow_redirects.unwrap_or(self.follow_redirects),
            timeout: options.timeout.filter(|t| !t.is_zero()),
            idempotent,
        })
    }

    async fn dispatch(
        &self,
        request: &Prepared,
        http2: bool,
        tls12_only: bool,
        stream: bool,
    ) -> Result<Outcome, HttpError> {
        let client = transport::client(&TransportKey {
            proxy: self.proxy.clone(),
            verify: self.verify.clone(),
            http2,
            trust_env: self.trust_env,
            tls12_only,
            timeout: self.timeout,
            connect_timeout: self.connect_timeout,
            pin: self.pin.clone(),
        })?;
        match self.attempt(&client, request, stream).await {
            // 复用了对端刚关闭的长连接时请求通常没有到达服务端，幂等方法重放一次。
            Err(e) if request.idempotent && e.is_stale_connection() => {
                self.attempt(&client, request, stream).await
            }
            other => other,
        }
    }

    /// 发送并按 httpx 规则手动跟随重定向；每跳都从 Cookie 存储取值并保存服务端设置的 Cookie。
    async fn attempt(
        &self,
        client: &reqwest::Client,
        request: &Prepared,
        stream: bool,
    ) -> Result<Outcome, HttpError> {
        let mut local = CookieStore::default();
        let mut method = request.method.clone();
        let mut url = request.url.clone();
        let mut headers = request.headers.clone();
        let mut body = request.body.clone();
        let mut set_cookies = Cookies::new();
        for _ in 0..=MAX_REDIRECTS {
            let mut builder = client
                .request(method.clone(), url.clone())
                .headers(headers.clone());
            if !headers.contains_key(COOKIE) {
                let value = self.with_store(&mut local, |store| {
                    cookie_value(&request.cookies, store, &url)
                });
                if !value.is_empty() {
                    builder = builder.header(COOKIE, latin1_value(&value)?);
                }
            }
            if let Some(timeout) = request.timeout {
                builder = builder.timeout(timeout);
            }
            builder = match &body {
                Body::Empty => builder,
                Body::Form(form) => builder.form(form),
                Body::Json(value) => {
                    let builder = if headers.contains_key(CONTENT_TYPE) {
                        builder
                    } else {
                        builder.header(CONTENT_TYPE, "application/json")
                    };
                    builder.body(serde_json::to_vec(value)?)
                }
                Body::Bytes(bytes) => builder.body(bytes.clone()),
            };
            let response = builder.send().await?;
            let raw: Vec<RawCookie<'static>> = response
                .headers()
                .get_all(SET_COOKIE)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .filter_map(|v| RawCookie::parse(v.to_owned()).ok())
                .collect();
            for cookie in &raw {
                set_cookies.insert(cookie.name().to_owned(), cookie.value().to_owned());
            }
            if !raw.is_empty() {
                self.with_store(&mut local, |store| {
                    store.store_response_cookies(raw.into_iter(), &url);
                });
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let redirect = request.follow && is_redirect(response.status());
            let Some(location) = location.filter(|_| redirect) else {
                return finish(response, set_cookies, stream, self.max_body).await;
            };
            let mut next = url
                .join(&location)
                .map_err(|e| HttpError::InvalidUrl(format!("重定向地址 {location}：{e}")))?;
            if !matches!(next.scheme(), "http" | "https") {
                return Err(HttpError::InvalidUrl(format!(
                    "重定向到不支持的协议 {}",
                    next.scheme()
                )));
            }
            if next.fragment().is_none() && url.fragment().is_some() {
                next.set_fragment(url.fragment());
            }
            let next_method = redirect_method(response.status(), &method);
            if next_method != method && next_method == Method::GET {
                body = Body::Empty;
            }
            if !same_origin(&url, &next) && !is_https_upgrade(&url, &next) {
                headers.remove(AUTHORIZATION);
            }
            headers.remove(COOKIE);
            method = next_method;
            url = next;
        }
        Err(HttpError::TooManyRedirects(MAX_REDIRECTS))
    }

    fn with_store<T>(&self, local: &mut CookieStore, f: impl FnOnce(&mut CookieStore) -> T) -> T {
        match &self.jar {
            Some(jar) => f(&mut jar.lock().unwrap_or_else(PoisonError::into_inner)),
            None => f(local),
        }
    }
}

/// 读取正文（解压之后），超过 `limit` 字节时停止：对方返回超大内容不能撑满内存。
async fn read_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, HttpError> {
    let declared = response.content_length().unwrap_or(0);
    if usize::try_from(declared).unwrap_or(usize::MAX) > limit {
        return Err(HttpError::TooLarge(limit));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > limit {
            return Err(HttpError::TooLarge(limit));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn finish(
    response: reqwest::Response,
    cookies: Cookies,
    stream: bool,
    max_body: usize,
) -> Result<Outcome, HttpError> {
    if stream {
        return Ok(Outcome::Stream(response));
    }
    let status = response.status();
    let url = response.url().clone();
    let headers = response.headers().clone();
    let body = read_body(response, max_body).await?;
    Ok(Outcome::Full(Response {
        status,
        url,
        headers,
        body,
        cookies,
    }))
}

fn cookie_value(base: &Cookies, store: &CookieStore, url: &Url) -> String {
    let mut parts = Vec::new();
    if !base.is_empty() {
        parts.push(cookie_header(base));
    }
    for (name, value) in store.get_request_values(url) {
        parts.push(format!("{name}={value}"));
    }
    parts.join("; ")
}

fn is_redirect(status: StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

/// httpx `_redirect_method`：303 与 302 改为 GET（HEAD 除外），301 只把 POST 改为 GET。
fn redirect_method(status: StatusCode, method: &Method) -> Method {
    match status.as_u16() {
        302 | 303 if *method != Method::HEAD => Method::GET,
        301 if *method == Method::POST => Method::GET,
        _ => method.clone(),
    }
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// 同主机从 http 默认端口升级到 https 默认端口时保留 Authorization（httpx `_is_https_redirect`）。
fn is_https_upgrade(from: &Url, to: &Url) -> bool {
    from.host_str() == to.host_str()
        && from.scheme() == "http"
        && from.port_or_known_default() == Some(80)
        && to.scheme() == "https"
        && to.port_or_known_default() == Some(443)
}

fn origin(url: &Url) -> String {
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{}://{host}:{port}", url.scheme()),
        (Some(host), None) => format!("{}://{host}", url.scheme()),
        _ => "<invalid-url>".to_owned(),
    }
}

/// 请求头值：按 latin-1 编码，首尾不能有空白，不能有制表符以外的控制字符（Python `_is_valid_header_part`）。
fn latin1_value(value: &str) -> Result<HeaderValue, HttpError> {
    let invalid = || HttpError::InvalidHeader {
        names: vec!["Cookie".to_owned()],
    };
    header_value(value).ok_or_else(invalid)
}

fn header_value(value: &str) -> Option<HeaderValue> {
    if value != mp_config::py_strip(value) {
        return None;
    }
    let mut bytes = Vec::with_capacity(value.len());
    for c in value.chars() {
        let code = u32::from(c);
        if code > 0xFF || (code < 0x20 && c != '\t') || code == 0x7F {
            return None;
        }
        bytes.push(u8::try_from(code).ok()?);
    }
    HeaderValue::from_bytes(&bytes).ok()
}

fn build_headers(pairs: &[(String, String)]) -> Result<HeaderMap, HttpError> {
    let mut headers = HeaderMap::new();
    let mut invalid = Vec::new();
    for (name, value) in pairs {
        let parsed_name = HeaderName::from_bytes(name.as_bytes()).ok().filter(|_| {
            !name.is_empty()
                && !name.starts_with(char::is_whitespace)
                && !name.contains([':', '\r', '\n'])
        });
        match (parsed_name, header_value(value)) {
            (Some(name), Some(value)) => {
                headers.append(name, value);
            }
            _ => invalid.push(name.clone()),
        }
    }
    if invalid.is_empty() {
        Ok(headers)
    } else {
        Err(HttpError::InvalidHeader { names: invalid })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_methods_follow_httpx() {
        let s = |c| StatusCode::from_u16(c).unwrap();
        assert_eq!(redirect_method(s(302), &Method::POST), Method::GET);
        assert_eq!(redirect_method(s(302), &Method::PUT), Method::GET);
        assert_eq!(redirect_method(s(303), &Method::HEAD), Method::HEAD);
        assert_eq!(redirect_method(s(301), &Method::POST), Method::GET);
        assert_eq!(redirect_method(s(301), &Method::PUT), Method::PUT);
        assert_eq!(redirect_method(s(307), &Method::POST), Method::POST);
        assert_eq!(redirect_method(s(308), &Method::POST), Method::POST);
    }

    #[test]
    fn header_validation_matches_python_rules() {
        assert!(header_value("abc\tdef").is_some());
        assert!(header_value("").is_some());
        assert!(header_value(" leading").is_none());
        assert!(header_value("trailing ").is_none());
        assert!(header_value("a\nb").is_none());
        assert!(header_value("del\x7f").is_none());
        assert!(header_value("café").is_some());
        assert!(header_value("中文").is_none());
        let err = build_headers(&[
            ("X-Ok".into(), "1".into()),
            ("Bad:Name".into(), "1".into()),
            ("X-Bad-Value".into(), "a\r\nb".into()),
        ])
        .unwrap_err();
        assert!(
            matches!(err, HttpError::InvalidHeader { names } if names == ["Bad:Name", "X-Bad-Value"])
        );
    }

    #[test]
    fn https_upgrade_keeps_authorization() {
        let a = Url::parse("http://h.example/a").unwrap();
        assert!(is_https_upgrade(
            &a,
            &Url::parse("https://h.example/b").unwrap()
        ));
        assert!(!is_https_upgrade(
            &a,
            &Url::parse("https://other.example/b").unwrap()
        ));
        assert!(!is_https_upgrade(
            &a,
            &Url::parse("https://h.example:8443/b").unwrap()
        ));
        assert!(same_origin(
            &a,
            &Url::parse("http://h.example:80/x").unwrap()
        ));
    }
}
