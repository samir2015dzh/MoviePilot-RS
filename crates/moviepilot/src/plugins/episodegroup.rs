//! TMDB 剧集组刮削（工单 #103）。

use std::sync::Arc;
use std::time::Duration;

use mp_library::MediaServerRuntime;
use mp_mediaserver::emby::Emby;
use mp_plugin::Registration;
use mp_plugin_episodegroup::Deps;
use mp_plugin_episodegroup::host::{ChainGroups, HostSettings, MediaServers};
use mp_scrape::LocalScrapeStorage;

use super::Runtimes;

/// 手动刮削时接口最多等这么久，比前端与反向代理常见的时限短。
const REPLY_WITHIN: Duration = Duration::from_secs(10);

pub fn registration(runtimes: &Runtimes<'_>) -> Registration {
    let (state, auth) = (runtimes.state.clone(), Arc::clone(runtimes.auth));
    let storage = move || Arc::new(LocalScrapeStorage::new(state.storage(&auth))) as _;
    let auth = Arc::clone(runtimes.auth);
    let settings = move || {
        let settings = auth.settings();
        HostSettings {
            image_domain: settings.tmdb_image_domain.clone(),
            proxy: mp_http::proxy_from_settings(&settings),
            video_extensions: settings.rmt_mediaext.clone(),
        }
    };
    mp_plugin_episodegroup::registration(Deps {
        groups: Arc::new(ChainGroups(runtimes.chain.clone())),
        servers: Arc::new(Servers(runtimes.mediaserver.clone())),
        storage: Arc::new(storage),
        settings: Arc::new(settings),
        temp_dir: std::env::temp_dir(),
        reply_within: REPLY_WITHIN,
    })
}

/// 设置里启用的 Emby，随配置重载。
struct Servers(MediaServerRuntime);

impl MediaServers for Servers {
    fn instances(&self) -> Vec<(String, Arc<Emby>)> {
        let instances = self.0.module().get_instances().into_iter();
        instances
            .filter_map(|(name, emby)| Some((name?, emby)))
            .collect()
    }
}
