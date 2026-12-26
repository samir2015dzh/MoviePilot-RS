//! `TmdbApi`：名称匹配、详情投影与辅助查询（Python `app/modules/themoviedb/tmdbapi.py` 的异步入口）。
//!
//! 返回约定与 Python 一致：`Option<Record>` 中 `None` 表示 Python 的 `None`（查询失败、无法消歧），
//! `Some` 空对象表示 Python 的 `{}`（确认无结果）。搜索列表接口（`search_*`）把请求异常交给调用方，
//! 其余辅助查询吞掉异常并返回空值，与 Python 相同。

use std::collections::BTreeMap;
use std::sync::Arc;

use mp_meta::MediaType;
use serde_json::Value;

use super::client::{MediaPath, ResponseCache, SearchQuery, TmdbClient, TmdbConfig};
use super::error::TmdbError;
use super::plan::{
    CandidatePlan, ImdbFindTarget, MatchTarget, alias_matches, build_match_plan,
    build_multi_candidate_plan, build_name_candidate_plan, build_season_candidate_plan,
    candidate_media_type, collect_names, content_rating, convert_media_type, normalize_imdb_id,
    season_candidate_matches, select_imdb_find_target, set_media_type, update_cn_title,
    update_extra_title,
};
use crate::text::{Record, py_slice, py_strip, str_or, truthy};
use crate::zh::{ChineseConverter, ZhconvConverter};

/// 电影详情默认附加的子接口。
pub const MOVIE_APPEND: &str =
    "images,credits,alternative_titles,translations,release_dates,external_ids";
/// 剧集详情默认附加的子接口。
pub const TV_APPEND: &str =
    "images,credits,alternative_titles,translations,content_ratings,external_ids,episode_groups";
/// 季详情默认附加的子接口。
pub const SEASON_APPEND: &str = "videos,trailers,images,credits,translations";
/// 集详情默认附加的子接口。
pub const EPISODE_APPEND: &str = "trailers,images,casts,translations";
/// 人物详情默认附加的子接口。
pub const PERSON_APPEND: &str = "videos,images";
/// 界面语言（Python `LocaleHelper.get_current_locale()` 固定返回值）。
pub const CURRENT_LOCALE: &str = "zh-CN";

/// 名称匹配请求（Python `TmdbApi.match` 的参数）。
#[derive(Debug, Clone)]
pub struct MatchRequest {
    /// 待匹配名称，空串直接返回 `None`
    pub name: String,
    /// 媒体类型：电视剧走剧集计划，其余按电影
    pub mtype: MediaType,
    /// 年份（硬过滤，并按 ±1 容差）
    pub year: Option<String>,
    /// 目标季的首播年份
    pub season_year: Option<String>,
    /// 目标季号，0 为特别篇
    pub season_number: Option<i64>,
    /// 剧集组季集（`get_tv_group_seasons` 的结果），空表示未提供
    pub group_seasons: Vec<Value>,
    /// 软年份：只用于排序与降级，不过滤
    pub soft_year: Option<String>,
}

impl MatchRequest {
    /// 只有名称与类型的请求。
    #[must_use]
    pub fn new(name: impl Into<String>, mtype: MediaType) -> Self {
        Self {
            name: name.into(),
            mtype,
            year: None,
            season_year: None,
            season_number: None,
            group_seasons: Vec::new(),
            soft_year: None,
        }
    }
}

/// 候选详情的取类型方式。
#[derive(Clone, Copy)]
enum CandidateType {
    Fixed(MediaType),
    FromRecord,
}

/// 候选的接受规则。
enum Acceptor<'a> {
    Alias,
    Season {
        season_year: &'a str,
        season_number: i64,
        group_seasons: &'a [Value],
    },
}

/// TMDB 识别与辅助查询客户端。
#[derive(Debug, Clone)]
pub struct TmdbApi {
    client: TmdbClient,
    converter: Arc<dyn ChineseConverter>,
}

impl TmdbApi {
    /// 由基础客户端与简繁转换器创建。
    #[must_use]
    pub fn new(client: TmdbClient, converter: Arc<dyn ChineseConverter>) -> Self {
        Self { client, converter }
    }

