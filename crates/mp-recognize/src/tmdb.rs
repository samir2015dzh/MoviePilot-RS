//! TMDB 模块的识别入口（Python `TheMovieDbModule.async_recognize_media`、`async_update_recognize_cache`
//! 与识别状态机 `_recognize_steps`）。

use std::sync::{Arc, LazyLock};

use mp_media::TmdbApi;
use mp_media::text::{py_str, truthy};
use mp_media::tmdb::plan::media_type_of;
use mp_media::tmdb::{MatchMeta, prepare_search_names};
use mp_meta::{MediaSource, MediaType, MetaInfo};
use regex::Regex;
use serde_json::{Map, Value};

use crate::error::ModuleError;
use crate::identity::{self, TMDB};
use crate::media_info::MediaInfo;
use crate::projection::ProjectionContext;
use crate::tmdb_cache::TmdbCache;

static DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}$").expect("日期正则"));

/// TMDB 识别模块。
#[derive(Debug)]
pub struct TmdbRecognizer {
    api: TmdbApi,
    cache: Arc<TmdbCache>,
    recognize_source: String,
    projection: ProjectionContext,
}

/// 一次识别的参数（Python `_RecognizePlan` 的输入）。
#[derive(Debug, Clone, Copy, Default)]
pub struct RecognizeArgs<'a> {
    /// 限定的媒体类型
    pub mtype: Option<MediaType>,
    /// 请求的来源（规范值或无效的原始值）
    pub media_source: Option<&'a str>,
    /// 来源原生标识
    pub media_id: Option<&'a str>,
    /// 剧集组
    pub episode_group: Option<&'a str>,
    /// 是否读取识别缓存
    pub cache: bool,
}

/// 剧集组首播日期（`episodes[0].air_date` 为 `YYYY-MM-DD`）对应的年份。
fn first_episode_year(episodes: &[Value]) -> Option<String> {
    let date = episodes.first()?.get("air_date")?.as_str()?;
    DATE.is_match(date)
        .then(|| date.split('-').next().unwrap_or_default().to_owned())
}

/// 季号键（Python 字典的整数键写成字符串）。
fn season_key(value: Option<&Value>) -> String {
    value.map_or_else(|| "None".to_owned(), py_str)
}

/// 请求不适用于 TMDB 模块（返回 `None`，不是错误）。
struct NotApplicable;

impl TmdbRecognizer {
    /// 由客户端、识别缓存、识别来源（`RECOGNIZE_SOURCE`）与投影配置构造。
    #[must_use]
    pub fn new(
        api: TmdbApi,
        cache: Arc<TmdbCache>,
        recognize_source: impl Into<String>,
        projection: ProjectionContext,
    ) -> Self {
        Self {
            api,
            cache,
            recognize_source: recognize_source.into(),
            projection,
        }
    }

    /// 底层客户端。
    #[must_use]
    pub fn api(&self) -> &TmdbApi {
        &self.api
    }

    /// 识别缓存。
    #[must_use]
    pub fn cache(&self) -> &Arc<TmdbCache> {
        &self.cache
    }

    /// 媒体信息投影配置。
    #[must_use]
    pub fn projection(&self) -> &ProjectionContext {
        &self.projection
    }

