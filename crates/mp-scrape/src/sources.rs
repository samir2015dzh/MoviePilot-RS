//! 刮削数据源与模块分派（Python TMDB、豆瓣、Fanart 模块的 `metadata_nfo`/`metadata_img`/`obtain_images`，
//! 以及 `TmdbScraper` 中需要查询 TMDB 的部分）。
//!
//! 模块按优先级 Fanart(0)、TMDB(1)、豆瓣(2) 排列：
//! - `metadata_nfo` 取第一个非空结果（Fanart 不生成 NFO）；TMDB 与豆瓣只在刮削数据源
//!   （`mediainfo.scrape_source or SCRAP_SOURCE`）是自己时生成。
//! - `obtain_images` 依次接力回填同一份媒体信息。
//! - 刮削链的图片合并规则见 [`MetadataModules::metadata_img`]。
//!
//! 模块抛出的异常（这里是 [`PyError`]）只记日志并继续下一个模块，与 Python 分派器一致。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use indexmap::IndexMap;
use mp_media::TmdbApi;
use mp_media::artwork::CandidateFilter;
use mp_media::douban::DoubanModule;
use mp_media::text::{py_str, truthy};
use mp_media::{FanartClient, FanartMedia};
use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use serde_json::{Map, Value};

use crate::error::PyError;
use crate::nfo::{self, TmdbNfo, episode_detail, tmdb_image_url};
use crate::pyval::present;
use crate::settings::ScrapeSettings;
use crate::storage::BoxFuture;

/// 内置媒体来源（`MediaSource` 枚举值）；其他来源（插件）的图片清单优先取第一个模块的结果。
pub const BUILTIN_SOURCES: &[&str] =
    &["themoviedb", "douban", "bangumi", "anilist", "imdb", "tvdb"];

/// 图片清单：文件名 → 下载地址（保持插入顺序）。
pub type ImageMap = IndexMap<String, String>;

/// TMDB 查询端口；`language` 为客户端语言（`None` 时客户端使用 `TMDB_LOCALE`）。标识按原值传入
/// （Python 不做类型转换）。
pub trait TmdbSource: Send + Sync {
    /// `get_tv_season_detail(tmdbid, season)`（失败为空对象）。
    fn tv_season_detail<'a>(
        &'a self,
        language: Option<&'a str>,
        tmdbid: &'a Value,
        season: i64,
    ) -> BoxFuture<'a, Map<String, Value>>;

    /// `get_tv_group_detail(group_id, season)`（找不到为空对象）。
    fn tv_group_detail<'a>(
        &'a self,
        language: Option<&'a str>,
        group_id: &'a str,
        season: i64,
    ) -> BoxFuture<'a, Map<String, Value>>;

    /// `get_movie_images` / `get_tv_images`（失败为空对象）。
    fn images<'a>(
        &'a self,
        language: Option<&'a str>,
        movie: bool,
        tmdbid: &'a Value,
        original_language: Option<&'a str>,
    ) -> BoxFuture<'a, Map<String, Value>>;

    /// `get_info(mtype, tmdbid)`。
    fn info<'a>(
        &'a self,
        language: Option<&'a str>,
        mtype: Option<MediaType>,
        tmdbid: &'a Value,
    ) -> BoxFuture<'a, Option<Map<String, Value>>>;
}

/// 豆瓣剧照端口（`movie_photos`/`tv_photos`）。
pub trait DoubanPhotos: Send + Sync {
    /// 电影或剧集的剧照列表响应。
    fn photos<'a>(&'a self, movie: bool, douban_id: &'a str) -> BoxFuture<'a, Option<Value>>;
}

/// Fanart 端口。
pub trait FanartSource: Send + Sync {
    /// `metadata_img`：媒体或指定季的图片清单，媒体级的海报与背景图先按 `filter` 筛选；`episode` 非空时为 `None`。
    fn metadata_img<'a>(
        &'a self,
        media: &'a MediaInfo,
        season: Option<i64>,
        episode: Option<i64>,
        filter: CandidateFilter,
    ) -> BoxFuture<'a, Option<ImageMap>>;

    /// `obtain_images`：回填缺失的海报、背景图与标志；没有图片时为 `false`（Python 返回 `None`）。
    fn obtain_images<'a>(&'a self, media: &'a mut MediaInfo) -> BoxFuture<'a, bool>;
}

/// 按语言创建 TMDB 客户端的工厂。
pub type TmdbApiFactory = Box<dyn Fn(Option<&str>) -> TmdbApi + Send + Sync>;

/// 按语言缓存客户端的 TMDB 查询实现（Python 每个语言新建 `TmdbApi`，响应缓存全进程共享）。
pub struct TmdbApiSource {
    factory: TmdbApiFactory,
    clients: Mutex<HashMap<Option<String>, TmdbApi>>,
}

impl std::fmt::Debug for TmdbApiSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmdbApiSource").finish_non_exhaustive()
    }
}

