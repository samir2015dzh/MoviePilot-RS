//! `urllib.parse` 中种子下载用到的部分（CPython 3.14）：`urlsplit`、`urljoin`、`parse_qs`、`unquote`，
//! 以及 `UrlUtils.normalize_http_url`/`same_origin`。
//!
//! 只做 Python 的字符串切分，不做 WHATWG 规范化，保证重定向目标、确认表单地址与 Python 逐字一致。

/// 协议名允许的字符（`scheme_chars`）。
fn is_scheme_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')
}

/// 支持相对地址拼接的协议（`uses_relative`）。
const USES_RELATIVE: [&str; 20] = [
    "", "ftp", "http", "gopher", "nntp", "imap", "wais", "file", "https", "shttp", "mms",
    "prospero", "rtsp", "rtsps", "rtspu", "sftp", "svn", "svn+ssh", "ws", "wss",
];

/// 带网络位置的协议（`uses_netloc`）。
const USES_NETLOC: [&str; 27] = [
    "",
    "ftp",
    "http",
    "gopher",
    "nntp",
    "telnet",
    "imap",
    "wais",
    "file",
    "mms",
    "https",
    "shttp",
    "snews",
    "prospero",
    "rtsp",
    "rtsps",
    "rtspu",
    "rsync",
    "svn",
    "svn+ssh",
    "sftp",
    "nfs",
    "git",
    "git+ssh",
    "ws",
    "wss",
    "itms-services",
];

/// `urlsplit` 抛出的 `ValueError`。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct UrlError(pub String);

/// `_urlsplit` 的结果：缺失的部分为 `None`（`urlsplit` 对外表现为空串）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SplitUrl {
    /// 协议（小写）
    pub scheme: Option<String>,
    /// 网络位置
    pub netloc: Option<String>,
    /// 路径
    pub path: String,
    /// 查询串
    pub query: Option<String>,
    /// 片段
    pub fragment: Option<String>,
}

fn is_c0_or_space(c: char) -> bool {
    c <= ' '
}

/// `_urlsplit(url, None)`。
pub fn urlsplit_raw(url: &str) -> Result<SplitUrl, UrlError> {
    let mut url: String = url
        .trim_start_matches(is_c0_or_space)
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut out = SplitUrl::default();
    if let Some(i) = url.find(':')
        && i > 0
        && url.as_bytes()[0].is_ascii_alphabetic()
        && url[..i].chars().all(is_scheme_char)
    {
        out.scheme = Some(url[..i].to_ascii_lowercase());
        url = String::from(&url[i + 1..]);
    }
    if url.starts_with("//") {
        let rest = &url[2..];
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let netloc = rest[..end].to_owned();
        let has_open = netloc.contains('[');
        let has_close = netloc.contains(']');
        if has_open != has_close {
            return Err(UrlError("Invalid IPv6 URL".to_owned()));
        }
        if has_open && has_close {
            check_bracketed_netloc(&netloc)?;
        }
        url = String::from(&rest[end..]);
        out.netloc = Some(netloc);
    }
    if let Some((before, fragment)) = url.split_once('#') {
        out.fragment = Some(fragment.to_owned());
        url = String::from(before);
    }
    if let Some((before, query)) = url.split_once('?') {
        out.query = Some(query.to_owned());
        url = String::from(before);
    }
    out.path = url;
    Ok(out)
}

fn check_bracketed_netloc(netloc: &str) -> Result<(), UrlError> {
    let host_port = netloc.rsplit_once('@').map_or(netloc, |(_, h)| h);
    let hostname = match host_port.split_once('[') {
        Some((before, bracketed)) => {
            if !before.is_empty() {
                return Err(UrlError("Invalid IPv6 URL".to_owned()));
            }
            let (host, port) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            if !port.is_empty() && !port.starts_with(':') {
                return Err(UrlError("Invalid IPv6 URL".to_owned()));
            }
            host
        }
        None => host_port.split_once(':').map_or(host_port, |(h, _)| h),
    };
    if let Some(rest) = hostname.strip_prefix('v') {
        let valid = rest.split_once('.').is_some_and(|(hex, tail)| {
            !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()) && !tail.is_empty()
        });
        if !valid {
            return Err(UrlError("IPvFuture address is invalid".to_owned()));
        }
        return Ok(());
    }
    let addr = hostname.split_once('%').map_or(hostname, |(a, _)| a);
    if addr.parse::<std::net::Ipv6Addr>().is_ok() {
        return Ok(());
    }
    if hostname.parse::<std::net::Ipv4Addr>().is_ok() {
        return Err(UrlError("An IPv4 address cannot be in brackets".to_owned()));
    }
    Err(UrlError(format!(
        "{} does not appear to be an IPv4 or IPv6 address",
        mp_config::str_repr(hostname)
    )))
}