    /// 按运行配置创建：使用全进程共享的响应缓存，简繁转换为 [`ZhconvConverter`]（见 [`crate::zh`]）。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings, language: Option<&str>) -> Self {
        Self::new(
            TmdbClient::new(
                TmdbConfig::from_settings(settings, language),
                ResponseCache::shared(settings),
            ),
            Arc::new(ZhconvConverter),
        )
    }

    /// 基础客户端（tmdbv3api 层接口）。
    #[must_use]
    pub fn client(&self) -> &TmdbClient {
        &self.client
    }

    /// 简繁转换器。
    #[must_use]
    pub fn converter(&self) -> &Arc<dyn ChineseConverter> {
        &self.converter
    }

    /// 清理响应缓存。
    pub fn clear_cache(&self) {
        self.client.cache().clear();
    }

    // ------------------------------------------------------------------ 搜索列表

    /// `search_multiis`：混合搜索，去掉人物，`media_type` 转为枚举取值。请求异常交给调用方。
    pub async fn search_multiis(&self, title: &str) -> Result<Vec<Record>, TmdbError> {
        if title.is_empty() {
            return Ok(Vec::new());
        }
        let multis = records(&self.client.search_multi(&SearchQuery::new(title)).await?);
        Ok(multis
            .into_iter()
            .filter_map(|mut item| {
                let media_type = match item.get("media_type").and_then(Value::as_str) {
                    Some("movie") => MediaType::Movie,
                    Some("tv") => MediaType::Tv,
                    _ => return None,
                };
                set_media_type(&mut item, media_type);
                Some(item)
            })
            .collect())
    }

    /// `search_movies`：电影搜索（年份非空时带 `year`）。
    pub async fn search_movies(
        &self,
        title: &str,
        year: Option<&str>,
    ) -> Result<Vec<Record>, TmdbError> {
        if title.is_empty() {
            return Ok(Vec::new());
        }
        let query = SearchQuery {
            year: year.filter(|year| !year.is_empty()),
            ..SearchQuery::new(title)
        };
        let items = records(&self.client.search_movies(&query).await?);
        Ok(with_media_type(items, MediaType::Movie))
    }

    /// `search_tvs`：剧集搜索（年份非空时带 `first_air_date_year`）。
    pub async fn search_tvs(
        &self,
        title: &str,
        year: Option<&str>,
    ) -> Result<Vec<Record>, TmdbError> {
        if title.is_empty() {
            return Ok(Vec::new());
        }
        let query = SearchQuery {
            release_year: year.filter(|year| !year.is_empty()),
            ..SearchQuery::new(title)
        };
        let items = records(&self.client.search_tv_shows(&query).await?);
        Ok(with_media_type(items, MediaType::Tv))
    }

    /// `search_persons`：人物搜索，结果原样返回。
    pub async fn search_persons(&self, name: &str) -> Result<Vec<Value>, TmdbError> {
        if name.is_empty() {
            return Ok(Vec::new());
        }
        Ok(values(
            self.client.search_people(&SearchQuery::new(name)).await?,
        ))
    }

    /// `search_collections`：合集搜索，补充 `media_type`（`系列`）与 `collection_id`。
    pub async fn search_collections(&self, name: &str) -> Result<Vec<Record>, TmdbError> {
        if name.is_empty() {
            return Ok(Vec::new());
        }
        let mut items = records(&self.client.search_collections(name, 1).await?);
        for item in &mut items {
            set_media_type(item, MediaType::Collection);
            let id = item.get("id").cloned().unwrap_or(Value::Null);
            item.insert("collection_id".to_owned(), id);
        }
        Ok(items)
    }

    /// `get_collection`：合集内的电影（`parts`）；标识为 0 或出错时为空列表，`parts` 缺失时为 `None`。
    pub async fn get_collection(&self, collection_id: i64) -> Option<Vec<Value>> {
        if collection_id == 0 {
            return Some(Vec::new());
        }
        match self.client.collection_details(collection_id).await {
            Ok(Value::Array(parts)) => Some(parts),
            Ok(_) => None,
            Err(err) => {
                tracing::error!("连接TMDB出错：{err}");
                Some(Vec::new())
            }
        }
    }

    // ------------------------------------------------------------------ 名称匹配

    /// `match`：按年份、季信息与别名回退匹配，返回最后一步的结果（`None` 或 `{}`）或首个命中。
    ///
    /// 只有年份不是整数时返回错误（Python `ValueError`）；搜索与详情失败都体现为 `None`。
    pub async fn match_media(&self, request: &MatchRequest) -> Result<Option<Record>, TmdbError> {
        if request.name.is_empty() {
            return Ok(None);
        }
        let plan = build_match_plan(
            request.mtype,
            request.year.as_deref(),
            request.season_year.as_deref(),
            request.season_number,
        )?;
        let name = request.name.as_str();
        let mut info: Option<Record> = Some(Record::new());
        for step in plan {
            info = match step.target {
                MatchTarget::TvSeason => {
                    let season_year = step.year.as_deref().unwrap_or("");
                    let season_number = request.season_number.unwrap_or(0);
                    self.search_tv_by_season(
                        name,
                        season_year,
                        season_number,
                        &request.group_seasons,
                    )
                    .await
                }
                MatchTarget::TvName => {
                    self.search_tv_by_name(name, step.year.as_deref(), request.soft_year.as_deref())
                        .await
                }
                MatchTarget::MovieName => {
                    self.search_movie_by_name(name, step.year.as_deref()).await
                }
            };
            if info.as_ref().is_some_and(|info| !info.is_empty()) {
                break;
            }
        }
        let result_type = if request.mtype == MediaType::Tv {
            MediaType::Tv
        } else {
            MediaType::Movie
        };
        if let Some(info) = info.as_mut().filter(|info| !info.is_empty()) {
            set_media_type(info, result_type);
        }
        Ok(info)
    }

    async fn search_movie_by_name(&self, name: &str, year: Option<&str>) -> Option<Record> {
        let query = SearchQuery {
            year: year.filter(|year| !year.is_empty()),
            ..SearchQuery::new(name)
        };
        let movies = match self.client.search_movies(&query).await {
            Ok(movies) => movies,
            Err(err) => {
                tracing::error!("连接TMDB出错：{err}");
                return None;
            }
        };
        if !truthy(Some(&movies)) {
            tracing::debug!("{name} 未找到相关电影信息!");
            return Some(Record::new());
        }
        let plan = build_name_candidate_plan(name, MediaType::Movie, records(&movies), year, None);
        Some(
            self.resolve_candidates(
                plan,
                CandidateType::Fixed(MediaType::Movie),
                &Acceptor::Alias,
                name,
            )
            .await,
        )
    }

    async fn search_tv_by_name(
        &self,
        name: &str,
        year: Option<&str>,
        soft_year: Option<&str>,
    ) -> Option<Record> {
        let query = SearchQuery {
            release_year: year.filter(|year| !year.is_empty()),
            ..SearchQuery::new(name)
        };
        let tvs = match self.client.search_tv_shows(&query).await {
            Ok(tvs) => tvs,
            Err(err) => {
                tracing::error!("连接TMDB出错：{err}");
                return None;
            }
        };
        if !truthy(Some(&tvs)) {
            tracing::debug!("{name} 未找到相关剧集信息!");
            return Some(Record::new());
        }
        let plan = build_name_candidate_plan(name, MediaType::Tv, records(&tvs), year, soft_year);
        Some(
            self.resolve_candidates(
                plan,
                CandidateType::Fixed(MediaType::Tv),
                &Acceptor::Alias,
                name,
            )
            .await,
        )
    }

    async fn search_tv_by_season(
        &self,
        name: &str,
        season_year: &str,
        season_number: i64,
        group_seasons: &[Value],
    ) -> Option<Record> {
        let tvs = match self.client.search_tv_shows(&SearchQuery::new(name)).await {
            Ok(tvs) => tvs,
            Err(err) => {
                tracing::error!("连接TMDB出错：{err}");
                return None;
            }
        };
        if !truthy(Some(&tvs)) {
            tracing::debug!("{name} 未找到季{season_number}相关信息!");
            return Some(Record::new());
        }
        let plan = build_season_candidate_plan(name, records(&tvs), season_year);
        let acceptor = Acceptor::Season {
            season_year,
            season_number,
            group_seasons,
        };
        Some(
            self.resolve_candidates(plan, CandidateType::Fixed(MediaType::Tv), &acceptor, name)
                .await,
        )
    }

    /// `_candidate_resolution`：直达候选优先；其余候选缺少 `names` 时按类型查详情再判断；最后用降级候选。
    async fn resolve_candidates(
        &self,
        plan: CandidatePlan,
        candidate_type: CandidateType,
        acceptor: &Acceptor<'_>,
        name: &str,
    ) -> Record {
        if let Some(direct) = plan.direct {
            return direct;
        }
        for candidate in plan.aliases {
            let resolved = if truthy(candidate.get("names")) {
                Some(candidate)
            } else {
                let mtype = match candidate_type {
                    CandidateType::Fixed(mtype) => Some(mtype),
                    CandidateType::FromRecord => candidate_media_type(&candidate),
                };
                let (Some(mtype), Some(tmdbid)) =
                    (mtype, candidate.get("id").and_then(Value::as_i64))
                else {
                    continue;
                };
                // 详情查询不传播连接失败，只有年份解析一类的 Python 异常会出错，这里不会出现
                self.get_info(Some(mtype), tmdbid, false)
                    .await
                    .ok()
                    .flatten()
            };
            let accepted = match acceptor {
                Acceptor::Alias => alias_matches(name, resolved.as_ref()),
                Acceptor::Season {
                    season_year,
                    season_number,
                    group_seasons,
                } => season_candidate_matches(
                    name,
                    resolved.as_ref(),
                    season_year,
                    *season_number,
                    group_seasons,
                ),
            };
            if accepted {
                return resolved.unwrap_or_default();
            }
        }
        plan.demoted.unwrap_or_default()
    }

    /// `match_multi`：混合搜索匹配，没有类型也没有年份时使用。
    pub async fn match_multi(&self, name: &str) -> Option<Record> {
        let multis = match self.client.search_multi(&SearchQuery::new(name)).await {
            Ok(multis) => multis,
            Err(err) => {
                tracing::error!("连接TMDB出错：{err}");
                return None;
            }
        };
        if !truthy(Some(&multis)) {
            tracing::debug!("{name} 未找到相关媒体息!");
            return Some(Record::new());
        }
        let plan = build_multi_candidate_plan(name, records(&multis));
        let mut resolved = self
            .resolve_candidates(plan, CandidateType::FromRecord, &Acceptor::Alias, name)
            .await;
        convert_media_type(&mut resolved);
        Some(resolved)
    }

    /// `match_by_imdb_id`：经 `/find` 精确查找后查详情；剧集目标有季号时附加 `season`。
    pub async fn match_by_imdb_id(
        &self,
        imdb_id: Option<&str>,
        mtype: Option<MediaType>,
        season_number: Option<i64>,
    ) -> Option<Record> {
        let normalized = normalize_imdb_id(imdb_id)?;
        if mtype == Some(MediaType::Collection) {
            return None;
        }
        let found = match self.client.find_by_imdb_id(&normalized).await {
            Ok(found) => found,
            Err(err) => {
                tracing::error!("连接TMDB出错：{err}");
                return None;
            }
        };
        let ImdbFindTarget {
            mtype: target_type,
            tmdbid,
            season,
        } = select_imdb_find_target(&found, mtype, season_number)?;
        let mut info = self
            .get_info(Some(target_type), tmdbid, false)
            .await
            .ok()
            .flatten()
            .filter(|info| !info.is_empty())?;
        if target_type == MediaType::Tv
            && let Some(season) = season
        {
            info.insert("season".to_owned(), Value::from(season));
        }
        Some(info)
    }

    // ------------------------------------------------------------------ 详情

    /// `get_info`：按 TMDB 标识查询详情并投影；类型未知时先剧集后电影，两者都存在时返回 `None`。
    ///
    /// `raise_on_connection_error` 为真时连接失败返回 [`TmdbError::Connection`]，否则为 `None`。
    pub async fn get_info(
        &self,
        mtype: Option<MediaType>,
        tmdbid: i64,
        raise_on_connection_error: bool,
    ) -> Result<Option<Record>, TmdbError> {
        let lookup: &[MediaType] = match mtype {
            Some(MediaType::Movie) => &[MediaType::Movie],
            Some(MediaType::Tv) => &[MediaType::Tv],
            _ => &[MediaType::Tv, MediaType::Movie],
        };
        let mut tv_info = None;
        let mut movie_info = None;
        for detail_type in lookup {
            if *detail_type == MediaType::Tv {
                tv_info = self
                    .detail(MediaPath::Tv, tmdbid, raise_on_connection_error)
                    .await?;
            } else {
                movie_info = self
                    .detail(MediaPath::Movie, tmdbid, raise_on_connection_error)
                    .await?;
            }
        }
        let selected = select_info(mtype, tmdbid, tv_info, movie_info);
        Ok(self.project_info(selected))
    }

    async fn detail(
        &self,
        kind: MediaPath,
        tmdbid: i64,
        raise_on_connection_error: bool,
    ) -> Result<Option<Record>, TmdbError> {
        let result = match kind {
            MediaPath::Movie => self.client.movie_details(tmdbid, MOVIE_APPEND).await,
            MediaPath::Tv => self.client.tv_details(tmdbid, TV_APPEND).await,
        };
        match result {
            Ok(Value::Object(info)) => Ok(Some(info)),
            Ok(_) => Ok(Some(Record::new())),
            Err(err) if err.is_connection() && raise_on_connection_error => Err(err),
            Err(err) => {
                tracing::error!("{err}");
                Ok(None)
            }
        }
    }

    /// `_project_info`：补充 `genre_ids`、`names`、`content_rating`、各地区标题，中文语言下更新中文标题。
    fn project_info(&self, info: Option<Record>) -> Option<Record> {
        let mut info = info?;
        if info.is_empty() {
            return Some(info);
        }
        let genre_ids: Vec<Value> = info
            .get("genres")
            .and_then(Value::as_array)
            .map(|genres| {
                genres
                    .iter()
                    .map(|genre| genre.get("id").cloned().unwrap_or(Value::Null))
                    .collect()
            })
            .unwrap_or_default();
        info.insert("genre_ids".to_owned(), Value::Array(genre_ids));
        let names = collect_names(&info);
        info.insert(
            "names".to_owned(),
            Value::Array(names.into_iter().map(Value::String).collect()),
        );
        let rating = content_rating(&info);
        info.insert("content_rating".to_owned(), rating);
        update_extra_title(&mut info);
        if matches!(self.client.language(), "zh" | "zh-CN") {
            let converter = self.converter.clone();
            update_cn_title(&mut info, &|text| converter.to_hans(text));
        }
        Some(info)
    }

    /// `get_tv_season_detail`：季详情，出错时为空对象。
    pub async fn get_tv_season_detail(&self, tmdbid: i64, season: i64) -> Record {
        object_or_empty(
            self.client
                .season_details(tmdbid, season, SEASON_APPEND)
                .await,
        )
    }

    /// `get_tv_episode_detail`：集详情，出错时为空对象。
    pub async fn get_tv_episode_detail(&self, tmdbid: i64, season: i64, episode: i64) -> Record {
        object_or_empty(
            self.client
                .episode_details(tmdbid, season, episode, EPISODE_APPEND)
                .await,
        )
    }

    /// `_build_include_image_language`：`TMDB_LOCALE` 与界面语言的基础语言、`en`、`null`、原始语言，去重。
    #[must_use]
    pub fn include_image_language(&self, original_language: Option<&str>) -> String {
        build_include_image_language(&self.client.config().tmdb_locale, original_language)
    }

    /// `get_movie_images`：电影图片，出错时为空对象。
    pub async fn get_movie_images(&self, tmdbid: i64, original_language: Option<&str>) -> Record {
        let languages = self.include_image_language(original_language);
        object_or_empty(
            self.client
                .images(MediaPath::Movie, tmdbid, Some(&languages))
                .await,
        )
    }

    /// `get_tv_images`：剧集图片，出错时为空对象。
    pub async fn get_tv_images(&self, tmdbid: i64, original_language: Option<&str>) -> Record {
        let languages = self.include_image_language(original_language);
        object_or_empty(
            self.client
                .images(MediaPath::Tv, tmdbid, Some(&languages))
                .await,
        )
    }

    /// `get_movie_similar`：相似电影（第 1 页）。
    pub async fn get_movie_similar(&self, tmdbid: i64) -> Vec<Value> {
        list_or_empty(self.client.similar(MediaPath::Movie, tmdbid, 1).await)
    }

    /// `get_tv_similar`：相似剧集（第 1 页）。
    pub async fn get_tv_similar(&self, tmdbid: i64) -> Vec<Value> {
        list_or_empty(self.client.similar(MediaPath::Tv, tmdbid, 1).await)
    }

    /// `get_movie_recommend`：推荐电影（第 1 页）。
    pub async fn get_movie_recommend(&self, tmdbid: i64) -> Vec<Value> {
        list_or_empty(
            self.client
                .recommendations(MediaPath::Movie, tmdbid, 1)
                .await,
        )
    }

    /// `get_tv_recommend`：推荐剧集（第 1 页）。
    pub async fn get_tv_recommend(&self, tmdbid: i64) -> Vec<Value> {
        list_or_empty(self.client.recommendations(MediaPath::Tv, tmdbid, 1).await)
    }

    /// `get_movie_credits`：电影演员（`cast`），本地按 `page`/`count` 分页（默认 1 与 24）。
    pub async fn get_movie_credits(
        &self,
        tmdbid: i64,
        page: Option<i64>,
        count: Option<i64>,
    ) -> Vec<Value> {
        self.credits(MediaPath::Movie, tmdbid, page, count).await
    }

    /// `get_tv_credits`：剧集演员（`cast`），本地分页。
    pub async fn get_tv_credits(
        &self,
        tmdbid: i64,
        page: Option<i64>,
        count: Option<i64>,
    ) -> Vec<Value> {
        self.credits(MediaPath::Tv, tmdbid, page, count).await
    }

    async fn credits(
        &self,
        kind: MediaPath,
        tmdbid: i64,
        page: Option<i64>,
        count: Option<i64>,
    ) -> Vec<Value> {
        let info = match self.client.credits(kind, tmdbid).await {
            Ok(info) => info,
            Err(err) => {
                tracing::error!("{err}");
                return Vec::new();
            }
        };
        let cast = match info.get("cast") {
            Some(Value::Array(cast)) => cast.clone(),
            _ => return Vec::new(),
        };
        local_page(&cast, page, count)
    }

    /// `get_tv_group_seasons`：剧集组的季列表，同一 `order` 的多条单集并成一集，每季 `episode_number` 从 1 重新编号；出错时为空。
    pub async fn get_tv_group_seasons(&self, group_id: &str) -> Vec<Value> {
        let groups = match self.client.group_episodes(group_id).await {
            Ok(groups) => groups,
            Err(err) => {
                tracing::error!("{err}");
                return Vec::new();
            }
        };
        renumber_group_seasons(&groups).unwrap_or_default()
    }

    /// `get_tv_group_detail`：剧集组中 `order` 等于 `season` 的季，找不到时为空对象。
    pub async fn get_tv_group_detail(&self, group_id: &str, season: i64) -> Record {
        self.get_tv_group_seasons(group_id)
            .await
            .into_iter()
            .filter_map(|group| match group {
                Value::Object(group) => Some(group),
                _ => None,
            })
            .find(|group| group.get("order").and_then(Value::as_i64) == Some(season))
            .unwrap_or_default()
    }

    /// `get_person_detail`：人物详情，出错时为空对象。
    pub async fn get_person_detail(&self, person_id: i64) -> Record {
        object_or_empty(self.client.person_details(person_id, PERSON_APPEND).await)
    }

    /// `get_person_credits`：人物参演作品（电影与剧集 `cast` 合并，按日期倒序），本地分页。
    pub async fn get_person_credits(
        &self,
        person_id: i64,
        page: Option<i64>,
        count: Option<i64>,
    ) -> Vec<Value> {
        let credits = match self.client.person_movie_credits(person_id).await {
            Ok(movies) => self
                .client
                .person_tv_credits(person_id)
                .await
                .map(|tvs| (movies, tvs)),
            Err(err) => Err(err),
        };
        let (movies, tvs) = match credits {
            Ok(credits) => credits,
            Err(err) => {
                tracing::error!("{err}");
                return Vec::new();
            }
        };
        let mut cast: Vec<Value> = Vec::new();
        for credits in [&movies, &tvs] {
            if let Some(Value::Array(items)) = credits.get("cast") {
                cast.extend(items.iter().cloned());
            }
        }
        if cast.is_empty() {
            return Vec::new();
        }
        cast.sort_by_cached_key(|item| {
            let date = item.as_object().map_or_else(
                || "1900-01-01".to_owned(),
                |item| {
                    let release = str_or(item, "release_date", "");
                    if release.is_empty() {
                        str_or(item, "first_air_date", "1900-01-01").to_owned()
                    } else {
                        release.to_owned()
                    }
                },
            );
            std::cmp::Reverse(date)
        });
        local_page(&cast, page, count)
    }
}

