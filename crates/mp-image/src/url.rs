//! 图片地址的解析与允许名单（Python `SecurityUtils` 的 URL 部分、`ImageHelper.thumbnail_url` 与 GitHub 镜像规则）。
//!
//! 允许名单、签名与缓存身份按 Python 的 `urllib.parse` 字符串规则处理；实际请求由 WHATWG 规则的 [`Url`] 发出。两套规则
//! 对异常写法的理解不同，正是绕过检查的常见手法，所以 [`Target::parse`] 只接受两边得出同一主机与端口的地址。

use std::sync::LazyLock;

use mp_downloader::pyfmt::py_str;
use mp_downloader::qbittorrent::encode::quote_plus;
use mp_http::Url;
use mp_torrent::pyurl::{self, Netloc, py_isspace, unquote, urlsplit_raw, urlunsplit};
use regex::Regex;
use serde_json::{Map, Value};

use crate::sign::strip_signature;

/// 通过写法检查的图片地址。
#[derive(Debug, Clone)]
pub struct Target {
    /// 去掉片段的原文，参与缓存身份与后续改写
    pub text: String,
    /// 实际请求的地址
    pub url: Url,
    /// Python 的 `netloc`（小写）
    pub netloc: String,
    /// Python 的 `hostname`
    pub hostname: String,
}

impl Target {
    /// 只接受 `http`/`https`、有主机、不带用户信息的地址；含控制字符，或主机部分含空白、反斜杠、百分号的拒绝。
    #[must_use]
    pub fn parse(url: &str) -> Option<Self> {
        if url.chars().any(char::is_control) {
            return None;
        }
        let text = strip_signature(url)?;
        let parts = urlsplit_raw(&text).ok()?;
        if !matches!(parts.scheme.as_deref(), Some("http" | "https")) {
            return None;
        }
        let netloc = parts.netloc?;
        if netloc.contains(|c| matches!(c, '@' | '\\' | '%') || py_isspace(c)) {
            return None;
        }
        let view = Netloc(&netloc);
        let hostname = view.hostname()?;
        let port = view.port().ok()?;
        let parsed = Url::parse(&text).ok()?;
        let host = parsed.host_str()?;
        // IPv4 的十六进制、十进制等写法会被规范成点分形式，之后按规范后的地址检查；其余 ASCII 主机名必须一致。
        let literal = literal_ip(&parsed).is_some();
        if !literal && hostname.is_ascii() && host != hostname {
            return None;
        }
        let expected = port.or_else(|| parsed.port_or_known_default());
        if port == Some(0) || parsed.port_or_known_default() != expected {
            return None;
        }
        Some(Self {
            netloc: netloc.to_lowercase(),
            hostname,
            url: parsed,
            text,
        })
    }

    /// `scheme://主机[:端口]`，日志只写到这里：路径与查询串可能带媒体服务器的密钥。
    #[must_use]
    pub fn origin(&self) -> String {
        self.url.origin().ascii_serialization()
    }

    /// 主机为 IP 字面量时的地址。
    #[must_use]
    pub fn literal_ip(&self) -> Option<std::net::IpAddr> {
        literal_ip(&self.url)
    }
}

fn literal_ip(url: &Url) -> Option<std::net::IpAddr> {
    let host = url.host_str()?;
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
        .parse()
        .ok()
}

/// 允许名单匹配：网络位置（含端口）相等，或是其子域名。
///
/// 名单项可以是域名或带协议的地址；空项忽略（Python 会把空项当成任意以点结尾的主机）。
#[must_use]
pub fn matches_allowlist<S: AsRef<str>>(target: &Target, allowed: &[S]) -> bool {
    allowed.iter().any(|domain| {
        let domain = domain.as_ref().to_lowercase();
        let Ok(parsed) = mp_downloader::pyurl::urlparse(&domain) else {
            return false;
        };
        let allowed = if parsed.netloc.is_empty() {
            parsed.path
        } else {
            parsed.netloc
        };
        !allowed.is_empty()
            && target
                .netloc
                .strip_suffix(&allowed)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    })
}

/// 受信主机匹配：网络位置或主机名完全相等（Python `url_matches_trusted_hosts`）。
#[must_use]
pub fn matches_trusted_host<S: AsRef<str>>(target: &Target, trusted: &[S]) -> bool {
    trusted.iter().any(|host| {
        let host = host.as_ref().to_lowercase();
        host == target.netloc || host == target.hostname.to_lowercase()
    })
}

fn with_scheme(address: &str) -> String {
    if address.contains("://") {
        address.to_owned()
    } else {
        format!("https://{address}")
    }
}

/// 从站点地址或图片域名取允许名单项 `scheme://主机[:端口]`（Python `normalize_image_domain`）。
#[must_use]
pub fn normalize_image_domain(address: &str) -> Option<String> {
    let address = mp_config::py_strip(address);
    if address.is_empty() {
        return None;
    }
    let parts = urlsplit_raw(&with_scheme(address)).ok()?;
    let scheme = parts
        .scheme
        .filter(|s| matches!(s.as_str(), "http" | "https"))?;
    let netloc = parts.netloc?;
    let view = Netloc(&netloc);
    (view.hostname().is_some() && view.username().is_none())
        .then(|| format!("{scheme}://{}", netloc.to_lowercase()))
}

