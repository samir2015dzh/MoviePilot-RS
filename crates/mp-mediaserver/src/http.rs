//! Python `RequestUtils` 在 Emby 客户端里的用法：`get_res`/`post_res` 的查询参数编码与 requests 的
//! 重定向规则，失败时返回 `None`。
//!
//! - 查询参数按 requests 编码：值为 `None` 的项丢弃，其余 `urllib.parse.quote_plus`（UTF-8，保留
//!   `A-Za-z0-9_.-~`，空格写成 `+`），URL 已有查询串时以 `&` 追加。
//! - 请求头：默认只有 `Content-Type: application/x-www-form-urlencoded; charset=UTF-8`
//!   （`RequestUtils()` 把 User-Agent、Accept 置空）；`content_type=` 时换成指定值；`headers=` 时原样使用。
//! - 无正文的 POST 发送 `Content-Length: 0`（requests 的 `prepare_body`）。
//! - 重定向由本模块按 requests 规则跟随（最多 30 次）：303、302（非 HEAD）改为 GET，301 只把 POST 改为
//!   GET；除 307/308 外丢弃正文与 `Content-Type`/`Content-Length`。
//! - 任何传输错误（连接失败、超时、URL 非法、重定向过多）返回 `None`，与 `RequestUtils` 吞掉异常一致。

use std::time::Duration;

use mp_http::{Body, ClientOptions, HttpClient, Method, RequestOptions, Response, Url};
use serde_json::Value;

use crate::pyval::{PyErr, PyResult};

/// requests 的最大重定向次数（`DEFAULT_REDIRECT_LIMIT`）。
const MAX_REDIRECTS: usize = 30;
/// `RequestUtils()` 的缺省 `Content-Type`。
const DEFAULT_CONTENT_TYPE: &str = "application/x-www-form-urlencoded; charset=UTF-8";

/// `urllib.parse.quote_plus`（`safe=""`，UTF-8）。
#[must_use]
pub fn quote_plus(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len());
    for &b in text.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~') {
            out.push(char::from(b));
        } else if b == b' ' {
            out.push('+');
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// 可以写进日志的地址：去掉查询参数、片段与账号（密钥在查询参数里）。解析不了的只留问号之前的部分，带 `@` 的整个不写。
#[must_use]
pub fn loggable(url: &str) -> String {
    if let Ok(mut parsed) = Url::parse(url) {
        parsed.set_query(None);
        parsed.set_fragment(None);
        // 没有主机的地址设不了账号，也就没有账号。
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        return parsed.to_string();
    }
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let bare = &url[..end];
    if bare.contains('@') {
        "<无效地址>".to_owned()
    } else {
        bare.to_owned()
    }
}

/// 有序查询参数（Python `dict`：同名键原位替换，值为 `None` 时编码时丢弃）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Params(Vec<(String, Option<String>)>);

impl Params {
    /// 空参数。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `params[key] = value`。
    pub fn set(&mut self, key: &str, value: Option<String>) {
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value,
            None => self.0.push((key.to_owned(), value)),
        }
    }

    /// 链式设置文本值。
    #[must_use]
    pub fn with(mut self, key: &str, value: impl Into<String>) -> Self {
        self.set(key, Some(value.into()));
        self
    }

    /// `params.update(other)`。
    pub fn update(&mut self, other: &[(String, String)]) {
        for (k, v) in other {
            self.set(k, Some(v.clone()));
        }
    }

    /// requests 的 `_encode_params`。
    #[must_use]
    pub fn encode(&self) -> String {
        self.0
            .iter()
            .filter_map(|(k, v)| {
                v.as_ref()
                    .map(|v| format!("{}={}", quote_plus(k), quote_plus(v)))
            })
            .collect::<Vec<_>>()
            .join("&")
    }
}

/// 请求头设置。
#[derive(Debug, Clone)]
pub enum Headers {
    /// `RequestUtils()`
    Default,
    /// `RequestUtils(content_type=...)`
    ContentType(String),
    /// `RequestUtils(headers=...)`
    Custom(Vec<(String, String)>),
}

impl Headers {
    fn pairs(&self) -> Vec<(String, String)> {
        match self {
            Self::Default => vec![("Content-Type".to_owned(), DEFAULT_CONTENT_TYPE.to_owned())],
            Self::ContentType(ct) => vec![("Content-Type".to_owned(), ct.clone())],
            Self::Custom(pairs) => pairs.clone(),
        }
    }
}

/// 一次 `RequestUtils` 请求。
#[derive(Debug, Clone)]
pub struct Request {
    /// 方法
    pub method: Method,
    /// 地址（可带查询串）
    pub url: String,
    /// 查询参数
    pub params: Params,
    /// 正文（`data=`）
    pub data: Option<Vec<u8>>,
    /// 请求头
    pub headers: Headers,
    /// 超时（`RequestUtils(timeout=...)`，缺省 20 秒）
    pub timeout: Option<Duration>,
    /// 是否读取代理环境变量（requests 的 `trust_env`，缺省读取）
    pub trust_env: bool,
}

