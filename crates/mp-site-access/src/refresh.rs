//! 签名地址刷新（Python `_refresh_signed_torrent`）：在同一站点按标题重新搜索，只接受同一种子的新地址。

use mp_torrent::resource::{SignedTorrentRefresher, TorrentSource};
use mp_torrent::transport::BoxFuture;
use serde_json::Value;

use crate::module::{SiteAccess, resource_ref};
use crate::protocol::torrent_resource_identity;
use crate::value::{int, truthy};

impl SiteAccess {
    async fn refresh_source(&self, torrent: &mut TorrentSource) -> bool {
        let Some(site_id) = torrent.resource.site.filter(|id| *id != 0) else {
            return false;
        };
        let Some(identity) = torrent_resource_identity(&torrent.resource) else {
            return false;
        };
        if torrent.title.is_empty() {
            return false;
        }
        let sites = match self.sites() {
            Ok(sites) => sites,
            Err(error) => {
                tracing::warn!("{} 刷新临时下载链接失败：{error}", torrent.title);
                return false;
            }
        };
        let indexers = match sites.indexers().await {
            Ok(indexers) => indexers,
            Err(error) => {
                tracing::warn!("{} 刷新临时下载链接失败：{error}", torrent.title);
                return false;
            }
        };
        let Some(site) = indexers
            .iter()
            .find(|item| int(item.get("id")) == Some(site_id))
        else {
            return false;
        };
        let report = self
            .search_torrents(site, Some(&torrent.title), None, None, 0)
            .await;
        for candidate in &report.torrents {
            let resource = resource_ref(candidate);
            let fresh = resource.enclosure.as_deref().is_some_and(|url| {
                Some(url) != torrent.resource.enclosure.as_deref()
                    && (url.starts_with("http://") || url.starts_with("https://"))
            });
            if !fresh || torrent_resource_identity(&resource).as_ref() != Some(&identity) {
                continue;
            }
            let text = |name: &str| {
                candidate
                    .get(name)
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            torrent.resource.enclosure = resource.enclosure;
            torrent.resource.page_url = resource.page_url;
            torrent.site_cookie = text("site_cookie");
            torrent.site_ua = text("site_ua");
            torrent.site_proxy = truthy(candidate.get("site_proxy"));
            tracing::info!("{} 已刷新临时下载链接，重试下载", torrent.title);
            return true;
        }
        false
    }
}

impl SignedTorrentRefresher for SiteAccess {
    fn refresh<'a>(&'a self, torrent: &'a mut TorrentSource) -> BoxFuture<'a, bool> {
        Box::pin(self.refresh_source(torrent))
    }
}