/// 从各媒体服务器配置的 `host`/`play_host` 取受信主机（Python `_get_image_proxy_trusted_hosts`）。
///
/// 只应传入已启用的服务器。任何一项无法解析时整体不信任，与 Python 相同。
#[must_use]
pub fn trusted_hosts<'a>(
    configs: impl IntoIterator<Item = Option<&'a Map<String, Value>>>,
) -> Vec<String> {
    let mut hosts = Vec::new();
    for config in configs.into_iter().flatten() {
        for key in ["host", "play_host"] {
            let Some(value) = config.get(key).filter(|v| truthy(v)) else {
                continue;
            };
            let address = py_str(value);
            let address = mp_config::py_strip(&address);
            if address.is_empty() {
                continue;
            }
            let Ok(parts) = urlsplit_raw(&with_scheme(address)) else {
                tracing::debug!("媒体服务器地址无效，图片代理不信任任何媒体服务器主机");
                return Vec::new();
            };
            if let Some(netloc) = parts.netloc.filter(|n| !n.is_empty())
                && matches!(parts.scheme.as_deref(), Some("http" | "https"))
            {
                hosts.push(netloc.to_lowercase());
            }
        }
    }
    hosts.sort();
    hosts.dedup();
    hosts
}

/// Python 的真值判断。
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `parse_qsl(qs, keep_blank_values=True)`。
#[must_use]
pub fn parse_qsl(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (
                unquote(&name.replace('+', " ")),
                unquote(&value.replace('+', " ")),
            )
        })
        .collect()
}

/// 给 Emby/Jellyfin 的图片接口补上缩略参数（Python `ImageHelper.thumbnail_url`）。
///
/// 只改查询串，不改主机；已有更小的宽度或更低的质量时沿用。其他地址原样返回。
#[must_use]
pub fn thumbnail_url(url: &str, max_width: Option<u32>, quality: Option<u32>) -> String {
    static IMAGE_PATH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)/Items/[^/]+/Images/(?:Primary|Backdrop|Thumb)(?:/\d+)?$")
            .unwrap_or_else(|_| unreachable!("固定的正则"))
    });
    let Ok(parts) = urlsplit_raw(url) else {
        return url.to_owned();
    };
    if (max_width.is_none() && quality.is_none()) || !IMAGE_PATH.is_match(&parts.path) {
        return url.to_owned();
    }
    let mut params = parse_qsl(parts.query.as_deref().unwrap_or(""));
    for (name, limit) in [("maxWidth", max_width), ("quality", quality)] {
        let Some(limit) = limit else { continue };
        let value = params
            .iter()
            .filter(|(key, value)| {
                key.eq_ignore_ascii_case(name)
                    && !value.is_empty()
                    && value.bytes().all(|b| b.is_ascii_digit())
            })
            // 超出范围的数字一定大于上限，不影响取最小值。
            .map(|(_, value)| value.parse().unwrap_or(u32::MAX))
            .filter(|value| *value > 0 || name == "quality")
            .fold(limit, u32::min);
        params.retain(|(key, _)| !key.eq_ignore_ascii_case(name));
        params.push((name.to_owned(), value.to_string()));
    }
    let query: Vec<String> = params
        .iter()
        .map(|(name, value)| format!("{}={}", quote_plus(name), quote_plus(value)))
        .collect();
    urlunsplit(
        parts.scheme.as_deref(),
        parts.netloc.as_deref(),
        &parts.path,
        Some(&query.join("&")),
        parts.fragment.as_deref().filter(|f| !f.is_empty()),
    )
}

/// 公开 GitHub 图片的镜像地址（Python `ImageHelper._github_mirror_request`）；不适用时为 `None`。
///
/// 只镜像不带账号、除 `raw` 外没有查询参数的 HTTPS 静态图片，避免把临时凭据交给镜像站。
#[must_use]
pub fn github_mirror_url(url: &str, prefix: &str) -> Option<String> {
    if prefix.is_empty() {
        return None;
    }
    let parts = urlsplit_raw(url).ok()?;
    let netloc = parts.netloc.as_deref().unwrap_or("");
    let view = Netloc(netloc);
    let host = view.hostname().unwrap_or_default();
    let query = pyurl::parse_qsl(parts.query.as_deref().unwrap_or(""));
    let image = match host.as_str() {
        "raw.githubusercontent.com"
        | "avatars.githubusercontent.com"
        | "user-images.githubusercontent.com" => true,
        "github.com" => {
            parts.path.contains("/blob/") && query.iter().any(|(k, v)| k == "raw" && v == "true")
        }
        _ => false,
    };
    let plain = parts.scheme.as_deref() == Some("https")
        && matches!(view.port().ok()?, None | Some(443))
        && view.username().is_none_or(str::is_empty)
        && view.password().is_none_or(str::is_empty)
        && query.iter().all(|(k, _)| k.to_lowercase() == "raw");
    (image && plain).then(|| format!("{}/{url}", prefix.trim_end_matches('/')))
}

/// 重定向目标（Python `ImageHelper._redirect_target`）：相对地址按当前地址补全，写法检查同 [`Target::parse`]。
#[must_use]
pub fn redirect_target(current: &str, location: &str) -> Option<Target> {
    if location.is_empty() {
        return None;
    }
    Target::parse(&pyurl::urljoin(current, location).ok()?)
}

/// 两个地址的协议与网络位置是否逐字相同（决定重定向时能否保留 Cookie 与 Referer）。
#[must_use]
pub fn same_origin(a: &Target, b: &Target) -> bool {
    a.url.scheme() == b.url.scheme() && a.netloc == b.netloc
}
