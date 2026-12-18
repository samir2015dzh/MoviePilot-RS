//! 资源身份与下载地址判定（`app/domain/torrent.py` 的 `resource_identity`、`is_expiring_download_url`）。

use crate::pyurl;

/// 资源候选中参与身份判定的字段（`TorrentInfo` 的子集）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceRef {
    /// 站点 ID
    pub site: Option<i64>,
    /// 站点名称
    pub site_name: Option<String>,
    /// 显式种子 ID（Python `TorrentInfo` 没有该字段，只有适配器扩展对象会带）
    pub torrent_id: Option<String>,
    /// 显式种子哈希（同上）
    pub info_hash: Option<String>,
    /// 详情页地址
    pub page_url: Option<String>,
    /// 下载地址
    pub enclosure: Option<String>,
}

impl ResourceRef {
    /// `str(torrent.site or torrent.site_name or "")`。
    #[must_use]
    pub fn site_label(&self) -> String {
        match self.site {
            Some(site) if site != 0 => site.to_string(),
            _ => self
                .site_name
                .clone()
                .filter(|name| !name.is_empty())
                .unwrap_or_default(),
        }
    }
}

fn is_http(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// `resource_identity`：按显式字段和公开查询参数匹配资源。
#[must_use]
pub fn resource_identity(torrent: &ResourceRef) -> Option<(String, String)> {
    let site = torrent.site_label();
    for (value, prefix) in [(&torrent.torrent_id, "id"), (&torrent.info_hash, "hash")] {
        if let Some(value) = value.as_deref().filter(|v| !v.is_empty())
            && !site.is_empty()
        {
            return Some((site, format!("{prefix}={value}")));
        }
    }
    for url in [&torrent.page_url, &torrent.enclosure] {
        let Some(url) = url.as_deref().filter(|u| is_http(u)) else {
            continue;
        };
        let Ok(parts) = pyurl::urlsplit_raw(url) else {
            continue;
        };
        let query = parts.query.unwrap_or_default();
        // Gazelle 详情页的 id 是分组 ID，torrentid 才对应可下载的具体资源。
        for name in ["torrentid", "torrent_id", "tid", "id", "hash"] {
            let values = pyurl::query_values(&query, name);
            if values.len() == 1 {
                let prefix = if name == "hash" { "hash" } else { "id" };
                let label = if site.is_empty() {
                    parts.netloc.clone().unwrap_or_default()
                } else {
                    site
                };
                return Some((label, format!("{prefix}={}", values[0])));
            }
        }
    }
    None
}

/// `is_expiring_download_url`：查询参数带完整的时间戳（`t`）与签名（`sign`）。
#[must_use]
pub fn is_expiring_download_url(url: Option<&str>) -> bool {
    let Some(url) = url.filter(|u| is_http(u)) else {
        return false;
    };
    let Ok(parts) = pyurl::urlsplit_raw(url) else {
        return false;
    };
    let query = parts.query.unwrap_or_default();
    !pyurl::query_values(&query, "t").is_empty() && !pyurl::query_values(&query, "sign").is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_from_query() {
        let r = ResourceRef {
            site: Some(3),
            page_url: Some("https://pt.example/details.php?id=12&torrentid=34".into()),
            ..ResourceRef::default()
        };
        assert_eq!(resource_identity(&r), Some(("3".into(), "id=34".into())));
        let r = ResourceRef {
            enclosure: Some("https://pt.example/dl?hash=ab".into()),
            ..ResourceRef::default()
        };
        assert_eq!(
            resource_identity(&r),
            Some(("pt.example".into(), "hash=ab".into()))
        );
        assert!(is_expiring_download_url(Some("https://a/dl?t=1&sign=x")));
        assert!(!is_expiring_download_url(Some("https://a/dl?t=1&sign=")));
    }
}
