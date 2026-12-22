//! 媒体查询接口的依赖（工单 #77、#89）：来源查询、TMDB 共享关系与订阅身份投影。

use std::sync::{Arc, PoisonError, RwLock};

use mp_config::Settings;
use mp_media::douban::DoubanModule;
use mp_media::fanart::FanartClient;
use mp_meta::{MediaType, ParseOptions};
use mp_recognize::mapping::lookup::MediaMappingLookup;
use mp_recognize::{
    ChainFlavor, IdentityConverter, MediaInfo, MediaMappingPort, PersonGroup, RecognitionChain,
    RecognizeRequest, SearchSources,
};
use mp_scrape::{MetadataModules, ScrapeRecognizer, ScrapeSettings, TmdbApiSource, TmdbScraper};
use mp_subscribe::lookup::{IdentityProjector, ProjectedIdentity};
use mp_subscribe::model::SubscriptionIdentity;
use serde_json::{Map, Value};

use crate::AppState;
use crate::recognize::BoxFuture;
use crate::response::ApiError;

/// 媒体来源查询。
pub trait MediaCatalog: Send + Sync + std::fmt::Debug {
    /// `MediaChain.async_search`：按标题搜索影视；搜索词里的季集数字无法换算时出错。
    fn search_medias<'a>(
        &'a self,
        title: &'a str,
        sources: SearchSources<'a>,
    ) -> BoxFuture<'a, Result<Vec<MediaInfo>, String>>;

    /// `MediaChain.async_search_persons`：按来源分组的人物。
    fn search_persons<'a>(
        &'a self,
        name: &'a str,
        sources: SearchSources<'a>,
    ) -> BoxFuture<'a, Vec<PersonGroup>>;

    /// `MediaChain.async_search_collections`。
    fn search_collections<'a>(
        &'a self,
        name: &'a str,
        sources: SearchSources<'a>,
    ) -> BoxFuture<'a, Vec<MediaInfo>>;

    /// `TmdbChain.async_tmdb_seasons` 的原始季信息。
    fn tmdb_seasons(&self, tmdb_id: i64) -> BoxFuture<'_, Vec<Map<String, Value>>>;

    /// `TmdbChain.async_tmdb_group_seasons` 的原始分组。
    fn tmdb_group_seasons<'a>(&'a self, group_id: &'a str) -> BoxFuture<'a, Vec<Value>>;

    /// `MediaChain.async_recognize_media`：按来源与编号读取详情；`cache` 为假时不复用识别缓存。
    fn recognize<'a>(
        &'a self,
        media_source: &'a str,
        media_id: &'a str,
        mtype: MediaType,
        cache: bool,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>>;

    /// `MediaChain.async_obtain_images`：补全图片。
    fn obtain_images<'a>(&'a self, media: &'a mut MediaInfo) -> BoxFuture<'a, ()>;

    /// 识别链：按来源编号查资料与管理 TMDB 识别缓存用；默认没有。
    fn chain(&self) -> Option<Arc<RecognitionChain>> {
        None
    }

    /// 刮削用的数据源，与识别链同一份配置；默认不支持刮削。
    fn scrape_sources(&self) -> Option<ScrapeSources> {
        None
    }
}

/// 刮削用的数据源。
#[derive(Clone)]
pub struct ScrapeSources {
    /// 元数据与图片模块
    pub modules: MetadataModules,
    /// 单集识别
    pub recognizer: Arc<dyn ScrapeRecognizer>,
    /// 元数据解析选项
    pub parse_options: Arc<ParseOptions>,
}

/// 基于识别链与刮削图片模块的实现。
#[derive(Debug)]
pub struct ChainCatalog {
    chain: Arc<RecognitionChain>,
    images: MetadataModules,
    settings: ScrapeSettings,
}

impl ChainCatalog {
    /// 与识别服务共用同一条识别链，识别缓存才能互相复用。
    #[must_use]
    pub fn new(
        chain: Arc<RecognitionChain>,
        images: MetadataModules,
        settings: ScrapeSettings,
    ) -> Self {
        Self {
            chain,
            images,
            settings,
        }
    }

    /// 按部署配置装配图片模块，与识别链的配置时机一致；配置变更后随识别链一起重建。
    #[must_use]
    pub fn from_settings(chain: Arc<RecognitionChain>, settings: &Arc<Settings>) -> Self {
        let douban_enabled = chain.douban().is_some();
        let images = MetadataModules {
            fanart: Some(Arc::new(FanartClient::from_settings(settings))),
            tmdb: chain.tmdb().is_some().then(|| {
                TmdbScraper::new(Arc::new(TmdbApiSource::from_settings(Arc::clone(settings))))
            }),
            douban: douban_enabled
                .then(|| Arc::new(DoubanModule::from_settings(settings)) as Arc<_>),
            douban_enabled,
        };
        Self::new(chain, images, ScrapeSettings::from_settings(settings))
    }
}

