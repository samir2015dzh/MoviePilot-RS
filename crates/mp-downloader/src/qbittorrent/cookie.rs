//! 站点 Cookie 同步用到的解析：`http.cookies.SimpleCookie.load` 与 `urllib.parse.urlsplit(...).hostname`
//! 的移植，以及 Cookie API 条目的规整与合并键（`Qbittorrent.__normalize_cookie`/`__cookie_key`）。

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

/// `SimpleCookie.load` 抛出 `CookieError`（或 `urlsplit` 抛出 `ValueError`）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CookieError(pub String);

const WS: &str = r"[ \t\n\r\x0B\x0C]";
const KEY_CHARS: &str = r"A-Za-z0-9_!#%&'~`><@,:/$*+\-.^|)(?}{=";

static COOKIE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    let value_chars = format!(r"{KEY_CHARS}\[\]");
    let pattern = format!(
        r#"^{WS}*(?P<key>[{KEY_CHARS}]+?)({WS}*={WS}*(?P<val>"(?:[^\\"]|\\.)*"|(?:[A-Za-z0-9_]{{3,6}}day|[A-Za-z0-9_]{{3}}),{WS}[A-Za-z0-9_ \t\n\r\x0B\x0C\-]{{9,11}}{WS}[0-9:]{{8}}{WS}GMT|[{value_chars}]*))?{WS}*({WS}+|;|$)"#
    );
    Regex::new(&pattern).expect("Cookie 正则")
});

static UNQUOTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\(?:([0-3][0-7][0-7])|(.))").expect("反引号正则"));

const RESERVED: [&str; 10] = [
    "expires",
    "path",
    "comment",
    "domain",
    "max-age",
    "secure",
    "httponly",
    "version",
    "samesite",
    "partitioned",
];
const FLAGS: [&str; 3] = ["secure", "httponly", "partitioned"];

fn is_legal_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~:".contains(c))
}

fn has_control_character(text: &str) -> bool {
    text.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f)
}

/// `http.cookies._unquote`。
#[must_use]
pub fn unquote(value: &str) -> String {
    if value.chars().count() < 2 || !value.starts_with('"') || !value.ends_with('"') {
        return value.to_owned();
    }
    let inner = &value[1..value.len() - 1];
    UNQUOTE
        .replace_all(inner, |caps: &regex::Captures<'_>| {
            if let Some(octal) = caps.get(1) {
                u32::from_str_radix(octal.as_str(), 8)
                    .ok()
                    .and_then(char::from_u32)
                    .map(String::from)
                    .unwrap_or_default()
            } else {
                caps.get(2)
                    .map_or_else(String::new, |m| m.as_str().to_owned())
            }
        })
        .into_owned()
}

enum Item {
    Attribute(String, Option<String>),
    KeyValue(String, String, String),
}