impl TmdbApiSource {
    /// 由“语言 → 客户端”工厂创建。
    #[must_use]
    pub fn new(factory: impl Fn(Option<&str>) -> TmdbApi + Send + Sync + 'static) -> Self {
        Self {
            factory: Box::new(factory),
            clients: Mutex::new(HashMap::new()),
        }
    }

    /// 按部署配置创建（`TmdbApi::from_settings(settings, language)`）。
    #[must_use]
    pub fn from_settings(settings: Arc<mp_config::Settings>) -> Self {
        Self::new(move |language| TmdbApi::from_settings(&settings, language))
    }

    fn client(&self, language: Option<&str>) -> TmdbApi {
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        clients
            .entry(language.map(str::to_owned))
            .or_insert_with(|| (self.factory)(language))
            .clone()
    }
}

/// TMDB 标识转整数（数字或十进制字符串）。
fn tmdb_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(text) => mp_media::text::parse_py_int(text),
        _ => None,
    }
}

impl TmdbSource for TmdbApiSource {
    fn tv_season_detail<'a>(
        &'a self,
        language: Option<&'a str>,
        tmdbid: &'a Value,
        season: i64,
    ) -> BoxFuture<'a, Map<String, Value>> {
        Box::pin(async move {
            let Some(id) = tmdb_int(tmdbid) else {
                return Map::new();
            };
            self.client(language).get_tv_season_detail(id, season).await
        })
    }

    fn tv_group_detail<'a>(
        &'a self,
        language: Option<&'a str>,
        group_id: &'a str,
        season: i64,
    ) -> BoxFuture<'a, Map<String, Value>> {
        Box::pin(async move {
            self.client(language)
                .get_tv_group_detail(group_id, season)
                .await
        })
    }

    fn images<'a>(
        &'a self,
        language: Option<&'a str>,
        movie: bool,
        tmdbid: &'a Value,
        original_language: Option<&'a str>,
    ) -> BoxFuture<'a, Map<String, Value>> {
        Box::pin(async move {
            let Some(id) = tmdb_int(tmdbid) else {
                return Map::new();
            };
            let client = self.client(language);
            if movie {
                client.get_movie_images(id, original_language).await
            } else {
                client.get_tv_images(id, original_language).await
            }
        })
    }

    fn info<'a>(
        &'a self,
        language: Option<&'a str>,
        mtype: Option<MediaType>,
        tmdbid: &'a Value,
    ) -> BoxFuture<'a, Option<Map<String, Value>>> {
        Box::pin(async move {
            let id = tmdb_int(tmdbid)?;
            self.client(language)
                .get_info(mtype, id, false)
                .await
                .ok()
                .flatten()
        })
    }
}

impl DoubanPhotos for DoubanModule {
    fn photos<'a>(&'a self, movie: bool, douban_id: &'a str) -> BoxFuture<'a, Option<Value>> {
        Box::pin(async move {
            let page = mp_media::douban::api::Page::default();
            let result = if movie {
                self.api().movie_photos(douban_id, &page).await
            } else {
                self.api().tv_photos(douban_id, &page).await
            };
            result.unwrap_or_else(|err| {
                tracing::error!("获取豆瓣剧照失败：{err}");
                None
            })
        })
    }
}

/// 字符串字段。
fn text_field(media: &MediaInfo, name: &str) -> Option<String> {
    present(media.get(name))
        .filter(|v| truthy(Some(v)))
        .map(py_str)
}

/// 整数标识字段。
fn int_field(media: &MediaInfo, name: &str) -> Option<i64> {
    present(media.get(name)).and_then(tmdb_int)
}

/// `MediaInfo` → Fanart 查询字段。
#[must_use]
pub fn fanart_media(media: &MediaInfo) -> FanartMedia {
    FanartMedia {
        media_type: media.media_type(),
        title: text_field(media, "title"),
        year: text_field(media, "year"),
        tmdb_id: int_field(media, "tmdb_id"),
        tvdb_id: int_field(media, "tvdb_id"),
        poster_path: text_field(media, "poster_path"),
        backdrop_path: text_field(media, "backdrop_path"),
        logo_path: text_field(media, "logo_path"),
        logo_language: text_field(media, "logo_language"),
    }
}

impl FanartSource for FanartClient {
    fn metadata_img<'a>(
        &'a self,
        media: &'a MediaInfo,
        season: Option<i64>,
        episode: Option<i64>,
        filter: CandidateFilter,
    ) -> BoxFuture<'a, Option<ImageMap>> {
        Box::pin(async move {
            let query = fanart_media(media);
            FanartClient::metadata_img(self, &query, season, episode, filter).await
        })
    }

    fn obtain_images<'a>(&'a self, media: &'a mut MediaInfo) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let mut query = fanart_media(media);
            if !FanartClient::obtain_images(self, &mut query).await {
                return false;
            }
            for (name, value) in [
                ("poster_path", &query.poster_path),
                ("backdrop_path", &query.backdrop_path),
                ("logo_path", &query.logo_path),
                ("logo_language", &query.logo_language),
            ] {
                if let Some(value) = value
                    && text_field(media, name).as_deref() != Some(value.as_str())
                {
                    media.set(name, Value::String(value.clone()));
                }
            }
            true
        })
    }
}