    /// `async_recognize_media`：来源不是 TMDB、标识不是数字、缺少元数据名称等不适用时返回 `None`；
    /// 识别准备阶段会把限定类型与 TMDB 身份写回 `meta`。
    ///
    /// `cache` 为假只跳过识别缓存读取，新结果照常写入。确认未命中写短期未命中缓存，
    /// 网络失败不写缓存。
    pub async fn recognize_media(
        &self,
        mut meta: Option<&mut MetaInfo>,
        args: RecognizeArgs<'_>,
    ) -> Result<Option<MediaInfo>, ModuleError> {
        let Ok(tmdbid) = self.applicable_id(meta.as_deref(), &args) else {
            return Ok(None);
        };
        let has_id = tmdbid.is_some_and(|id| id != 0);
        // LOAD_CACHE
        let mut cache_info = Map::new();
        if let Some(meta) = meta.as_deref_mut() {
            if let Some(mtype) = args.mtype {
                meta.media_type = mtype;
            }
            if let Some(id) = tmdbid.filter(|id| *id != 0) {
                meta.media_source = Some(MediaSource::TheMovieDb);
                meta.media_id = Some(id.to_string());
            }
            if args.cache {
                cache_info = self.cache.get(meta);
            }
        }
        // LOAD_GROUP
        let mut group_seasons = Vec::new();
        if let Some(group) = args.episode_group.filter(|g| !g.is_empty()) {
            group_seasons = self.api.get_tv_group_seasons(group).await;
        }
        let cache_hit = !cache_info.is_empty() && args.cache;
        let info = if cache_hit {
            let target = meta
                .as_deref()
                .map_or_else(|| py_str(&Value::from(tmdbid)), MetaInfo::name);
            if truthy(cache_info.get("title")) {
                tracing::info!(
                    "{target} 使用TMDB识别缓存：{}",
                    py_str(&cache_info["title"])
                );
                self.load_details(cache_info.get("type"), cache_info.get("id"))
                    .await?
            } else {
                tracing::info!("{target} 使用TMDB识别缓存：无法识别");
                None
            }
        } else {
            match self
                .lookup(meta.as_deref(), tmdbid, has_id, args.mtype, &group_seasons)
                .await?
            {
                Lookup::Failed => return Ok(None),
                Lookup::Found(info) => {
                    if let Some(meta) = meta.as_deref() {
                        self.cache.update(meta, info.as_ref());
                    }
                    info
                }
            }
        };
        let Some(info) = info.filter(|info| !info.is_empty()) else {
            let target = meta
                .as_deref()
                .map_or_else(|| py_str(&Value::from(tmdbid)), MetaInfo::name);
            tracing::info!("{target} 未匹配到TMDB媒体信息");
            return Ok(None);
        };
        let mut media = MediaInfo::from_tmdb(&info, &self.projection);
        tracing::info!(
            "{} TMDB识别结果：{} {} {}",
            meta.as_deref()
                .map_or_else(|| py_str(&serde_json::Value::from(tmdbid)), MetaInfo::name),
            media.media_type().unwrap_or(MediaType::Unknown).as_str(),
            py_str(&media.title_year()),
            media.get("tmdb_id").map(py_str).unwrap_or_default(),
        );
        self.process_episode_groups(&mut media, args.episode_group, group_seasons)
            .await;
        media.set_recognize_cache_hit(cache_hit);
        Ok(Some(media))
    }

    /// 校验请求是否适用于 TMDB 模块；适用时返回解析出的 TMDB 标识（可能没有）。
    fn applicable_id(
        &self,
        meta: Option<&MetaInfo>,
        args: &RecognizeArgs<'_>,
    ) -> Result<Option<i64>, NotApplicable> {
        if args
            .media_source
            .is_some_and(|source| !source.is_empty() && source != TMDB)
        {
            return Err(NotApplicable);
        }
        let tmdbid = match args.media_id {
            None => None,
            Some(id) if args.media_source == Some(TMDB) && identity::is_ascii_digits(id) => {
                match id.parse::<i64>() {
                    Ok(id) => Some(id),
                    Err(_) => return Err(NotApplicable),
                }
            }
            Some(_) => return Err(NotApplicable),
        };
        let has_id = tmdbid.is_some_and(|id| id != 0);
        if !has_id && meta.is_none() {
            return Err(NotApplicable);
        }
        let selected = identity::normalize_source(
            args.media_source
                .filter(|s| !s.is_empty())
                .unwrap_or(&self.recognize_source),
        );
        if meta.is_some() && !has_id && selected.as_deref() != Some(TMDB) {
            return Err(NotApplicable);
        }
        if meta.is_some_and(|m| m.name().is_empty()) && !has_id {
            tracing::warn!("识别媒体信息时未提供元数据名称");
            return Err(NotApplicable);
        }
        Ok(tmdbid)
    }

    async fn lookup(
        &self,
        meta: Option<&MetaInfo>,
        tmdbid: Option<i64>,
        has_id: bool,
        mtype: Option<MediaType>,
        group_seasons: &[Value],
    ) -> Result<Lookup, ModuleError> {
        let match_meta = meta.map(MatchMeta::from);
        let mut info: Option<Map<String, Value>> = None;
        let mut connection_error = false;
        if let Some(id) = tmdbid.filter(|_| has_id) {
            match self
                .api
                .get_info_by_tmdbid(id, mtype, match_meta.as_ref())
                .await
            {
                Ok(found) => info = found,
                Err(err) if err.is_connection() => {
                    tracing::error!("tmdb_id:{id} {err}");
                    connection_error = true;
                }
                Err(err) => return Err(err.into()),
            }
        }
        let found = info.as_ref().is_some_and(|i| !i.is_empty());
        if !found && let (Some(match_meta), false) = (match_meta.as_ref(), has_id) {
            let mut confirmed_empty = false;
            let mut network_error = false;
            for name in prepare_search_names(match_meta, self.api.converter().as_ref()) {
                match self
                    .api
                    .search_by_name(&name, match_meta, group_seasons)
                    .await?
                {
                    Some(candidate) if !candidate.is_empty() => {
                        info = Some(candidate);
                        break;
                    }
                    Some(_) => confirmed_empty = true,
                    None => network_error = true,
                }
            }
            if info.as_ref().is_none_or(Map::is_empty) && confirmed_empty && !network_error {
                info = Some(Map::new());
            }
            if let Some(found) = info.as_ref().filter(|i| !i.is_empty())
                && !truthy(found.get("genres"))
            {
                info = self
                    .load_details(found.get("media_type"), found.get("id"))
                    .await?;
            }
        } else if !found {
            if connection_error {
                tracing::error!(
                    "tmdb_id:{} 连接TheMovieDb失败，无法完成识别，请检查网络连接后重试",
                    py_str(&serde_json::Value::from(tmdbid))
                );
            } else if has_id {
                tracing::warn!(
                    "tmdb_id:{} 无法确定媒体类型，识别失败",
                    py_str(&serde_json::Value::from(tmdbid))
                );
            } else {
                tracing::error!("识别媒体信息时未提供元数据或唯一且有效的tmdbid");
            }
            return Ok(Lookup::Failed);
        }
        Ok(Lookup::Found(info))
    }