impl MediaCatalog for ChainCatalog {
    fn search_medias<'a>(
        &'a self,
        title: &'a str,
        sources: SearchSources<'a>,
    ) -> BoxFuture<'a, Result<Vec<MediaInfo>, String>> {
        Box::pin(async move {
            self.chain
                .search_medias(title, sources)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn search_persons<'a>(
        &'a self,
        name: &'a str,
        sources: SearchSources<'a>,
    ) -> BoxFuture<'a, Vec<PersonGroup>> {
        Box::pin(self.chain.search_persons(name, sources))
    }

    fn search_collections<'a>(
        &'a self,
        name: &'a str,
        sources: SearchSources<'a>,
    ) -> BoxFuture<'a, Vec<MediaInfo>> {
        Box::pin(self.chain.search_collections(name, sources))
    }

    fn tmdb_seasons(&self, tmdb_id: i64) -> BoxFuture<'_, Vec<Map<String, Value>>> {
        Box::pin(self.chain.tmdb_seasons(tmdb_id))
    }

    fn tmdb_group_seasons<'a>(&'a self, group_id: &'a str) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(self.chain.tmdb_group_seasons(group_id))
    }

    fn recognize<'a>(
        &'a self,
        media_source: &'a str,
        media_id: &'a str,
        mtype: MediaType,
        cache: bool,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move {
            let request = RecognizeRequest {
                mtype: Some(mtype),
                media_source: Some(media_source),
                media_id: Some(media_id),
                cache,
                flavor: ChainFlavor::Media,
                ..RecognizeRequest::default()
            };
            self.chain
                .recognize_media(None, request)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn obtain_images<'a>(&'a self, media: &'a mut MediaInfo) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.images.obtain_images(&self.settings, media).await;
        })
    }

    fn chain(&self) -> Option<Arc<RecognitionChain>> {
        Some(Arc::clone(&self.chain))
    }

    fn scrape_sources(&self) -> Option<ScrapeSources> {
        Some(ScrapeSources {
            modules: self.images.clone(),
            recognizer: Arc::clone(&self.chain) as _,
            parse_options: Arc::clone(self.chain.parse_options()),
        })
    }
}

/// 以媒体身份转换实现的订阅身份投影。
#[derive(Debug, Clone)]
pub struct ConverterProjector(pub IdentityConverter);

impl IdentityProjector for ConverterProjector {
    fn project<'a>(
        &'a self,
        identity: &'a SubscriptionIdentity,
    ) -> mp_subscribe::lookup::BoxFuture<'a, Result<Option<ProjectedIdentity>, String>> {
        Box::pin(async move {
            let kind = identity.media_type.as_deref().and_then(MediaType::from_zh);
            let info = self
                .0
                .convert_to_tmdb(
                    &identity.media_source,
                    &identity.media_id,
                    kind,
                    identity.season,
                )
                .await;
            Ok(info.and_then(|info| {
                Some(ProjectedIdentity {
                    media_id: match info.get("id")? {
                        Value::String(id) => id.clone(),
                        id => id.to_string(),
                    },
                    season: info.get("season").and_then(Value::as_i64),
                })
            }))
        })
    }
}

/// 共享关系客户端每次调用读取的配置来源（对应 Python 每次调用读取运行配置）。
#[must_use]
pub fn mapping_config(
    settings: Arc<RwLock<Settings>>,
) -> mp_recognize::mapping::client::ConfigSource {
    Arc::new(move || {
        mp_recognize::mapping::client::MappingConfig::from_settings(
            &settings.read().unwrap_or_else(PoisonError::into_inner),
        )
    })
}

fn catalog_unavailable() -> ApiError {
    ApiError::new(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "媒体查询服务尚未启动",
    )
}

impl AppState {
    /// 注入媒体来源查询（只生效一次）。
    pub fn set_media_catalog(&self, catalog: Arc<dyn MediaCatalog>) {
        self.media_catalog.set(catalog);
    }

    /// 换成按新配置装配的媒体来源查询；进行中的查询仍用旧的。
    pub fn replace_media_catalog(&self, catalog: Arc<dyn MediaCatalog>) {
        self.media_catalog.replace(catalog);
    }

    /// 媒体来源查询；未注入时为 503，不自行装配会访问外网的实现。
    pub fn media_catalog(&self) -> Result<Arc<dyn MediaCatalog>, ApiError> {
        self.media_catalog.get().ok_or_else(catalog_unavailable)
    }

    /// 媒体来源查询当前使用的识别链（配置变更后换成新的，每次请求重新取）；没有时为 503。
    pub(crate) fn media_chain(&self) -> Result<Arc<RecognitionChain>, ApiError> {
        self.media_catalog()?
            .chain()
            .ok_or_else(catalog_unavailable)
    }

    /// 注入 TMDB 共享关系端口（只生效一次）。
    pub fn set_media_mapping(&self, port: Arc<dyn MediaMappingPort>) {
        self.media_mapping.set(port);
    }

    /// TMDB 共享关系端口；未注入时视为没有已知关系。
    #[must_use]
    pub fn media_mapping(&self) -> Option<Arc<dyn MediaMappingPort>> {
        self.media_mapping.get()
    }

    /// 注入 TMDB 关系的按需查找服务（只生效一次）。
    pub fn set_media_mapping_lookup(&self, lookup: Arc<MediaMappingLookup>) {
        self.media_mapping_lookup.set(lookup);
    }

    /// TMDB 关系的按需查找服务。
    #[must_use]
    pub fn media_mapping_lookup(&self) -> Option<Arc<MediaMappingLookup>> {
        self.media_mapping_lookup.get()
    }
}