/// `_select_info`：按类型取详情并设置 `media_type`，未知类型时检查歧义。
fn select_info(
    mtype: Option<MediaType>,
    tmdbid: i64,
    tv_info: Option<Record>,
    movie_info: Option<Record>,
) -> Option<Record> {
    let fill = |info: Option<Record>, media_type: MediaType| {
        info.map(|mut info| {
            if !info.is_empty() {
                set_media_type(&mut info, media_type);
            }
            info
        })
    };
    match mtype {
        Some(MediaType::Movie) => return fill(movie_info, MediaType::Movie),
        Some(MediaType::Tv) => return fill(tv_info, MediaType::Tv),
        _ => {}
    }
    let tv_found = tv_info.as_ref().is_some_and(|info| !info.is_empty());
    let movie_found = movie_info.as_ref().is_some_and(|info| !info.is_empty());
    match (tv_found, movie_found) {
        (true, true) => {
            tracing::warn!("无法判断tmdb_id:{tmdbid} 是电影还是电视剧");
            None
        }
        (true, false) => fill(tv_info, MediaType::Tv),
        (false, true) => fill(movie_info, MediaType::Movie),
        (false, false) => {
            tracing::warn!("tmdb_id:{tmdbid} 未查询到媒体信息");
            None
        }
    }
}

