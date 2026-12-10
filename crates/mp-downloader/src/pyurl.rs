//! `urllib.parse` 的最小移植：`urlparse`/`urlunparse`、`hostname`/`port` 与 `urljoin` 相对路径拼接。
//!
//! 只覆盖 qBittorrent 客户端构造基础地址、站点 Cookie 取主机名所需的部分，行为按 `CPython` 3.14。

#![allow(clippy::assigning_clones)]

/// 允许出现在协议名中的字符（`scheme_chars`）。
fn is_scheme_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')
}

/// 使用 `;params` 的协议（`uses_params`）。
const USES_PARAMS: [&str; 16] = [
    "", "ftp", "hdl", "prospero", "http", "imap", "https", "shttp", "rtsp", "rtsps", "rtspu",
    "sip", "sips", "mms", "sftp", "tel",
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

/// 支持相对地址拼接的协议（`uses_relative`）。
const USES_RELATIVE: [&str; 20] = [
    "", "ftp", "http", "gopher", "nntp", "imap", "wais", "file", "https", "shttp", "mms",
    "prospero", "rtsp", "rtsps", "rtspu", "sftp", "svn", "svn+ssh", "ws", "wss",
];

/// `urlparse` 的结果（六元组）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParseResult {
    /// 协议（已转小写）
    pub scheme: String,
    /// 网络位置
    pub netloc: String,
    /// 路径
    pub path: String,
    /// `;` 之后的参数
    pub params: String,
    /// 查询串
    pub query: String,
    /// 片段
    pub fragment: String,
}

/// `urlsplit`/`urlparse` 抛出的 `ValueError`。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct UrlError(pub String);

/// `urllib.parse.urlparse(url)`。
pub fn urlparse(url: &str) -> Result<ParseResult, UrlError> {
    let mut url: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut result = ParseResult::default();
    if let Some(i) = url.find(':')
        && i > 0
        && url.as_bytes()[0].is_ascii_alphabetic()
        && url[..i].chars().all(is_scheme_char)
    {
        result.scheme = url[..i].to_ascii_lowercase();
        url = url[i + 1..].to_owned();
    }
    if url.starts_with("//") {
        let rest = &url[2..];
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let netloc = rest[..end].to_owned();
        if netloc.contains('[') != netloc.contains(']') {
            return Err(UrlError("Invalid IPv6 URL".to_owned()));
        }
        url = rest[end..].to_owned();
        result.netloc = netloc;
    }
    if let Some((before, fragment)) = url.split_once('#') {
        result.fragment = fragment.to_owned();
        url = before.to_owned();
    }
    if let Some((before, query)) = url.split_once('?') {
        result.query = query.to_owned();
        url = before.to_owned();
    }
    if USES_PARAMS.contains(&result.scheme.as_str()) && url.contains(';') {
        let split_at = match url.rfind('/') {
            Some(slash) => url[slash..].find(';').map(|i| i + slash),
            None => url.find(';'),
        };
        if let Some(i) = split_at {
            result.params = url[i + 1..].to_owned();
            url.truncate(i);
        }
    }
    result.path = url;
    Ok(result)
}