// ----------------------------------------------------------------------------------- TMDB 刮削

/// `TmdbScraper`：TMDB NFO 与图片清单（季、集详情从 TMDB 查询）。
#[derive(Clone)]
pub struct TmdbScraper {
    source: Arc<dyn TmdbSource>,
}

impl std::fmt::Debug for TmdbScraper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmdbScraper").finish_non_exhaustive()
    }
}

/// `__pick_best_image_path`：按 `(vote_average or 0, vote_count or 0)` 从高到低取第一张的 `file_path`。
fn pick_best_image_path(images: Option<&Value>) -> Option<String> {
    let Some(Value::Array(images)) = images.filter(|v| truthy(Some(v))) else {
        return None;
    };
    let key = |item: &Value| {
        let get = |name: &str| {
            item.get(name)
                .filter(|v| truthy(Some(v)))
                .map_or(0.0, number_of)
        };
        (get("vote_average"), get("vote_count"))
    };
    let mut sorted: Vec<&Value> = images.iter().collect();
    sorted.sort_by(|a, b| {
        key(b)
            .partial_cmp(&key(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    sorted
        .first()
        .and_then(|item| item.get("file_path"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// 数值（布尔按 0/1，字符串按 `float()`）。
fn number_of(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::Bool(flag) => f64::from(u8::from(*flag)),
        Value::String(text) => mp_config::parse_py_float(text).unwrap_or(0.0),
        _ => 0.0,
    }
}

/// `Path(text).suffix`。
fn suffix_of(text: &str) -> String {
    nfo::path_suffix(text)
}

impl TmdbScraper {
    /// 由 TMDB 查询端口创建。
    #[must_use]
    pub fn new(source: Arc<dyn TmdbSource>) -> Self {
        Self { source }
    }

    /// 查询端口。
    #[must_use]
    pub fn source(&self) -> &Arc<dyn TmdbSource> {
        &self.source
    }

    /// `original_tmdb(mediainfo)` 的语言：开启原语言图片时为媒体原语言，否则为 `TMDB_LOCALE`。
    fn image_language<'a>(settings: &'a ScrapeSettings, media: &'a MediaInfo) -> Option<&'a str> {
        if settings.tmdb_scrap_original_image {
            media.get("original_language").and_then(Value::as_str)
        } else {
            Some(settings.tmdb_locale.as_str())
        }
    }

    /// `get_metadata_nfo`：电影、整剧、季或单集 NFO；单集详情按 `begin_episode or episode` 查找，输出的季集号
    /// 取参数。缺少 TMDB 标识（且不是剧集组）时为 `None`。
    pub async fn metadata_nfo(
        &self,
        settings: &ScrapeSettings,
        begin_episode: Option<i64>,
        media: &MediaInfo,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> Result<Option<String>, PyError> {
        let generator = TmdbNfo::new(settings.tmdb_image_domain.clone());
        if media.media_type() == Some(MediaType::Movie) {
            return generator.movie(media).map(Some);
        }
        let Some(season) = season else {
            return generator.tv(media).map(Some);
        };
        let language = Some(settings.tmdb_locale.as_str());
        let tmdb_id = present(media.get("tmdb_id"));
        let group = present(media.get("episode_group")).filter(|v| truthy(Some(v)));
        let season_info = if let Some(group) = group {
            self.source
                .tv_group_detail(language, &py_str(group), season)
                .await
        } else {
            let Some(tmdb_id) = tmdb_id else {
                return Ok(None);
            };
            self.source
                .tv_season_detail(language, tmdb_id, season)
                .await
        };
        match episode.filter(|e| *e != 0) {
            Some(episode) => {
                if tmdb_id.is_none() {
                    return Ok(None);
                }
                let number = begin_episode.filter(|n| *n != 0).unwrap_or(episode);
                let detail = episode_detail(&season_info, number);
                generator.episode(&detail, season, episode).map(Some)
            }
            None => TmdbNfo::season(&season_info, season).map(Some),
        }
    }

    /// `get_season_poster`：季海报文件名（特别季 `season-specials-poster`，其余 `seasonNN-poster`）与地址。
    pub fn season_poster(
        settings: &ScrapeSettings,
        season_info: &Map<String, Value>,
        season: i64,
    ) -> Result<Option<(String, String)>, PyError> {
        let Some(poster) = present(season_info.get("poster_path")).filter(|v| truthy(Some(v)))
        else {
            return Ok(None);
        };
        let ext = suffix_of(&py_str(poster));
        let url = tmdb_image_url(&settings.tmdb_image_domain, Some(poster))?;
        let name = if season == 0 {
            format!("season-specials-poster{ext}")
        } else {
            format!("season{:0>2}-poster{ext}", season.to_string())
        };
        Ok(url.map(|url| (name, url)))
    }

    /// `__ensure_main_images`：主海报或背景图缺失时从 TMDB images 接口按评分回填，返回查到的图片。
    async fn ensure_main_images(
        &self,
        settings: &ScrapeSettings,
        media: &mut MediaInfo,
    ) -> Result<Map<String, Value>, PyError> {
        let Some(tmdb_id) = present(media.get("tmdb_id"))
            .filter(|v| truthy(Some(v)))
            .cloned()
        else {
            return Ok(Map::new());
        };
        if truthy(media.get("poster_path")) && truthy(media.get("backdrop_path")) {
            return Ok(Map::new());
        }
        let original = media
            .get("original_language")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let info = self
            .source
            .images(
                Some(settings.tmdb_locale.as_str()),
                media.media_type() == Some(MediaType::Movie),
                &tmdb_id,
                original.as_deref(),
            )
            .await;
        for (field, key) in [("poster_path", "posters"), ("backdrop_path", "backdrops")] {
            if truthy(media.get(field)) {
                continue;
            }
            if let Some(path) = pick_best_image_path(info.get(key)) {
                let url = tmdb_image_url(&settings.tmdb_image_domain, Some(&Value::String(path)))?;
                media.set(field, url.map_or(Value::Null, Value::String));
            }
        }
        Ok(info)
    }

    /// `get_metadata_img`：主媒体图片（媒体信息中 `*_path` 的 http 地址，主图缺失时先回填）、季海报或单集截图。
    pub async fn metadata_img(
        &self,
        settings: &ScrapeSettings,
        media: &mut MediaInfo,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> Result<ImageMap, PyError> {
        let mut images = ImageMap::new();
        let language = Self::image_language(settings, media).map(str::to_owned);
        let language = language.as_deref();
        if let Some(season) = season {
            let tmdb_id = media.get("tmdb_id").cloned().unwrap_or(Value::Null);
            if let Some(episode) = episode.filter(|e| *e != 0) {
                let group = present(media.get("episode_group")).filter(|v| truthy(Some(v)));
                let season_info = match group {
                    Some(group) => {
                        self.source
                            .tv_group_detail(language, &py_str(group), season)
                            .await
                    }
                    None => {
                        self.source
                            .tv_season_detail(language, &tmdb_id, season)
                            .await
                    }
                };
                if !season_info.is_empty() {
                    let detail = episode_detail(&season_info, episode);
                    if let Some(still) =
                        present(detail.get("still_path")).filter(|v| truthy(Some(v)))
                    {
                        let name = format!("episode-thumb{}", suffix_of(&py_str(still)));
                        if let Some(url) = tmdb_image_url(&settings.tmdb_image_domain, Some(still))?
                        {
                            images.insert(name, url);
                        }
                    }
                }
            } else {
                if tmdb_id.is_null() {
                    return Ok(images);
                }
                let season_info = self
                    .source
                    .tv_season_detail(language, &tmdb_id, season)
                    .await;
                if !season_info.is_empty()
                    && let Some((name, url)) = Self::season_poster(settings, &season_info, season)?
                    && !name.is_empty()
                {
                    images.insert(name, url);
                }
            }
            return Ok(images);
        }
        self.main_images(settings, media, language, &mut Vec::new())
            .await
    }

    /// 主媒体的图片；查到的候选图清单追加到 `candidates`。
    async fn main_images(
        &self,
        settings: &ScrapeSettings,
        media: &mut MediaInfo,
        language: Option<&str>,
        candidates: &mut Vec<Map<String, Value>>,
    ) -> Result<ImageMap, PyError> {
        let mut images = ImageMap::new();
        candidates.push(self.ensure_main_images(settings, media).await?);
        for (name, value) in media.fields() {
            if let Value::String(url) = value
                && name.ends_with("_path")
                && url.starts_with("http")
            {
                images.insert(
                    format!("{}{}", name.replace("_path", ""), suffix_of(url)),
                    url.clone(),
                );
            }
        }
        if settings.tmdb_scrap_original_image
            && let Some(tmdb_id) = present(media.get("tmdb_id"))
        {
            let info = self
                .source
                .info(language, media.media_type(), tmdb_id)
                .await;
            let info = info.unwrap_or_default();
            if let Some(Value::Object(listed)) = info.get("images") {
                candidates.push(listed.clone());
            }
            for (name, value) in info {
                if !name.ends_with("_path") || value.is_null() {
                    continue;
                }
                let Some(url) = tmdb_image_url(&settings.tmdb_image_domain, Some(&value))? else {
                    return Err(PyError::type_error(
                        "argument should be a str or an os.PathLike object where __fspath__ returns a str, not 'NoneType'",
                    ));
                };
                images.insert(
                    format!("{}{}", name.replace("_path", ""), suffix_of(&url)),
                    url,
                );
            }
        }
        Ok(images)
    }

    /// 按偏好取主媒体的图片：`preferred` 里的类型只用 TMDB 自己的图，不用展示时补进来的其他来源；再在已经查到的
    /// 候选里按 `filter` 挑海报与背景图，没有符合的保留原来的（官方 1eab25af3）。不改动 `media`。
    async fn preferred_images(
        &self,
        settings: &ScrapeSettings,
        media: &MediaInfo,
        preferred: &[String],
        filter: CandidateFilter,
    ) -> Result<ImageMap, PyError> {
        let mut media = media.clone();
        let mut candidates = Vec::new();
        let detail = own_detail(&media).cloned();
        if !preferred.is_empty() {
            self.restore_own_images(settings, &mut media, detail, preferred, &mut candidates)
                .await?;
        } else if let Some(Value::Object(listed)) =
            detail.as_ref().and_then(|detail| detail.get("images"))
        {
            candidates.push(listed.clone());
        }
        let language = Self::image_language(settings, &media).map(str::to_owned);
        let defaults = self
            .main_images(settings, &mut media, language.as_deref(), &mut candidates)
            .await?;
        if filter.is_default() {
            return Ok(defaults);
        }
        let original = language.filter(|_| settings.tmdb_scrap_original_image);
        let locale = original
            .clone()
            .unwrap_or_else(|| preferred_locale(settings));
        let mut images = ImageMap::new();
        for (mut name, mut url) in defaults {
            let kind = crate::layout::path_stem(&name);
            let listed: Vec<&Map<String, Value>> = candidates
                .iter()
                .filter_map(|group| group.get(&format!("{kind}s"))?.as_array())
                .flatten()
                .filter_map(Value::as_object)
                .filter(|image| truthy(image.get("file_path")))
                .filter(|image| {
                    let language = image.get("iso_639_1").and_then(Value::as_str);
                    let Some(original) = &original else {
                        return true;
                    };
                    language.is_none_or(|language| language.is_empty() || language == original)
                })
                .collect();
            let found = filter.pick(&kind, &listed);
            let found = Value::Array(found.into_iter().cloned().map(Value::Object).collect());
            let wanted = if kind == "poster" {
                Some(locale.as_str())
            } else {
                original.as_deref()
            };
            if let Some(path) = pick_best_tmdb_image_item(Some(&found), wanted)
                .and_then(|image| image.get("file_path"))
                && let Some(better) = tmdb_image_url(&settings.tmdb_image_domain, Some(path))?
            {
                name = format!("{kind}{}", suffix_of(&better));
                url = better;
            }
            images.insert(name, url);
        }
        Ok(images)
    }

    /// 把 `preferred` 里的类型换回 TMDB 自己的图（`_scraping_image_source`）。
    async fn restore_own_images(
        &self,
        settings: &ScrapeSettings,
        media: &mut MediaInfo,
        detail: Option<Map<String, Value>>,
        preferred: &[String],
        candidates: &mut Vec<Map<String, Value>>,
    ) -> Result<(), PyError> {
        let tmdb_id = present(media.get("tmdb_id"))
            .filter(|id| truthy(Some(id)))
            .cloned();
        let detail = match (detail, &tmdb_id) {
            (Some(detail), _) => detail,
            (None, Some(id)) if !settings.tmdb_scrap_original_image => self
                .source
                .info(None, media.media_type(), id)
                .await
                .unwrap_or_default(),
            _ => Map::new(),
        };
        let wants = |kind: &str| preferred.iter().any(|item| item == kind);
        for kind in ["poster", "backdrop", "logo"] {
            if wants(kind) {
                let field = format!("{kind}_path");
                let path = present(detail.get(&field)).filter(|path| truthy(Some(path)));
                let url = tmdb_image_url(&settings.tmdb_image_domain, path)?;
                media.set(&field, url.map_or(Value::Null, Value::String));
            }
        }
        if let Some(listed @ Value::Object(images)) = detail.get("images")
            && !images.is_empty()
        {
            process_tmdb_images(settings, media, listed)?;
            candidates.push(images.clone());
        }
        if wants("logo")
            && !truthy(media.get("logo_path"))
            && let Some(id) = &tmdb_id
        {
            let original = media.get("original_language").and_then(Value::as_str);
            let images = self
                .source
                .images(
                    Some(settings.tmdb_locale.as_str()),
                    media.media_type() == Some(MediaType::Movie),
                    id,
                    original,
                )
                .await;
            if !images.is_empty() {
                process_tmdb_images(settings, media, &Value::Object(images.clone()))?;
                candidates.push(images);
            }
        }
        Ok(())
    }
}

/// 媒体信息里保存的 TMDB 详情，标识与类型都对得上才用：同号的电影和电视剧不能互相拿图。
fn own_detail(media: &MediaInfo) -> Option<&Map<String, Value>> {
    let kind = media.media_type()?;
    let detail = media.tmdb_info().filter(|detail| !detail.is_empty())?;
    let agent = if kind == MediaType::Movie {
        "movie"
    } else {
        "tv"
    };
    let same_kind = detail
        .get("media_type")
        .and_then(Value::as_str)
        .is_some_and(|given| given == kind.as_str() || given == agent);
    let id = |value: Option<&Value>| present(value).map(py_str);
    (same_kind && id(detail.get("id")) == id(media.get("tmdb_id"))).then_some(detail)
}

// ----------------------------------------------------------------------------------- 图片回填

/// 区域偏好（`TMDB_LOCALE`，空时用界面语言 `zh-CN`）。
fn preferred_locale(settings: &ScrapeSettings) -> String {
    let locale = mp_config::py_strip(&settings.tmdb_locale);
    if locale.is_empty() {
        "zh-CN".to_owned()
    } else {
        locale.to_owned()
    }
}

/// `_pick_best_tmdb_image_item`：语言匹配度（语言+地区 3、语言 2、英文或无语言 1）优先，再按评分与票数。
#[must_use]
pub fn pick_best_tmdb_image_item<'a>(
    images: Option<&'a Value>,
    preferred_locale: Option<&str>,
) -> Option<&'a Value> {
    let Some(Value::Array(images)) = images.filter(|v| truthy(Some(v))) else {
        return None;
    };
    let (pref_lang, pref_region) = match preferred_locale.filter(|l| !l.is_empty()) {
        Some(locale) => {
            let normalized = locale.replace('_', "-");
            let mut parts = normalized.split('-');
            let lang = mp_config::py_strip(parts.next().unwrap_or("")).to_lowercase();
            let region = parts
                .next()
                .map(|p| mp_config::py_strip(p).to_uppercase())
                .unwrap_or_default();
            (lang, region)
        }
        None => (String::new(), String::new()),
    };
    let text = |item: &Value, key: &str| {
        let value = item.get(key).filter(|v| truthy(Some(v)));
        mp_config::py_strip(&value.map(py_str).unwrap_or_default()).to_owned()
    };
    let score = |item: &Value| {
        let mut rank = 0;
        if !pref_lang.is_empty() {
            let lang = text(item, "iso_639_1").to_lowercase();
            let region = text(item, "iso_3166_1").to_uppercase();
            if lang == pref_lang && !pref_region.is_empty() && region == pref_region {
                rank = 3;
            } else if lang == pref_lang {
                rank = 2;
            } else if lang == "en" || lang.is_empty() {
                rank = 1;
            }
        }
        let average = item
            .get("vote_average")
            .filter(|v| truthy(Some(v)))
            .map_or(0.0, number_of);
        #[allow(clippy::cast_possible_truncation)]
        let count = item
            .get("vote_count")
            .filter(|v| truthy(Some(v)))
            .map_or(0, |v| number_of(v).trunc() as i64);
        (rank, average, count)
    };
    let mut ranked: Vec<&Value> = images.iter().collect();
    ranked.sort_by(|a, b| {
        score(b)
            .partial_cmp(&score(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    ranked.first().copied()
}

/// `_process_tmdb_images`：按偏好语言回填背景图、标志（含标志语言）与海报，已有字段不覆盖。
pub fn process_tmdb_images(
    settings: &ScrapeSettings,
    media: &mut MediaInfo,
    images: &Value,
) -> Result<(), PyError> {
    let images = match images {
        Value::Array(list) => list.first().cloned().unwrap_or(Value::Null),
        other => other.clone(),
    };
    let Value::Object(images) = images else {
        return Err(PyError::no_get(&images));
    };
    let locale = preferred_locale(settings);
    let url_of = |path: &Value| tmdb_image_url(&settings.tmdb_image_domain, Some(path));
    let file_path = |item: Option<&Value>| {
        item.filter(|v| truthy(Some(v)))
            .and_then(|v| v.get("file_path"))
            .filter(|v| truthy(Some(v)))
            .cloned()
    };
    if !truthy(media.get("backdrop_path"))
        && let Some(path) = file_path(pick_best_tmdb_image_item(images.get("backdrops"), None))
    {
        media.set(
            "backdrop_path",
            url_of(&path)?.map_or(Value::Null, Value::String),
        );
    }
    if !truthy(media.get("logo_path"))
        && let Some(item) = pick_best_tmdb_image_item(images.get("logos"), Some(&locale))
        && truthy(Some(item))
        && let Some(path) = file_path(Some(item))
    {
        media.set(
            "logo_path",
            url_of(&path)?.map_or(Value::Null, Value::String),
        );
        let text = |key: &str| {
            let value = item.get(key).filter(|v| truthy(Some(v)));
            mp_config::py_strip(&value.map(py_str).unwrap_or_default()).to_owned()
        };
        let lang = text("iso_639_1").to_lowercase();
        let region = text("iso_3166_1").to_uppercase();
        let language = if !lang.is_empty() && !region.is_empty() {
            Value::String(format!("{lang}-{region}"))
        } else if lang.is_empty() {
            Value::Null
        } else {
            Value::String(lang)
        };
        media.set("logo_language", language);
    }
    if !truthy(media.get("poster_path"))
        && let Some(path) = file_path(pick_best_tmdb_image_item(
            images.get("posters"),
            Some(&locale),
        ))
    {
        media.set(
            "poster_path",
            url_of(&path)?.map_or(Value::Null, Value::String),
        );
    }
    Ok(())
}

/// TMDB 模块的 `obtain_images`：来源或识别源是 TMDB、有 TMDB 标识且三类主图不全时查询 images 接口回填。
pub async fn tmdb_obtain_images(
    source: &dyn TmdbSource,
    settings: &ScrapeSettings,
    media: &mut MediaInfo,
) -> Result<(), PyError> {
    if media.media_source() != Some("themoviedb") && settings.recognize_source != "themoviedb" {
        return Ok(());
    }
    let Some(tmdb_id) = present(media.get("tmdb_id"))
        .filter(|v| truthy(Some(v)))
        .cloned()
    else {
        return Ok(());
    };
    if ["logo_path", "poster_path", "backdrop_path"]
        .iter()
        .all(|key| truthy(media.get(key)))
    {
        return Ok(());
    }
    let original = media
        .get("original_language")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let images = source
        .images(
            Some(settings.tmdb_locale.as_str()),
            media.media_type() == Some(MediaType::Movie),
            &tmdb_id,
            original.as_deref(),
        )
        .await;
    if images.is_empty() {
        return Ok(());
    }
    process_tmdb_images(settings, media, &Value::Object(images))
}

/// 豆瓣模块的 `obtain_images`：来源或识别源是豆瓣、有豆瓣标识且没有背景图时，用第一张剧照作背景图。
pub async fn douban_obtain_images(
    source: &dyn DoubanPhotos,
    settings: &ScrapeSettings,
    media: &mut MediaInfo,
) -> Result<(), PyError> {
    if media.media_source() != Some("douban") && settings.recognize_source != "douban" {
        return Ok(());
    }
    let Some(douban_id) = present(media.get("douban_id")).filter(|v| truthy(Some(v))) else {
        return Ok(());
    };
    if truthy(media.get("backdrop_path")) {
        return Ok(());
    }
    let douban_id = py_str(douban_id);
    let info = source
        .photos(media.media_type() == Some(MediaType::Movie), &douban_id)
        .await;
    let Some(info) = info.filter(|v| truthy(Some(v))) else {
        return Ok(());
    };
    let photos = crate::pyval::get(&info, "photos")?;
    let Some(photos) = photos.filter(|v| truthy(Some(v))) else {
        return Ok(());
    };
    let first = match photos {
        Value::Array(list) => list.first().cloned().unwrap_or(Value::Null),
        other => {
            return Err(PyError::type_error(format!(
                "'{}' object is not subscriptable",
                mp_media::text::py_type_name(other)
            )));
        }
    };
    let Value::Object(first) = first else {
        return Err(PyError::no_get(&first));
    };
    let image = match first.get("image") {
        None => Value::Object(Map::new()),
        Some(value) => value.clone(),
    };
    let large = crate::pyval::get(&image, "large")?;
    let Some(large) = large.filter(|v| truthy(Some(v))) else {
        return Ok(());
    };
    let url = crate::pyval::get(large, "url")?
        .cloned()
        .unwrap_or(Value::Null);
    media.set("backdrop_path", url);
    Ok(())
}

// ----------------------------------------------------------------------------------- 模块分派

/// 刮削数据源模块（Fanart、TMDB、豆瓣）。
#[derive(Clone, Default)]
pub struct MetadataModules {
    /// Fanart（未启用时为 `None`；关闭 `FANART_ENABLE` 时客户端自身也不查询）
    pub fanart: Option<Arc<dyn FanartSource>>,
    /// TMDB
    pub tmdb: Option<TmdbScraper>,
    /// 豆瓣剧照（`obtain_images` 用；豆瓣 NFO 与图片清单不需要网络）
    pub douban: Option<Arc<dyn DoubanPhotos>>,
    /// 豆瓣模块是否参与分派
    pub douban_enabled: bool,
}

impl std::fmt::Debug for MetadataModules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetadataModules")
            .field("fanart", &self.fanart.is_some())
            .field("tmdb", &self.tmdb.is_some())
            .field("douban", &self.douban_enabled)
            .finish()
    }
}

fn log_module_error(module: &str, method: &str, err: &PyError) {
    tracing::error!("运行模块 {module} 方法 {method} 出错：{err}");
}

impl MetadataModules {
    /// `metadata_nfo`：TMDB、豆瓣依次尝试，取第一个非空结果。
    pub async fn metadata_nfo(
        &self,
        settings: &ScrapeSettings,
        begin_episode: Option<i64>,
        media: &MediaInfo,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> Option<String> {
        if let Some(tmdb) = &self.tmdb
            && settings.scrape_source(media) == "themoviedb"
        {
            match tmdb
                .metadata_nfo(settings, begin_episode, media, season, episode)
                .await
            {
                Ok(Some(nfo)) => return Some(nfo),
                Ok(None) => {}
                Err(err) => log_module_error("TheMovieDbModule", "metadata_nfo", &err),
            }
        }
        if self.douban_enabled && settings.scrape_source(media) == "douban" {
            match nfo::douban_nfo(media, season) {
                Ok(nfo) => return Some(nfo),
                Err(err) => log_module_error("DoubanModule", "metadata_nfo", &err),
            }
        }
        None
    }

    /// 单个模块的图片清单；`None` 表示该模块不处理。
    async fn module_img(
        &self,
        index: usize,
        settings: &ScrapeSettings,
        media: &mut MediaInfo,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> Result<Option<ImageMap>, PyError> {
        match index {
            0 => match &self.fanart {
                Some(fanart) => Ok(fanart
                    .metadata_img(media, season, episode, CandidateFilter::default())
                    .await),
                None => Ok(None),
            },
            1 => match &self.tmdb {
                Some(tmdb) if settings.scrape_source(media) == "themoviedb" => tmdb
                    .metadata_img(settings, media, season, episode)
                    .await
                    .map(Some),
                _ => Ok(None),
            },
            _ => {
                if self.douban_enabled && settings.scrape_source(media) == "douban" {
                    Ok(Some(
                        nfo::douban_images(media, season, episode)
                            .into_iter()
                            .collect(),
                    ))
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// 刮削链的 `metadata_img`：媒体来源不是内置来源时取第一个非空模块结果（空清单为 `None`）；否则（或所有
    /// 模块都不处理时）合并全部模块的清单，同名文件保留先出现的（Fanart 优先）。
    pub async fn metadata_img(
        &self,
        settings: &ScrapeSettings,
        media: &mut MediaInfo,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> Option<ImageMap> {
        const NAMES: [&str; 3] = ["FanartModule", "TheMovieDbModule", "DoubanModule"];
        let builtin = media
            .media_source()
            .is_some_and(|source| BUILTIN_SOURCES.contains(&source));
        if !builtin {
            for (index, name) in NAMES.iter().enumerate() {
                match self
                    .module_img(index, settings, media, season, episode)
                    .await
                {
                    Ok(Some(images)) => return (!images.is_empty()).then_some(images),
                    Ok(None) => {}
                    Err(err) => log_module_error(name, "metadata_img", &err),
                }
            }
        }
        if settings.artwork.affects_selection() {
            return self.preferred_img(settings, media, season, episode).await;
        }
        let mut merged = ImageMap::new();
        for (index, name) in NAMES.iter().enumerate() {
            match self
                .module_img(index, settings, media, season, episode)
                .await
            {
                Ok(Some(images)) => {
                    for (file, url) in images {
                        merged.entry(file).or_insert(url);
                    }
                }
                Ok(None) => {}
                Err(err) => tracing::error!("获取 {name} 图片失败：{}", err.message),
            }
        }
        (!merged.is_empty()).then_some(merged)
    }

    /// 按图片偏好取清单：各来源先按偏好挑自己的候选，再用首选来源的图替换同一类的。
    async fn preferred_img(
        &self,
        settings: &ScrapeSettings,
        media: &mut MediaInfo,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> Option<ImageMap> {
        let artwork = &settings.artwork;
        let main = season.is_none() && episode.is_none();
        let target = match (season, episode) {
            (_, Some(_)) => "episode",
            (Some(_), None) => "season",
            _ if media.media_type() == Some(MediaType::Movie) => "movie",
            _ => "tv",
        };
        let filter = if main {
            artwork.filter
        } else {
            CandidateFilter::default()
        };
        let mut providers = Vec::new();
        if let Some(fanart) = &self.fanart
            && let Some(images) = fanart.metadata_img(media, season, episode, filter).await
        {
            providers.push(("fanart", images));
        }
        if let Some(tmdb) = &self.tmdb
            && settings.scrape_source(media) == "themoviedb"
        {
            let images = if main {
                let preferred = artwork.kinds_from("themoviedb", target);
                tmdb.preferred_images(settings, media, &preferred, filter)
                    .await
            } else {
                tmdb.metadata_img(settings, media, season, episode).await
            };
            match images {
                Ok(images) => providers.push(("themoviedb", images)),
                Err(err) => log_module_error("TheMovieDbModule", "metadata_img", &err),
            }
        }
        if let Ok(Some(images)) = self.module_img(2, settings, media, season, episode).await {
            providers.push(("douban", images));
        }
        let images = artwork.select(providers, target, season);
        (!images.is_empty()).then_some(images)
    }

    /// `obtain_images`：Fanart、TMDB、豆瓣依次回填同一份媒体信息；所有模块都没有结果时为 `false`。
    pub async fn obtain_images(&self, settings: &ScrapeSettings, media: &mut MediaInfo) -> bool {
        let mut obtained = false;
        if let Some(fanart) = &self.fanart {
            obtained |= fanart.obtain_images(media).await;
        }
        if let Some(tmdb) = &self.tmdb {
            match tmdb_obtain_images(tmdb.source().as_ref(), settings, media).await {
                Ok(()) => obtained = true,
                Err(err) => log_module_error("TheMovieDbModule", "obtain_images", &err),
            }
        }
        if self.douban_enabled
            && let Some(douban) = &self.douban
        {
            match douban_obtain_images(douban.as_ref(), settings, media).await {
                Ok(()) => obtained = true,
                Err(err) => log_module_error("DoubanModule", "obtain_images", &err),
            }
        }
        obtained
    }
}