/// `_urlunsplit`。
#[must_use]
pub fn urlunsplit(
    scheme: Option<&str>,
    netloc: Option<&str>,
    path: &str,
    query: Option<&str>,
    fragment: Option<&str>,
) -> String {
    let mut url = path.to_owned();
    if let Some(netloc) = netloc {
        if !url.is_empty() && !url.starts_with('/') {
            url.insert(0, '/');
        }
        url = format!("//{netloc}{url}");
    } else if url.starts_with("//") {
        url = format!("//{url}");
    }
    if let Some(scheme) = scheme.filter(|s| !s.is_empty()) {
        url = format!("{scheme}:{url}");
    }
    if let Some(query) = query {
        url = format!("{url}?{query}");
    }
    if let Some(fragment) = fragment {
        url = format!("{url}#{fragment}");
    }
    url
}

/// `urljoin(base, url)`。
pub fn urljoin(base: &str, url: &str) -> Result<String, UrlError> {
    if base.is_empty() {
        return Ok(url.to_owned());
    }
    if url.is_empty() {
        return Ok(base.to_owned());
    }
    let b = urlsplit_raw(base)?;
    let u = urlsplit_raw(url)?;
    let scheme = u.scheme.clone().or_else(|| b.scheme.clone());
    if scheme != b.scheme
        || scheme
            .as_deref()
            .is_some_and(|s| !s.is_empty() && !USES_RELATIVE.contains(&s))
    {
        return Ok(url.to_owned());
    }
    let mut netloc = u.netloc.clone();
    if scheme
        .as_deref()
        .is_none_or(|s| s.is_empty() || USES_NETLOC.contains(&s))
    {
        if u.netloc.as_deref().is_some_and(|n| !n.is_empty()) {
            return Ok(urlunsplit(
                scheme.as_deref(),
                u.netloc.as_deref(),
                &u.path,
                u.query.as_deref(),
                u.fragment.as_deref(),
            ));
        }
        netloc.clone_from(&b.netloc);
    }
    let mut query = u.query.clone();
    let mut fragment = u.fragment.clone();
    if u.path.is_empty() {
        if query.is_none() {
            query.clone_from(&b.query);
            if fragment.is_none() {
                fragment.clone_from(&b.fragment);
            }
        }
        return Ok(urlunsplit(
            scheme.as_deref(),
            netloc.as_deref(),
            &b.path,
            query.as_deref(),
            fragment.as_deref(),
        ));
    }
    let mut base_parts: Vec<&str> = b.path.split('/').collect();
    if base_parts.last().is_some_and(|last| !last.is_empty()) {
        base_parts.pop();
    }
    let segments: Vec<&str> = if u.path.starts_with('/') {
        u.path.split('/').collect()
    } else {
        let mut segments: Vec<&str> = base_parts.into_iter().chain(u.path.split('/')).collect();
        if segments.len() > 2 {
            let last = segments.len() - 1;
            let middle: Vec<&str> = segments[1..last]
                .iter()
                .copied()
                .filter(|s| !s.is_empty())
                .collect();
            segments.splice(1..last, middle);
        }
        segments
    };
    let mut resolved: Vec<&str> = Vec::new();
    for segment in &segments {
        match *segment {
            ".." => {
                resolved.pop();
            }
            "." => {}
            other => resolved.push(other),
        }
    }
    if segments.last().is_some_and(|s| matches!(*s, "." | "..")) {
        resolved.push("");
    }
    let mut path = resolved.join("/");
    if path.is_empty() {
        "/".clone_into(&mut path);
    }
    Ok(urlunsplit(
        scheme.as_deref(),
        netloc.as_deref(),
        &path,
        query.as_deref(),
        fragment.as_deref(),
    ))
}