/// `_build_include_image_language` 的纯函数形式。
#[must_use]
pub fn build_include_image_language(tmdb_locale: &str, original_language: Option<&str>) -> String {
    let mut candidates: Vec<Option<String>> = Vec::new();
    for raw in [tmdb_locale, CURRENT_LOCALE] {
        let text = py_strip(raw);
        if text.is_empty() {
            continue;
        }
        let base = text.split('-').next().unwrap_or("");
        let base = py_strip(base.split('_').next().unwrap_or("")).to_lowercase();
        if !base.is_empty() {
            candidates.push(Some(base));
        }
    }
    candidates.push(Some("en".to_owned()));
    candidates.push(None);
    candidates.push(original_language.map(str::to_owned));
    let mut languages: Vec<String> = Vec::new();
    for candidate in candidates {
        let normalized = match candidate {
            None => "null".to_owned(),
            Some(value) => py_strip(&value).to_owned(),
        };
        if !normalized.is_empty() && !languages.contains(&normalized) {
            languages.push(normalized);
        }
    }
    languages.join(",")
}

/// `_merge_group_episodes`：按单集 `order` 归并同一逻辑集的多条记录，并从 1 重编集号；缺少 `order` 时保持原有顺序。
fn merge_group_episodes(episodes: Vec<Record>) -> Vec<Value> {
    let ordered = episodes
        .iter()
        .all(|episode| episode.get("order").is_some_and(Value::is_i64));
    let groups: Vec<Vec<Record>> = if ordered {
        let mut buckets: BTreeMap<i64, Vec<Record>> = BTreeMap::new();
        for episode in episodes {
            let order = episode.get("order").and_then(Value::as_i64).unwrap_or(0);
            buckets.entry(order).or_default().push(episode);
        }
        buckets.into_values().collect()
    } else {
        episodes.into_iter().map(|episode| vec![episode]).collect()
    };
    groups
        .into_iter()
        .zip(1_i64..)
        .map(|(items, number)| Value::Object(merge_group_episode(&items, number)))
        .collect()
}