impl ParseResult {
    /// `_hostinfo`：（主机名原文, 端口原文）。
    fn hostinfo(&self) -> (&str, Option<&str>) {
        let hostinfo = self
            .netloc
            .rsplit_once('@')
            .map_or(self.netloc.as_str(), |(_, h)| h);
        let (hostname, port) = match hostinfo.split_once('[') {
            Some((_, bracketed)) => {
                let (host, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
                (host, after.split_once(':').map_or("", |(_, p)| p))
            }
            None => hostinfo.split_once(':').unwrap_or((hostinfo, "")),
        };
        (hostname, (!port.is_empty()).then_some(port))
    }

    /// `.hostname`：小写主机名（`%` 之后的区域标识保持原样），空为 `None`。
    #[must_use]
    pub fn hostname(&self) -> Option<String> {
        let (hostname, _) = self.hostinfo();
        if hostname.is_empty() {
            return None;
        }
        Some(match hostname.split_once('%') {
            Some((host, zone)) => format!("{}%{zone}", host.to_lowercase()),
            None => hostname.to_lowercase(),
        })
    }

    /// `.port`：无端口为 `None`；非数字或越界时报错（`ValueError`）。
    pub fn port(&self) -> Result<Option<u16>, UrlError> {
        let Some(port) = self.hostinfo().1 else {
            return Ok(None);
        };
        if !port.chars().all(|c| c.is_ascii_digit()) {
            return Err(UrlError(format!(
                "Port could not be cast to integer value as {}",
                mp_config::str_repr(port)
            )));
        }
        port.parse::<u32>()
            .ok()
            .and_then(|p| u16::try_from(p).ok())
            .map(Some)
            .ok_or_else(|| UrlError("Port out of range 0-65535".to_owned()))
    }

    /// `geturl()`（`urlunparse`）。
    #[must_use]
    pub fn geturl(&self) -> String {
        let mut url = self.path.clone();
        let netloc = if !self.netloc.is_empty() {
            Some(self.netloc.as_str())
        } else if !self.scheme.is_empty()
            && USES_NETLOC.contains(&self.scheme.as_str())
            && (url.is_empty() || url.starts_with('/'))
        {
            Some("")
        } else {
            None
        };
        if !self.params.is_empty() {
            url = format!("{url};{}", self.params);
        }
        if let Some(netloc) = netloc {
            if !url.is_empty() && !url.starts_with('/') {
                url.insert(0, '/');
            }
            url = format!("//{netloc}{url}");
        } else if url.starts_with("//") {
            url = format!("//{url}");
        }
        if !self.scheme.is_empty() {
            url = format!("{}:{url}", self.scheme);
        }
        if !self.query.is_empty() {
            url = format!("{url}?{}", self.query);
        }
        if !self.fragment.is_empty() {
            url = format!("{url}#{}", self.fragment);
        }
        url
    }
}

/// `urljoin(base, relative)`，`relative` 为不以 `/` 开头、不含协议、查询和片段的相对路径。
pub fn urljoin_path(base: &str, relative: &str) -> Result<String, UrlError> {
    let parsed = urlparse(base)?;
    if !USES_RELATIVE.contains(&parsed.scheme.as_str()) {
        return Ok(relative.to_owned());
    }
    // urljoin 用 urlsplit 拆基础地址，`;params` 仍属于路径
    let base_path = if parsed.params.is_empty() {
        parsed.path.clone()
    } else {
        format!("{};{}", parsed.path, parsed.params)
    };
    let mut base_parts: Vec<&str> = base_path.split('/').collect();
    if base_parts.last().is_some_and(|last| !last.is_empty()) {
        base_parts.pop();
    }
    let mut segments: Vec<&str> = base_parts.into_iter().chain(relative.split('/')).collect();
    if segments.len() > 2 {
        let last = segments.len() - 1;
        let middle: Vec<&str> = segments[1..last]
            .iter()
            .copied()
            .filter(|s| !s.is_empty())
            .collect();
        segments.splice(1..last, middle);
    }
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
        path = "/".to_owned();
    }
    let mut url = path;
    if !url.starts_with('/') {
        url.insert(0, '/');
    }
    url = format!("//{}{url}", parsed.netloc);
    if !parsed.scheme.is_empty() {
        url = format!("{}:{url}", parsed.scheme);
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_join_like_python() {
        let parsed = urlparse("//127.0.0.1:8080").unwrap();
        assert_eq!(parsed.netloc, "127.0.0.1:8080");
        assert_eq!(parsed.port().unwrap(), Some(8080));
        assert_eq!(parsed.geturl(), "//127.0.0.1:8080");
        let parsed = urlparse("HTTP://Host.Test/qb;x?a=1#f").unwrap();
        assert_eq!(parsed.scheme, "http");
        assert_eq!(parsed.params, "x");
        assert_eq!(parsed.hostname().as_deref(), Some("host.test"));
        assert_eq!(parsed.geturl(), "http://Host.Test/qb;x?a=1#f");
        assert!(urlparse("//h:abc").unwrap().port().is_err());
        assert!(urlparse("//h:70000").unwrap().port().is_err());
        assert_eq!(
            urljoin_path("http://h:1/qb/", "api/v2/app/version").unwrap(),
            "http://h:1/qb/api/v2/app/version"
        );
        assert_eq!(
            urljoin_path("http://h:1/?q=1/", "api/v2/a/b").unwrap(),
            "http://h:1/api/v2/a/b"
        );
    }
}