/// 使用 `;params` 的协议（`uses_params`）。
const USES_PARAMS: [&str; 16] = [
    "", "ftp", "hdl", "prospero", "http", "imap", "https", "shttp", "rtsp", "rtsps", "rtspu",
    "sip", "sips", "mms", "sftp", "tel",
];

/// `urlparse(url)`：`urlsplit` 之后再从路径最后一段拆出 `;params`（没有时为空串）。
pub fn urlparse(url: &str) -> Result<(SplitUrl, String), UrlError> {
    let mut parts = urlsplit_raw(url)?;
    let mut params = String::new();
    if USES_PARAMS.contains(&parts.scheme.as_deref().unwrap_or("")) {
        let last = parts.path.rfind('/').unwrap_or(0);
        if let Some(at) = parts.path[last..].find(';') {
            params.push_str(&parts.path[last + at + 1..]);
            parts.path.truncate(last + at);
        }
    }
    Ok((parts, params))
}

/// 网络位置的拆分视图（`NetlocResultMixins`）。
#[derive(Debug, Clone, Copy)]
pub struct Netloc<'a>(pub &'a str);

impl<'a> Netloc<'a> {
    fn userinfo(self) -> Option<&'a str> {
        self.0.rsplit_once('@').map(|(u, _)| u)
    }

    fn hostinfo(self) -> (&'a str, Option<&'a str>) {
        let host_port = self.0.rsplit_once('@').map_or(self.0, |(_, h)| h);
        let (host, port) = match host_port.split_once('[') {
            Some((_, bracketed)) => {
                let (host, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
                (host, after.split_once(':').map(|(_, p)| p))
            }
            None => match host_port.split_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (host_port, None),
            },
        };
        // Python：`if not port: port = None`
        (host, port.filter(|p| !p.is_empty()))
    }

    /// `.username`。
    #[must_use]
    pub fn username(self) -> Option<&'a str> {
        self.userinfo()
            .map(|u| u.split_once(':').map_or(u, |(n, _)| n))
    }

    /// `.password`。
    #[must_use]
    pub fn password(self) -> Option<&'a str> {
        self.userinfo()
            .and_then(|u| u.split_once(':').map(|(_, p)| p))
    }

    /// `.hostname`：小写，空为 `None`。
    #[must_use]
    pub fn hostname(self) -> Option<String> {
        let (host, _) = self.hostinfo();
        if host.is_empty() {
            return None;
        }
        Some(match host.split_once('%') {
            Some((h, zone)) => format!("{}%{zone}", h.to_lowercase()),
            None => host.to_lowercase(),
        })
    }

    /// `.port`：非数字或越界时报错。
    pub fn port(self) -> Result<Option<u16>, UrlError> {
        let Some(port) = self.hostinfo().1 else {
            return Ok(None);
        };
        if !port.chars().all(|c| c.is_ascii_digit()) {
            return Err(UrlError(format!(
                "Port could not be cast to integer value as {}",
                mp_config::str_repr(port)
            )));
        }
        let digits = port.trim_start_matches('0');
        if digits.len() > 5 {
            return Err(UrlError("Port out of range 0-65535".to_owned()));
        }
        let value: u32 = if digits.is_empty() {
            0
        } else {
            digits.parse().unwrap_or(u32::MAX)
        };
        u16::try_from(value)
            .map(Some)
            .map_err(|_| UrlError("Port out of range 0-65535".to_owned()))
    }
}

/// Python `str.isspace` 认定的空白（ASCII 控制空白、`\x1c`–`\x1f` 以及 Unicode 空白）。
#[must_use]
pub fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// `UrlUtils.normalize_http_url`：合法的绝对 HTTP(S) 地址去首尾空白后返回。
#[must_use]
pub fn normalize_http_url(url: &str) -> Option<String> {
    let normalized = url.trim_matches(py_isspace);
    if normalized.is_empty() || normalized.chars().any(py_isspace) {
        return None;
    }
    let parts = urlsplit_raw(normalized).ok()?;
    let netloc = Netloc(parts.netloc.as_deref().unwrap_or(""));
    let hostname = netloc.hostname();
    netloc.port().ok()?;
    let scheme = parts.scheme.as_deref().unwrap_or("");
    if !matches!(scheme, "http" | "https") || hostname.is_none() {
        return None;
    }
    Some(normalized.to_owned())
}