/// `_merge_group_episode`：合并同属一个逻辑集的记录，保留首条的字段，合并标题、简介、时长、播出日期与剧照。
fn merge_group_episode(items: &[Record], number: i64) -> Record {
    let mut episode = items.first().cloned().unwrap_or_default();
    episode.insert("episode_number".to_owned(), Value::from(number));
    if items.len() < 2 {
        return episode;
    }
    let texts = |key: &str| -> Vec<String> {
        items
            .iter()
            .filter_map(|item| item.get(key))
            .filter(|value| truthy(Some(value)))
            .map(crate::text::py_str)
            .collect()
    };
    for (key, separator) in [("name", " / "), ("overview", "\n\n")] {
        let mut unique: Vec<String> = Vec::new();
        for text in texts(key) {
            if !unique.contains(&text) {
                unique.push(text);
            }
        }
        if !unique.is_empty() {
            episode.insert(key.to_owned(), Value::from(unique.join(separator)));
        }
    }
    let runtimes: Vec<i64> = items
        .iter()
        .filter_map(|item| item.get("runtime").and_then(Value::as_i64))
        .collect();
    if !runtimes.is_empty() {
        episode.insert(
            "runtime".to_owned(),
            Value::from(runtimes.iter().sum::<i64>()),
        );
    }
    if let Some(date) = texts("air_date").into_iter().min() {
        episode.insert("air_date".to_owned(), Value::from(date));
    }
    if let Some(still) = texts("still_path").into_iter().next() {
        episode.insert("still_path".to_owned(), Value::from(still));
    }
    episode
}

