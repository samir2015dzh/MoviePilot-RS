//! 站点地址与域名规则（Python `app/foundation/url.py` 的 `split_netloc`、`host_label`，
//! `app/domain/site.py` 的 `extract_domain`，`app/modules/indexer/__init__.py` 的 `get_site_domain`
//! 与 `_SPECIAL_SITE_DOMAINS`，`app/api/dependencies/site.py` 的地址规范化）。
//!
//! 站点键（`site.domain`）一律经 [`site_domain`] 得到：多级域名例外（如 `u2.dmhy.org`）保留完整主机名，
//! 其余按通用层级规则取注册域名。Python 在这里都按字符串切分，不做 WHATWG 规范化，Rust 逐字照搬。

use mp_torrent::pyurl::{Netloc, UrlError, urlsplit_raw};

/// 站点多级域名例外：这些站点以完整主机名作站点键（Python `_SPECIAL_SITE_DOMAINS`）。
pub const SPECIAL_SITE_DOMAINS: [&str; 4] =
    ["u2.dmhy.org", "pt.ecust.pp.ua", "pt.gtkpw.xyz", "pt.gtk.pw"];

/// Python `split_netloc`：返回协议与网络位置；不以 `http` 开头的历史输入整体当作网络位置、协议记 `http`。
///
/// # Errors
///
/// 地址无法切分（Python `urlparse` 的 `ValueError`，如不配对的 IPv6 方括号）。
pub fn split_netloc(url: &str) -> Result<(String, String), UrlError> {
    if url.is_empty() {
        return Ok((String::new(), String::new()));
    }
    if !url.starts_with("http") {
        return Ok(("http".to_owned(), url.to_owned()));
    }
    let split = urlsplit_raw(url)?;
    Ok((
        split.scheme.unwrap_or_default(),
        split.netloc.unwrap_or_default(),
    ))
}

/// Python `site_rules.extract_domain`：按通用层级规则提取域名（不解释多级域名例外）。
/// 网络位置去掉前导点后超过三级时整体返回，否则取最后两级；端口与大小写原样保留。
///
/// # Errors
///
/// 同 [`split_netloc`]。
pub fn extract_domain(url: Option<&str>) -> Result<String, UrlError> {
    let Some(url) = url.filter(|u| !u.is_empty()) else {
        return Ok(String::new());
    };
    let (_, netloc) = split_netloc(url)?;
    let netloc = netloc.trim_start_matches('.');
    if netloc.is_empty() {
        return Ok(String::new());
    }
    let labels: Vec<&str> = netloc.split('.').collect();
    if labels.len() > 3 {
        return Ok(netloc.to_owned());
    }
    Ok(labels[labels.len().saturating_sub(2)..].join("."))
}

/// Python `IndexerModule.get_site_domain`（经 `site_domain` 调用）：站点目录与持久化使用的匹配域名。
///
/// # Errors
///
/// 同 [`split_netloc`]；主机名再次切分失败（Python `urlsplit("//...")` 的 `ValueError`）。
pub fn site_domain(url: Option<&str>) -> Result<String, UrlError> {
    let Some(url) = url.filter(|u| !u.is_empty()) else {
        return Ok(String::new());
    };
    let (_, netloc) = split_netloc(url)?;
    let rest = format!("//{}", netloc.trim_start_matches('.'));
    let hostname = urlsplit_raw(&rest)?
        .netloc
        .and_then(|n| Netloc(&n).hostname())
        .unwrap_or_default();
    for domain in SPECIAL_SITE_DOMAINS {
        if hostname == domain || hostname.ends_with(&format!(".{domain}")) {
            return Ok(domain.to_owned());
        }
    }
    extract_domain(Some(url))
}

/// 站点接口保存地址时的规范化（Python `get_site_mutation_command` 内的 `normalize_url`）：
/// `f"{scheme}://{netloc}/"`。
///
/// # Errors
///
/// 同 [`split_netloc`]。
pub fn normalize_site_url(url: &str) -> Result<String, UrlError> {
    let (scheme, netloc) = split_netloc(url)?;
    Ok(format!("{scheme}://{netloc}/"))
}

/// Python `url_tools.host_label`：网络位置倒数第二级标签（没有点号时为 `None`，对应 Python 的
/// `IndexError`）。
///
/// # Errors
///
/// 同 [`split_netloc`]。
pub fn host_label(url: &str) -> Result<Option<String>, UrlError> {
    if url.is_empty() {
        return Ok(Some(String::new()));
    }
    let (_, netloc) = split_netloc(url)?;
    if netloc.is_empty() {
        return Ok(Some(String::new()));
    }
    let labels: Vec<&str> = netloc.split('.').collect();
    Ok(labels
        .len()
        .checked_sub(2)
        .map(|index| labels[index].to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains() {
        let sd = |u: &str| site_domain(Some(u)).unwrap();
        assert_eq!(sd("https://u2.dmhy.org/"), "u2.dmhy.org");
        assert_eq!(sd("https://www.u2.dmhy.org/"), "u2.dmhy.org");
        assert_eq!(sd("https://pt.example.org/"), "example.org");
        assert_eq!(sd("pt.example.org"), "example.org");
        assert_eq!(sd("https://a.b.c.d.example.org/"), "a.b.c.d.example.org");
        assert_eq!(sd(""), "");
        assert_eq!(sd(".hdsky.me"), "hdsky.me");
        assert_eq!(
            normalize_site_url("https://pt.example.org/index.php").unwrap(),
            "https://pt.example.org/"
        );
        assert_eq!(normalize_site_url("").unwrap(), ":///");
        assert_eq!(
            host_label("https://pt.example.org").unwrap().as_deref(),
            Some("example")
        );
        assert_eq!(host_label("https://localhost").unwrap(), None);
    }
}
