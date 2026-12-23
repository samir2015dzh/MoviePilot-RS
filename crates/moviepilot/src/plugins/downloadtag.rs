//! 下载任务分类与标签（工单 #99）。

use std::sync::Arc;

use mp_download::DownloaderRuntime;
use mp_downloader::parse_downloader_configs;
use mp_downloader::qbittorrent::Qbittorrent;
use mp_plugin::Registration;
use mp_plugin_downloadtag::host::{ChainMedia, Downloaders, HostSettings, ResourceSites};

use super::Runtimes;

pub fn registration(runtimes: &Runtimes<'_>) -> Registration {
    let settings = Arc::clone(runtimes.auth);
    mp_plugin_downloadtag::registration(mp_plugin_downloadtag::Deps {
        pool: runtimes.auth.pool().clone(),
        downloaders: Arc::new(Qbittorrents(runtimes.downloader.clone())),
        sites: Arc::new(ResourceSites(
            runtimes
                .resources
                .map(|resources| Arc::new(resources.clone()) as _),
        )),
        media: Arc::new(ChainMedia(runtimes.chain.clone())),
        settings: Arc::new(move || {
            let settings = settings.settings();
            HostSettings {
                anime_genres: settings.anime_genreids.clone(),
                torrent_tag: settings.torrent_tag.clone(),
            }
        }),
    })
}

/// 已配置的 qBittorrent 下载器。
struct Qbittorrents(DownloaderRuntime);

impl Downloaders for Qbittorrents {
    fn names(&self) -> Vec<String> {
        parse_downloader_configs(&self.0.downloaders_config())
            .into_iter()
            .filter(|config| config.is_enabled() && config.kind.as_deref() == Some("qbittorrent"))
            .filter_map(|config| config.name)
            .collect()
    }

    fn instances(&self) -> Vec<(String, Arc<Qbittorrent>)> {
        let instances = self.0.qbittorrent().get_instances().into_iter();
        instances
            .filter_map(|(name, client)| Some((name?, client)))
            .collect()
    }
}
