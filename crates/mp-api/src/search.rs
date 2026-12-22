//! 资源搜索在接口层的装配（工单 #74）：把站点访问、识别链、系统配置、分类策略与搜索进度接到 `mp-search`。

use std::sync::{Arc, PoisonError};
use std::time::Duration;

use mp_auth::service::AuthService;
use mp_classify::execution::PolicySource;
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_runtime::progress::ProgressStore;
use mp_search::chain::SettingsSource;
use mp_search::manual::PageSummaries;
use mp_search::ports::{
    Clock, MediaRecognizer as SearchRecognizer, NoPluginResources, PgSearchConfig, PluginResources,
    SearchSites, StopFlag, SystemClock,
};
use mp_search::service::{SearchIds, random_search_id};
use mp_search::{SearchChain, SearchDeps, SearchService, SearchSettings, SearchState};
use mp_torrent::TorrentFileCache;
use mp_torrent::helper::{Sleeper, TokioSleeper};

use crate::AppState;
use crate::recognize::{BoxFuture, MediaRecognizer, MetaQuery};
use crate::response::ApiError;

/// 搜索进度的键（Python `ProgressKey.Search`）。
const PROGRESS_KEY: &str = "search";

/// 事件流的时间参数。
#[derive(Debug, Clone, Copy)]
pub struct StreamTiming {
    /// 新增资源的合并窗口。
    pub flush: Duration,
    /// 没有事件时的心跳间隔。
    pub heartbeat: Duration,
}

impl Default for StreamTiming {
    fn default() -> Self {
        Self {
            flush: Duration::from_secs(1),
            heartbeat: Duration::from_secs(15),
        }
    }
}

/// 搜索接口的可替换依赖与跨请求状态。
#[derive(Clone)]
pub struct SearchRuntime {
    /// 站点目录与单页搜索；`None` 时使用站点访问服务。
    pub sites: Option<Arc<dyn SearchSites>>,
    /// 插件资源源；插件系统接入前没有来源。
    pub plugins: Arc<dyn PluginResources>,
    /// 搜索配置；`None` 时取自部署配置。
    pub settings: Option<SettingsSource>,
    /// 换词等待。
    pub sleeper: Arc<dyn Sleeper>,
    /// 时钟。
    pub clock: Arc<dyn Clock>,
    /// 生成手动分页的搜索编号。
    pub ids: SearchIds,
    /// 手动分页的页摘要。
    pub pages: PageSummaries,
    /// 停止标志；服务关闭时置位，在途搜索随即结束。
    pub stop: StopFlag,
    /// 事件流的时间参数。
    pub timing: StreamTiming,
}

impl std::fmt::Debug for SearchRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchRuntime")
            .field("timing", &self.timing)
            .finish_non_exhaustive()
    }
}

impl Default for SearchRuntime {
    fn default() -> Self {
        Self {
            sites: None,
            plugins: Arc::new(NoPluginResources),
            settings: None,
            sleeper: Arc::new(TokioSleeper),
            clock: Arc::new(SystemClock(jiff::tz::TimeZone::system())),
            ids: Arc::new(random_search_id),
            pages: PageSummaries::default(),
            stop: StopFlag::default(),
            timing: StreamTiming::default(),
        }
    }
}

/// 以接口层识别服务实现的搜索识别端口。
struct ApiRecognizer(Arc<dyn MediaRecognizer>);

impl SearchRecognizer for ApiRecognizer {
    fn parse_options(&self) -> Arc<ParseOptions> {
        self.0.parse_options()
    }

    fn recognize_media(
        &self,
        mtype: Option<MediaType>,
        identity: Option<(String, String)>,
    ) -> BoxFuture<'_, Result<Option<MediaInfo>, String>> {
        Box::pin(async move {
            // 没有身份时识别链无从查询，结果同样为空。
            let Some((source, id)) = identity else {
                return Ok(None);
            };
            self.0.recognize_media(mtype, &source, &id, None).await
        })
    }

    fn supplement<'a>(
        &'a self,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        self.0.supplement_media_info(media)
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        self.0.recognize_by_meta(meta, MetaQuery::default())
    }
}

impl AppState {
    /// 注入搜索接口的依赖（只生效一次）。
    pub fn set_search(&self, runtime: SearchRuntime) {
        let _ = self.search.set(runtime);
    }

    /// 搜索接口的依赖；未注入时使用站点访问服务与系统时钟。
    #[must_use]
    pub fn search_runtime(&self) -> SearchRuntime {
        self.search.get_or_init(SearchRuntime::default).clone()
    }

    /// 搜索链，按当前部署配置组合，供资源搜索与订阅搜索使用；停止标志全进程共用。
    ///
    /// # Errors
    ///
    /// 分类运行时不可用。
    pub async fn search_chain(&self, service: &Arc<AuthService>) -> Result<SearchChain, ApiError> {
        let runtime = self.search_runtime();
        let sites = runtime
            .sites
            .clone()
            .unwrap_or_else(|| self.site_access(service));
        let progress = self
            .scheduler()
            .map_or_else(ProgressStore::new, |s| s.progress_store().clone());
        let deployed = Arc::clone(service.settings_handle());
        let settings = runtime.settings.unwrap_or_else(|| {
            Arc::new(move || {
                SearchSettings::from_settings(
                    &deployed.read().unwrap_or_else(PoisonError::into_inner),
                )
            })
        });
        let policy: Arc<dyn PolicySource> = self.classification(service).await?.runtime.clone();
        let deps = SearchDeps {
            policy: Some(policy),
            plugins: runtime.plugins,
            sleeper: runtime.sleeper,
            clock: runtime.clock,
            stop: runtime.stop,
            ..SearchDeps::new(
                sites,
                Arc::new(ApiRecognizer(self.recognizer(service))),
                Arc::new(PgSearchConfig(service.pool().clone())),
                Arc::new(progress.helper(PROGRESS_KEY)),
                settings,
            )
        };
        Ok(SearchChain::new(deps))
    }

    /// 资源搜索，按当前部署配置组合；页摘要全进程共用。
    ///
    /// # Errors
    ///
    /// 分类运行时不可用。
    pub async fn search_service(
        &self,
        service: &Arc<AuthService>,
    ) -> Result<SearchService, ApiError> {
        let chain = self.search_chain(service).await?;
        let runtime = self.search_runtime();
        let state = SearchState::new(TorrentFileCache::new(service.settings().temp_path()));
        Ok(SearchService::new(chain, state, runtime.pages).with_ids(runtime.ids))
    }
}