/// 地址的（协议, 主机名, 有效端口）；无效或带账号时为 `None`。
fn origin_of(url: &str) -> Option<(String, String, u16)> {
    let parts = urlsplit_raw(url).ok()?;
    let scheme = parts.scheme.unwrap_or_default();
    let netloc = Netloc(parts.netloc.as_deref().unwrap_or(""));
    if netloc.username().is_some_and(|u| !u.is_empty())
        || netloc.password().is_some_and(|p| !p.is_empty())
    {
        return None;
    }
    let port = netloc
        .port()
        .ok()?
        .unwrap_or(if scheme == "https" { 443 } else { 80 });
    Some((scheme, netloc.hostname().unwrap_or_default(), port))
}

/// `UrlUtils.same_origin`。
#[must_use]
pub fn same_origin(source: &str, destination: &str) -> bool {
    let (Some(a), Some(b)) = (normalize_http_url(source), normalize_http_url(destination)) else {
        return false;
    };
    match (origin_of(&a), origin_of(&b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// `unquote(s)`：按 UTF-8 解码百分号转义，非法字节替换为 U+FFFD。
#[must_use]
pub fn unquote(s: &str) -> String {
    if !s.contains('%') {
        return s.to_owned();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let hi = (bytes[i + 1] as char).to_digit(16).unwrap_or(0);
            let lo = (bytes[i + 2] as char).to_digit(16).unwrap_or(0);
            out.push(u8::try_from(hi * 16 + lo).unwrap_or(0));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `parse_qsl(qs)`（不保留空值、非严格模式、`&` 分隔）。
#[must_use]
pub fn parse_qsl(qs: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        out.push((
            unquote(&name.replace('+', " ")),
            unquote(&value.replace('+', " ")),
        ));
    }
    out
}

/// `parse_qs(qs).get(name, [])`。
#[must_use]
pub fn query_values(qs: &str, name: &str) -> Vec<String> {
    parse_qsl(qs)
        .into_iter()
        .filter(|(n, _)| n == name)
        .map(|(_, v)| v)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urljoin_matches_python() {
        let cases = [
            ("http://a/b/c/d;p?q", "g", "http://a/b/c/g"),
            ("http://a/b/c/d;p?q", "../g", "http://a/b/g"),
            ("http://a/b/c/d;p?q", "//g", "http://g"),
            ("http://a/b/c/d;p?q", "?y", "http://a/b/c/d;p?y"),
            ("http://a/b/c/d;p?q", "", "http://a/b/c/d;p?q"),
            ("http://a/b/c/d;p?q", "../../../g", "http://a/g"),
            (
                "https://x/dl.php?id=1",
                "magnet:?xt=urn:btih:a b",
                "magnet:?xt=urn:btih:a b",
            ),
            (
                "https://x/dl.php?id=1",
                "/t/1.torrent",
                "https://x/t/1.torrent",
            ),
            ("https://x/a/", ".", "https://x/a/"),
        ];
        for (base, rel, want) in cases {
            assert_eq!(urljoin(base, rel).unwrap(), want, "{base} + {rel}");
        }
    }

    #[test]
    fn params_belong_to_the_last_segment() {
        for (url, path, params) in [
            ("http://a/b;x/c;p;q?y#z", "/b;x/c", "p;q"),
            ("http://a/b;x/c", "/b;x/c", ""),
            ("magnet:x;y", "x;y", ""),
            ("b;y", "b", "y"),
        ] {
            let (parts, found) = urlparse(url).unwrap();
            assert_eq!((parts.path.as_str(), found.as_str()), (path, params));
        }
        assert!(urlparse("http://[::1/x").is_err());
    }

    #[test]
    fn origin_rules() {
        assert!(same_origin(
            "https://A.example/x",
            "https://a.example:443/y"
        ));
        assert!(!same_origin("https://a.example/x", "http://a.example/y"));
        assert!(!same_origin(
            "https://u:p@a.example/x",
            "https://a.example/y"
        ));
        assert!(!same_origin(
            "https://a.example:bad/x",
            "https://a.example/y"
        ));
        assert!(normalize_http_url(" http://a/ ").is_some());
        assert!(normalize_http_url("http://a b/").is_none());
    }

    #[test]
    fn query_parsing() {
        assert_eq!(query_values("a=1&b=&a=2&c", "a"), ["1", "2"]);
        assert_eq!(query_values("x=%E4%BD%A0+y", "x"), ["你 y"]);
    }
}
