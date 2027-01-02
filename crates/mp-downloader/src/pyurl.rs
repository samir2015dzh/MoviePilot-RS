//! qBittorrent 客户端构造基础地址、站点 Cookie 取主机名用的 `urllib.parse` 六元组写法；拆分规则与
//! [`mp_torrent::pyurl`] 共用。

use mp_torrent::pyurl::Netloc;
pub use mp_torrent::pyurl::{UrlError, urljoin};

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

/// `urllib.parse.urlparse(url)`。
pub fn urlparse(url: &str) -> Result<ParseResult, UrlError> {
    let (parts, params) = mp_torrent::pyurl::urlparse(url)?;
    Ok(ParseResult {
        scheme: parts.scheme.unwrap_or_default(),
        netloc: parts.netloc.unwrap_or_default(),
        path: parts.path,
        params,
        query: parts.query.unwrap_or_default(),
        fragment: parts.fragment.unwrap_or_default(),
    })
}

impl ParseResult {
    /// `.hostname`：小写主机名（`%` 之后的区域标识保持原样），空为 `None`。
    #[must_use]
    pub fn hostname(&self) -> Option<String> {
        Netloc(&self.netloc).hostname()
    }

    /// `.port`：无端口为 `None`；非数字或越界时报错（`ValueError`）。
    pub fn port(&self) -> Result<Option<u16>, UrlError> {
        Netloc(&self.netloc).port()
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
            urljoin("http://h:1/qb/", "api/v2/app/version").unwrap(),
            "http://h:1/qb/api/v2/app/version"
        );
        assert_eq!(
            urljoin("http://h:1/?q=1/", "api/v2/a/b").unwrap(),
            "http://h:1/api/v2/a/b"
        );
    }
}
