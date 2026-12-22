//! 种子刷新与缓存服务的组合（工单 #69）：把 [`MediaRecognizer`] 接到 `mp-rss` 的候选识别端口。

use std::sync::Arc;

use mp_auth::service::AuthService;
use mp_meta::{MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_rss::{CacheSettings, CandidateRecognizer, TorrentsChain};
use mp_torrent::transport::BoxFuture;

use crate::AppState;
use crate::recognize::{MediaRecognizer, MetaQuery};

/// 以 [`MediaRecognizer`] 实现的候选识别端口。
struct ApiCandidates(Arc<dyn MediaRecognizer>);

impl CandidateRecognizer for ApiCandidates {
    fn parse_options(&self) -> Arc<ParseOptions> {
        self.0.parse_options()
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        media_source: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let query = MetaQuery {
            media_source: media_source.map(str::to_owned),
            ..MetaQuery::default()
        };
        self.0.recognize_by_meta(meta, query)
    }

    fn recognize_media<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        media_source: &'a str,
        media_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        self.0
            .recognize_media_with_meta(meta, None, media_source, media_id, None)
    }
}

/// 按当前部署配置组合；缓存写锁、站点准入与无效地址记忆全进程共用。
pub(crate) fn compose(state: &AppState, service: &Arc<AuthService>) -> TorrentsChain {
    let settings = service.settings();
    TorrentsChain {
        access: (*state.site_access(service)).clone(),
        runtime: state.rss().clone(),
        cache: mp_torrent::TorrentFileCache::new(settings.temp_path()),
        invalid: crate::download_submit::invalid_torrents().clone(),
        recognizer: Arc::new(ApiCandidates(state.recognizer(service))),
        settings: CacheSettings::from_settings(&settings),
    }
}
