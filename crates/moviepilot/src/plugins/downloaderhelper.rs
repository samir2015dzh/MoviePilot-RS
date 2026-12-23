//! 下载器助手（工单 #102）。

use std::sync::Arc;

use mp_download::DownloaderRuntime;
use mp_downloader::qbittorrent::Qbittorrent;
use mp_downloader::{DownloaderConf, parse_downloader_configs};
use mp_plugin::Registration;
use mp_plugin_downloaderhelper::DELAY;
use mp_plugin_downloaderhelper::host::{Downloaders, ResourceSites};
use mp_runtime::clock::SystemClock;

use super::Runtimes;

pub fn registration(runtimes: &Runtimes<'_>) -> Registration {
    let settings = Arc::clone(runtimes.auth);
    mp_plugin_downloaderhelper::registration(mp_plugin_downloaderhelper::Deps {
        downloaders: Arc::new(Qbittorrents(runtimes.downloader.clone())),
        sites: Arc::new(ResourceSites(
            runtimes
                .resources
                .map(|resources| Arc::new(resources.clone()) as _),
        )),
        system_tags: Arc::new(move || settings.settings().torrent_tag.clone()),
        clock: Arc::new(SystemClock),
        delay: DELAY,
    })
}

/// 已配置的 qBittorrent 下载器。
struct Qbittorrents(DownloaderRuntime);

impl Downloaders for Qbittorrents {
    fn configs(&self) -> Vec<DownloaderConf> {
        let mut configs = parse_downloader_configs(&self.0.downloaders_config());
        configs.retain(|config| config.kind.as_deref() == Some("qbittorrent"));
        configs
    }

    fn instance(&self, name: &str) -> Option<Arc<Qbittorrent>> {
        let instances = self.0.qbittorrent().get_instances().into_iter();
        let mut named = instances.filter(|(known, _)| known.as_deref() == Some(name));
        named.next().map(|(_, client)| client)
    }
}