/// `SimpleCookie().load(header)` 后按插入顺序取每个 Morsel 的 `(key, value)`。
///
/// 语法不合法时（Python 中途 `return`）返回空表；键非法或含控制字符等（Python 抛 `CookieError`）
/// 返回错误。
pub fn simple_cookie_load(header: &str) -> Result<Vec<(String, String)>, CookieError> {
    let mut items = Vec::new();
    let mut morsel_seen = false;
    let mut i = 0;
    while i < header.len() {
        let Some(caps) = COOKIE_PATTERN.captures(&header[i..]) else {
            break;
        };
        let key = caps.name("key").map_or("", |m| m.as_str()).to_owned();
        let value = caps.name("val").map(|m| m.as_str().to_owned());
        i += caps.get(0).map_or(0, |m| m.end());
        let lower = key.to_lowercase();
        if let Some(stripped) = key.strip_prefix('$') {
            if !morsel_seen {
                continue;
            }
            items.push(Item::Attribute(stripped.to_owned(), value));
        } else if RESERVED.contains(&lower.as_str()) {
            if !morsel_seen {
                return Ok(Vec::new());
            }
            match value {
                None if FLAGS.contains(&lower.as_str()) => {
                    items.push(Item::Attribute(key, Some("True".to_owned())));
                }
                None => return Ok(Vec::new()),
                Some(v) => items.push(Item::Attribute(key, Some(unquote(&v)))),
            }
        } else if let Some(v) = value {
            items.push(Item::KeyValue(key, unquote(&v), v));
            morsel_seen = true;
        } else {
            return Ok(Vec::new());
        }
    }
    let mut out: Vec<(String, String)> = Vec::new();
    for item in items {
        match item {
            Item::Attribute(key, value) => {
                let lower = key.to_lowercase();
                if !RESERVED.contains(&lower.as_str()) {
                    return Err(CookieError(format!("Invalid attribute {key:?}")));
                }
                let text = value.unwrap_or_else(|| "None".to_owned());
                if has_control_character(&lower) || has_control_character(&text) {
                    return Err(CookieError(format!(
                        "Control characters are not allowed in cookies {lower:?}"
                    )));
                }
            }
            Item::KeyValue(key, real, coded) => {
                if !is_legal_key(&key) {
                    return Err(CookieError(format!("Illegal key {key:?}")));
                }
                if has_control_character(&key)
                    || has_control_character(&real)
                    || has_control_character(&coded)
                {
                    return Err(CookieError(format!(
                        "Control characters are not allowed in cookies {key:?}"
                    )));
                }
                // dict 赋值：已存在的键保留原位置，只更新值
                if let Some(slot) = out.iter_mut().find(|(k, _)| *k == key) {
                    slot.1 = real;
                } else {
                    out.push((key, real));
                }
            }
        }
    }
    Ok(out)
}

/// `urllib.parse.urlparse(url).hostname`。
pub fn url_hostname(url: &str) -> Result<Option<String>, CookieError> {
    crate::pyurl::urlparse(url)
        .map(|parsed| parsed.hostname())
        .map_err(|e| CookieError(e.0))
}

/// `Qbittorrent.__build_site_cookies`：把站点 Cookie 请求头转成绑定目标主机的 Cookie API 条目。
pub fn build_site_cookies(url: &str, cookie_header: &str) -> Result<Vec<Value>, CookieError> {
    let Some(domain) = url_hostname(url)? else {
        return Ok(Vec::new());
    };
    Ok(simple_cookie_load(cookie_header)?
        .into_iter()
        .map(|(name, value)| {
            let mut entry = Map::new();
            entry.insert("domain".to_owned(), Value::String(domain.clone()));
            entry.insert("path".to_owned(), Value::String("/".to_owned()));
            entry.insert("name".to_owned(), Value::String(name));
            entry.insert("value".to_owned(), Value::String(value));
            Value::Object(entry)
        })
        .collect())
}

/// `Qbittorrent.__normalize_cookie`：只保留 Cookie API 支持且非空的字段。
#[must_use]
pub fn normalize_cookie(cookie: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    let Value::Object(source) = cookie else {
        return out;
    };
    for key in ["domain", "path", "name", "value", "expirationDate"] {
        match source.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) if s.is_empty() => {}
            Some(value) => {
                out.insert(key.to_owned(), value.clone());
            }
        }
    }
    out
}

/// `Qbittorrent.__cookie_key`：以（域, 路径（空为 `/`）, 名称）标识 Cookie；缺名称或域时为 `None`。
#[must_use]
pub fn cookie_key(cookie: &Map<String, Value>) -> Option<(Value, Value, Value)> {
    let name = cookie.get("name").filter(|v| crate::pyfmt::truthy(v))?;
    let domain = cookie.get("domain").filter(|v| crate::pyfmt::truthy(v))?;
    let path = cookie
        .get("path")
        .filter(|v| crate::pyfmt::truthy(v))
        .cloned()
        .unwrap_or_else(|| Value::String("/".to_owned()));
    Some((domain.clone(), path, name.clone()))
}