/// 剧集组季集重新编号；结构不符（Python 会抛异常并返回空列表）时为 `None`。
fn renumber_group_seasons(groups: &Value) -> Option<Vec<Value>> {
    let groups = match groups {
        Value::Array(groups) => groups,
        other if !truthy(Some(other)) => return Some(Vec::new()),
        _ => return None,
    };
    let mut out = Vec::with_capacity(groups.len());
    for group in groups {
        let mut group = group.as_object()?.clone();
        let episodes = match group.get("episodes") {
            None => Vec::new(),
            Some(Value::Array(episodes)) => episodes.clone(),
            Some(_) => return None,
        };
        let episodes = episodes
            .into_iter()
            .map(|episode| match episode {
                Value::Object(episode) => Some(episode),
                _ => None,
            })
            .collect::<Option<Vec<Record>>>()?;
        let renumbered = merge_group_episodes(episodes);
        group.insert("episodes".to_owned(), Value::Array(renumbered));
        out.push(Value::Object(group));
    }
    Some(out)
}

/// 本地分页 `cast[(page-1)*count : page*count]`。
fn local_page(items: &[Value], page: Option<i64>, count: Option<i64>) -> Vec<Value> {
    let page = page.unwrap_or(1);
    let count = count.unwrap_or(24);
    py_slice(
        items,
        page.saturating_sub(1).saturating_mul(count),
        page.saturating_mul(count),
    )
}

