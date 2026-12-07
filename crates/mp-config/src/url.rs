//! 推导属性用到的 `urllib.parse` 子集：`urlsplit` 的网络位置拆分与 `quote`/`quote_plus`。

use std::fmt::Write as _;
use std::net::Ipv6Addr;

/// `urlsplit` 的结果中用到的部分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SplitUrl {
    pub scheme: String,
    pub netloc: String,
}

/// 无法拆分（IPv6 方括号不配对或内容非法）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InvalidUrl;

/// Python 3.14 `urllib.parse.urlsplit` 中 scheme 与 netloc 的拆分。
pub(crate) fn split(url: &str) -> Result<SplitUrl, InvalidUrl> {
    let url: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = url.as_str();
    let mut scheme = String::new();
    if let Some(i) = rest.find(':')
        && i > 0
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest[..i]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        scheme = rest[..i].to_ascii_lowercase();
        rest = &rest[i + 1..];
    }
    let mut netloc = String::new();
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        after[..end].clone_into(&mut netloc);
        let open = netloc.contains('[');
        let close = netloc.contains(']');
        if open != close {
            return Err(InvalidUrl);
        }
        if open {
            check_bracketed_netloc(&netloc)?;
        }
    }
    Ok(SplitUrl { scheme, netloc })
}

fn check_bracketed_netloc(netloc: &str) -> Result<(), InvalidUrl> {
    let host_and_port = netloc.rsplit_once('@').map_or(netloc, |(_, h)| h);
    let Some((before, bracketed)) = host_and_port.split_once('[') else {
        return Ok(());
    };
    if !before.is_empty() {
        return Err(InvalidUrl);
    }
    let (hostname, port) = bracketed.split_once(']').unwrap_or((bracketed, ""));
    if !port.is_empty() && !port.starts_with(':') {
        return Err(InvalidUrl);
    }
    let valid = if let Some(future) = hostname.strip_prefix('v') {
        future.split_once('.').is_some_and(|(hex, rest)| {
            !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) && !rest.is_empty()
        })
    } else {
        hostname
            .split('%')
            .next()
            .unwrap_or("")
            .parse::<Ipv6Addr>()
            .is_ok()
    };
    if valid { Ok(()) } else { Err(InvalidUrl) }
}

impl SplitUrl {
    fn host_info(&self) -> (&str, Option<&str>) {
        let host_info = self
            .netloc
            .rsplit_once('@')
            .map_or(self.netloc.as_str(), |(_, h)| h);
        let (hostname, port) = if let Some((_, bracketed)) = host_info.split_once('[') {
            let (hostname, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            (hostname, after.split_once(':').map_or("", |(_, p)| p))
        } else {
            host_info.split_once(':').unwrap_or((host_info, ""))
        };
        (hostname, (!port.is_empty()).then_some(port))
    }

    /// 小写主机名（区域标识保持原样），为空时 `None`。
    pub(crate) fn hostname(&self) -> Option<String> {
        let (hostname, _) = self.host_info();
        if hostname.is_empty() {
            return None;
        }
        Some(match hostname.split_once('%') {
            Some((host, zone)) => format!("{}%{zone}", host.to_lowercase()),
            None => hostname.to_lowercase(),
        })
    }

    /// 端口；不是纯数字或超出 0–65535 时报错。
    pub(crate) fn port(&self) -> Result<Option<u32>, InvalidUrl> {
        let (_, port) = self.host_info();
        let Some(port) = port else { return Ok(None) };
        if !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(InvalidUrl);
        }
        match port.parse::<u32>() {
            Ok(p) if p <= 65535 => Ok(Some(p)),
            _ => Err(InvalidUrl),
        }
    }

    fn userinfo(&self) -> Option<&str> {
        self.netloc.rsplit_once('@').map(|(userinfo, _)| userinfo)
    }

    pub(crate) fn username(&self) -> Option<&str> {
        self.userinfo()
            .map(|u| u.split_once(':').map_or(u, |(name, _)| name))
    }

    pub(crate) fn password(&self) -> Option<&str> {
        self.userinfo()
            .and_then(|u| u.split_once(':').map(|(_, pw)| pw))
    }
}

/// `urllib.parse.quote(value, safe="")`；`plus` 为真时等同 `quote_plus`（空格编码为 `+`）。
pub(crate) fn quote(value: &str, plus: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~') {
            out.push(char::from(b));
        } else if plus && b == b' ' {
            out.push('+');
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_matches_python() {
        let parts = split(" http://u:p@Proxy.Local:7890/x ").unwrap();
        assert_eq!(parts.scheme, "http");
        assert_eq!(parts.hostname().as_deref(), Some("proxy.local"));
        assert_eq!(parts.port(), Ok(Some(7890)));
        assert_eq!(parts.username(), Some("u"));
        assert_eq!(parts.password(), Some("p"));
        let parts = split("localhost:7890").unwrap();
        assert_eq!(parts.scheme, "localhost");
        assert_eq!(parts.hostname(), None);
        assert!(split("http://[::1").is_err());
        assert!(split("http://[zz]").is_err());
        assert_eq!(split("http://h:99999").unwrap().port(), Err(InvalidUrl));
        assert_eq!(split("1.2.3.4:80").unwrap().scheme, "");
    }

    #[test]
    fn quote_matches_python() {
        assert_eq!(quote("p@ss:/w~d", false), "p%40ss%3A%2Fw~d");
        assert_eq!(quote("/tmp/pg sock", true), "%2Ftmp%2Fpg+sock");
        assert_eq!(quote("中", false), "%E4%B8%AD");
    }
}