impl Request {
    /// `RequestUtils().get_res(url, params)`。
    #[must_use]
    pub fn get(url: impl Into<String>, params: Params) -> Self {
        Self {
            method: Method::GET,
            url: url.into(),
            params,
            data: None,
            headers: Headers::Default,
            timeout: None,
            trust_env: true,
        }
    }

    /// `RequestUtils().post_res(url, params=params)`。
    #[must_use]
    pub fn post(url: impl Into<String>, params: Params) -> Self {
        Self {
            method: Method::POST,
            ..Self::get(url, params)
        }
    }

    /// 发送；传输失败时为 `None`。
    pub async fn send(self) -> Option<Response> {
        let client = HttpClient::new(ClientOptions {
            timeout: self.timeout,
            follow_redirects: false,
            trust_env: self.trust_env,
            ..ClientOptions::default()
        });
        let encoded = self.params.encode();
        let mut url = self.url.clone();
        if !encoded.is_empty() {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&encoded);
        }
        let mut method = self.method.clone();
        let mut headers = self.headers.pairs();
        let mut data = self.data.clone();
        for _ in 0..=MAX_REDIRECTS {
            let mut request_headers = headers.clone();
            let body = match &data {
                Some(bytes) => Body::Bytes(bytes.clone()),
                None if method == Method::GET || method == Method::HEAD => Body::Empty,
                None => {
                    // requests 对无正文的 POST 等方法写出 `Content-Length: 0`，hyper 不会自动补上
                    request_headers.push(("Content-Length".to_owned(), "0".to_owned()));
                    Body::Empty
                }
            };
            let response = client
                .request(
                    method.clone(),
                    &url,
                    RequestOptions {
                        headers: Some(request_headers),
                        body,
                        follow_redirects: Some(false),
                        ..RequestOptions::default()
                    },
                )
                .await
                .inspect_err(|e| tracing::debug!("请求 {} 失败：{e}", loggable(&url)))
                .ok()?;
            let status = response.status().as_u16();
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let Some(location) = location.filter(|_| matches!(status, 301 | 302 | 303 | 307 | 308))
            else {
                return Some(response);
            };
            let base = response.url().clone();
            let location = if location.starts_with("//") {
                format!("{}:{location}", base.scheme())
            } else {
                location
            };
            let next: Url = base.join(&location).ok()?;
            if (matches!(status, 302 | 303) && method != Method::HEAD)
                || (status == 301 && method == Method::POST)
            {
                method = Method::GET;
            }
            if !matches!(status, 307 | 308) {
                headers.retain(|(name, _)| {
                    !name.eq_ignore_ascii_case("Content-Type")
                        && !name.eq_ignore_ascii_case("Content-Length")
                        && !name.eq_ignore_ascii_case("Transfer-Encoding")
                });
                data = None;
            }
            headers.retain(|(name, _)| !name.eq_ignore_ascii_case("Cookie"));
            if next.host_str() != base.host_str() {
                headers.retain(|(name, _)| !name.eq_ignore_ascii_case("Authorization"));
            }
            url = next.to_string();
        }
        tracing::debug!("请求 {} 重定向次数过多", loggable(&self.url));
        None
    }
}

/// `if res:`：requests 的 `Response.__bool__`（状态码小于 400）。
#[must_use]
pub fn ok(response: Option<&Response>) -> bool {
    response.is_some_and(|r| r.status().as_u16() < 400)
}

/// `res.json()`。
pub fn json(response: &Response) -> PyResult<Value> {
    serde_json::from_slice(response.bytes())
        .map_err(|e| PyErr::new("JSONDecodeError", e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logged_addresses_have_no_secrets() {
        for (url, wanted) in [
            (
                "http://h:8096/emby/Items?api_key=k#f",
                "http://h:8096/emby/Items",
            ),
            ("https://u:p@h/a?b", "https://h/a"),
            ("h:x/emby?api_key=k", "h:x/emby"),
            ("//h/emby?api_key=k", "//h/emby"),
            ("http://[bad/emby#k", "http://[bad/emby"),
            ("//u:p@h/emby?api_key=k", "<无效地址>"),
        ] {
            assert_eq!(loggable(url), wanted);
        }
    }

    #[test]
    fn encodes_like_requests() {
        let mut params = Params::new()
            .with("Fields", "ProviderIds,Path")
            .with("SearchTerm", "流浪地球 2");
        params.set("Season", None);
        params.set("Fields", Some("Path".to_owned()));
        assert_eq!(
            params.encode(),
            "Fields=Path&SearchTerm=%E6%B5%81%E6%B5%AA%E5%9C%B0%E7%90%83+2"
        );
        assert_eq!(quote_plus("a~*b"), "a~%2Ab");
    }
}