/// 结果数组中的对象条目（非数组为空，非对象条目忽略）。
fn records(value: &Value) -> Vec<Record> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default()
}

/// 结果数组（非数组为空）。
fn values(value: Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items,
        _ => Vec::new(),
    }
}

fn with_media_type(mut items: Vec<Record>, media_type: MediaType) -> Vec<Record> {
    for item in &mut items {
        set_media_type(item, media_type);
    }
    items
}

fn object_or_empty(result: Result<Value, TmdbError>) -> Record {
    match result {
        Ok(Value::Object(map)) => map,
        Ok(_) => Record::new(),
        Err(err) => {
            tracing::error!("{err}");
            Record::new()
        }
    }
}

fn list_or_empty(result: Result<Value, TmdbError>) -> Vec<Value> {
    match result {
        Ok(value) => values(value),
        Err(err) => {
            tracing::error!("{err}");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::renumber_group_seasons;

    #[test]
    fn group_episodes_with_the_same_order_become_one() {
        let groups = json!([{"order": 1, "episodes": [
            {"id": 3, "order": 1, "name": "下集", "runtime": 30, "air_date": "2024-01-08"},
            {"id": 1, "order": 0, "name": "上", "overview": "甲", "runtime": 20,
             "air_date": "2024-01-02", "still_path": null},
            {"id": 2, "order": 0, "name": "中", "overview": "甲", "runtime": 25,
             "air_date": "2024-01-01", "still_path": "/s.jpg"},
        ]}]);
        let seasons = renumber_group_seasons(&groups).unwrap();
        assert_eq!(
            seasons[0]["episodes"],
            json!([
                {"id": 1, "order": 0, "name": "上 / 中", "overview": "甲", "runtime": 45,
                 "air_date": "2024-01-01", "still_path": "/s.jpg", "episode_number": 1},
                {"id": 3, "order": 1, "name": "下集", "runtime": 30, "air_date": "2024-01-08",
                 "episode_number": 2},
            ])
        );
        // 有单集缺少次序时不归并，按原顺序编号
        let groups = json!([{"order": 1, "episodes": [{"id": 2, "order": 0}, {"id": 1}]}]);
        let seasons = renumber_group_seasons(&groups).unwrap();
        let ids: Vec<&Value> = seasons[0]["episodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|episode| &episode["id"])
            .collect();
        assert_eq!(ids, [&json!(2), &json!(1)]);
    }
}