    /// `tmdb.get_info(mtype, tmdbid)`（连接失败不抛出）。
    async fn load_details(
        &self,
        media_type: Option<&Value>,
        tmdbid: Option<&Value>,
    ) -> Result<Option<Map<String, Value>>, ModuleError> {
        let Some(tmdbid) = tmdbid.and_then(Value::as_i64) else {
            return Ok(None);
        };
        Ok(self
            .api
            .get_info(media_type_of(media_type), tmdbid, false)
            .await?)
    }

    /// `_async_process_episode_groups`：指定剧集组时写入组内季集信息，否则按类型 6 的剧集组补季年份。
    async fn process_episode_groups(
        &self,
        media: &mut MediaInfo,
        episode_group: Option<&str>,
        group_seasons: Vec<Value>,
    ) {
        let groups = match media.get("episode_groups") {
            Some(Value::Array(groups)) if !groups.is_empty() => groups.clone(),
            _ => return,
        };
        if media.media_type() != Some(MediaType::Tv) {
            return;
        }
        if !group_seasons.is_empty() {
            fill_group_season_info(media, episode_group, group_seasons);
            return;
        }
        let group_ids: Vec<String> = groups
            .iter()
            .filter(|group| {
                group.get("type").and_then(Value::as_f64) == Some(6.0)
                    && !group.get("type").is_some_and(Value::is_boolean)
            })
            .filter_map(|group| group.get("id").filter(|id| truthy(Some(id))).map(py_str))
            .collect();
        let mut season_years = Map::new();
        for group_id in group_ids {
            for group_season in self.api.get_tv_group_seasons(&group_id).await {
                let Some(episodes) = group_season
                    .get("episodes")
                    .and_then(Value::as_array)
                    .filter(|e| !e.is_empty())
                else {
                    continue;
                };
                if let Some(year) = first_episode_year(episodes) {
                    season_years.insert(season_key(group_season.get("order")), Value::String(year));
                }
            }
        }
        if !season_years.is_empty() {
            media.set("season_years", Value::Object(season_years));
        }
    }

    /// `async_update_recognize_cache`：TMDB 来源且带 TMDB 详情时回填识别缓存，返回是否回填。
    #[must_use = "返回 None 表示不是 TMDB 结果，未回填缓存"]
    pub fn update_recognize_cache(&self, meta: &MetaInfo, media: &MediaInfo) -> Option<bool> {
        if media.media_source() != Some(TMDB) {
            return None;
        }
        let info = media.tmdb_info().filter(|info| !info.is_empty())?;
        self.cache.update(meta, Some(info));
        Some(true)
    }
}

enum Lookup {
    Failed,
    Found(Option<Map<String, Value>>),
}

/// `_fill_group_season_info`。
fn fill_group_season_info(media: &mut MediaInfo, episode_group: Option<&str>, groups: Vec<Value>) {
    let mut seasons = Map::new();
    let mut season_info = Vec::new();
    let mut season_years = Map::new();
    for group_season in &groups {
        let Some(episodes) = group_season
            .get("episodes")
            .and_then(Value::as_array)
            .filter(|e| !e.is_empty())
        else {
            continue;
        };
        let Some(season) = group_season.get("order").and_then(Value::as_i64) else {
            continue;
        };
        let numbers = episodes
            .iter()
            .map(|ep| ep.get("episode_number").cloned().unwrap_or(Value::Null))
            .collect();
        seasons.insert(season.to_string(), Value::Array(numbers));
        season_info.push(group_season.clone());
        if let Some(year) = first_episode_year(episodes) {
            season_years.insert(season.to_string(), Value::String(year));
        }
    }
    if !seasons.is_empty() {
        let count = seasons.len();
        media.set("seasons", Value::Object(seasons));
        media.set("number_of_seasons", Value::from(count));
    }
    if !season_info.is_empty() {
        media.set("season_info", Value::Array(season_info));
    }
    if !season_years.is_empty() {
        media.set("season_years", Value::Object(season_years));
    }
    if let Some(group) = episode_group {
        media.set("episode_group", Value::String(group.to_owned()));
    }
    media.set("episode_groups", Value::Array(groups));
}
