//! 媒体查询接口（工单 #77；Python `app/api/endpoints/media.py`）。
//!
//! | 路径（`{API_V1_STR}` 下） | 鉴权 | 说明 |
//! |---|---|---|
//! | `GET /media/source` | 令牌 | 启用模块提供的内置媒体来源 |
//! | `GET /media/search` | 令牌 | 按标题或名称搜索媒体、合集与人物 |
//! | `GET /media/{media_id}` | 令牌 | 按来源与编号查询详情 |
//! | `GET /media/seasons` | 令牌 | 按来源与编号，或按标题查询季信息 |
//! | `GET /media/groups/{tmdbid}`、`/media/group/seasons/{episode_group}` | 令牌 | TMDB 剧集组与各组集数 |
//! | `GET /media/mapping` | 用户 | 查询已知的 TMDB 共享关系 |
//! | `POST /media/mapping/match` | 用户 | 按需查找 TMDB 关系 |
//! | `POST /media/status` | 用户 | 批量查询入库与订阅状态，最多 50 项 |
//!
//! 分类相关的 `/media/category`、`/media/category/config` 与 `/media/classification/*` 见
//! [`super::classification`]。插件来源尚未移植：按没有插件时处理，插件来源的编号识别不到结果。

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use mp_media::text::{parse_py_int, py_slice};
use mp_meta::MediaType;
use mp_recognize::identity::{self, TMDB, resolve_explicit};
use mp_recognize::mapping::lookup::LookupError;
use mp_recognize::{MappingKind, MediaInfo, MediaMapping, MediaMappingQuery, SearchSources};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::catalog;
use crate::media::MediaCatalog;
use crate::media_schema;
use crate::query::{Kind, PAGINATION, Param, expected_values};
use crate::recognize::MetaQuery;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode, ValidationIssue};
use crate::routes::download_submit::{Fields, finish};
use crate::routes::history::content_type;
use crate::routes::media_status::status;
use crate::routes::system::module_states;
use crate::routes::transfer::{MEDIA_SOURCES, media_source};

/// 搜索结果的默认页码与条数。
const SEARCH_PAGE: i64 = 1;
const SEARCH_COUNT: i64 = 8;
/// 来源不在 `SEARCH_SOURCE` 里的搜索结果的排序位置。
const UNLISTED_SOURCE_ORDER: usize = 4;
/// 共享关系原生编号的最大字符数。
const MAPPING_ID_LENGTH: usize = 256;
const MAPPING_KINDS: &[&str] = &["movie", "tv"];
const MAPPING_SOURCE_ERROR: &str = "仅支持非 TMDB 来源到 TMDB 的关系";
const MAPPING_ID_ERROR: &str = "媒体 ID 无效";

/// 登记的路由；通配的详情路径见 [`detail_routes`]。
pub fn routes() -> Vec<Route> {
    const MAPPING: &[Param] = &[
        Param {
            name: "media_source",
            kind: Kind::CheckedEnum {
                members: MEDIA_SOURCES,
                normalize: mapping_source,
                message: MAPPING_SOURCE_ERROR,
            },
            required: true,
        },
        Param {
            name: "media_id",
            kind: Kind::Trimmed {
                max_length: MAPPING_ID_LENGTH,
                rejected: ("0", MAPPING_ID_ERROR),
            },
            required: true,
        },
        Param::literal("type", MAPPING_KINDS),
        Param::int_range("season", Some(0), Some(10_000)),
    ];
    const SEARCH: &[Param] = &[
        Param::required_str("title"),
        Param::str("type"),
        Param::int("page"),
        Param::int("count"),
        Param::enum_list("media_source", MEDIA_SOURCES, media_source),
    ];
    const SEASONS: &[Param] = &[
        Param::enumeration("media_source", MEDIA_SOURCES, media_source),
        Param::str("media_id"),
        Param::str("title"),
        Param::str("year"),
        Param::int("season"),
        Param::PAGE,
        Param::COUNT,
    ];
    const USER: Guard = Guard::ActiveUser;
    const TOKEN: Guard = Guard::Token;
    vec![
        route(Method::GET, "/media/mapping", USER, MAPPING, get(mapping)).closed_query(),
        route(
            Method::POST,
            "/media/mapping/match",
            USER,
            &[],
            post(match_mapping),
        ),
        route(Method::POST, "/media/status", USER, &[], post(status)).collection(
            CollectionMode::Plain {
                page: None,
                count: None,
            },
        ),
        route(Method::GET, "/media/search", TOKEN, SEARCH, get(search)).collection(
            CollectionMode::Plain {
                page: Some(SEARCH_PAGE),
                count: Some(SEARCH_COUNT),
            },
        ),
        route(Method::GET, "/media/source", TOKEN, PAGINATION, get(source))
            .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/media/group/seasons/{episode_group}",
            TOKEN,
            PAGINATION,
            get(group_seasons),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/media/groups/{tmdbid}",
            TOKEN,
            PAGINATION,
            get(groups),
        )
        .collection(CollectionMode::Optional)
        .path_int("tmdbid"),
        route(Method::GET, "/media/seasons", TOKEN, SEASONS, get(seasons))
            .collection(CollectionMode::Optional),
    ]
}

/// 详情路径 `/media/{media_id}`，排在所有 `/media/…` 固定路径之后登记。
pub fn detail_routes() -> Vec<Route> {
    const DETAIL: &[Param] = &[
        Param::enumeration("media_source", MEDIA_SOURCES, media_source).required(),
        Param::required_str("type_name"),
    ];
    vec![
        route(
            Method::GET,
            "/media/{media_id}",
            Guard::Token,
            DETAIL,
            get(detail),
        )
        .also_at(&["/media/status"]),
    ]
}

fn collection(ctx: &Ctx, items: Vec<Value>) -> Response {
    response::collection(&ctx.query, CollectionMode::Optional, items, None)
}

/// 响应模型校验失败（Python `ResponseValidationError`）为 500。
fn schema_error(error: impl std::fmt::Display) -> ApiError {
    ApiError::internal(&format!("响应模型校验失败：{error}"))
}

fn internal(error: impl std::fmt::Display) -> ApiError {
    ApiError::internal(&error)
}

/// `GET /media/source`：启用模块提供的内置媒体来源（插件来源尚未移植）。
async fn source(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let active: Vec<String> = module_states(&service)
        .await?
        .into_iter()
        .filter(|module| module.active)
        .filter_map(|module| module.spec["id"].as_str().map(str::to_owned))
        .collect();
    let modules = catalog::builtin_media_source_modules();
    let items: Vec<Value> = catalog::builtin_media_sources()
        .iter()
        .filter(|source| {
            source["media_source"]
                .as_str()
                .and_then(|key| modules.get(key))
                .and_then(Value::as_str)
                .is_some_and(|module| active.iter().any(|id| id == module))
        })
        .cloned()
        .collect();
    Ok(collection(&ctx, items))
}

// ---------------------------------------------------------------------------
// 搜索与详情
// ---------------------------------------------------------------------------

/// 搜索结果：响应内容，以及尚未校验的媒体信息。
enum Found {
    Media(MediaInfo),
    Person(Value),
}

impl Found {
    /// 排序用的来源。
    fn source(&self) -> &str {
        let source = match self {
            Self::Media(media) => media.get("media_source"),
            Self::Person(person) => person.get("source"),
        };
        source.and_then(Value::as_str).unwrap_or_default()
    }

    fn render(&self) -> Result<Value, ApiError> {
        match self {
            Self::Media(media) => media_schema::media(media).map_err(schema_error),
            Self::Person(person) => Ok(person.clone()),
        }
    }
}

/// `GET /media/search`：`type` 为 `media`、`collection`，其他取值都按人物搜索。
async fn search(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let media_catalog = state.media_catalog()?;
    let configured = state.auth()?.settings().search_source.clone();
    let title = ctx.query.str("title").unwrap_or_default();
    let mut requested: Vec<String> = Vec::new();
    for source in ctx.query.list("media_source").unwrap_or_default() {
        if !requested.contains(source) {
            requested.push(source.clone());
        }
    }
    let sources = SearchSources {
        requested: &requested,
        configured: &configured,
    };
    let media = |items: Vec<MediaInfo>| items.into_iter().map(Found::Media).collect();
    let mut found: Vec<Found> = match ctx.query.str("type").unwrap_or("media") {
        "media" => media(
            media_catalog
                .search_medias(title, sources)
                .await
                .map_err(internal)?,
        ),
        "collection" => media(media_catalog.search_collections(title, sources).await),
        _ => search_persons(media_catalog.as_ref(), title, sources).await,
    };
    let order: HashMap<&str, usize> = configured
        .split(',')
        .enumerate()
        .map(|(index, source)| (source, index))
        .collect();
    found.sort_by_key(|item| {
        order
            .get(item.source())
            .copied()
            .unwrap_or(UNLISTED_SOURCE_ORDER)
    });
    let page = ctx.query.int("page").unwrap_or(SEARCH_PAGE);
    let count = ctx.query.int("count").unwrap_or(SEARCH_COUNT);
    let indexes: Vec<usize> = (0..found.len()).collect();
    let items = py_slice(
        &indexes,
        page.saturating_sub(1).saturating_mul(count),
        page.saturating_mul(count),
    )
    .into_iter()
    .map(|index| found[index].render())
    .collect::<Result<Vec<_>, _>>()?;
    let mode = CollectionMode::Plain {
        page: Some(SEARCH_PAGE),
        count: Some(SEARCH_COUNT),
    };
    Ok(response::collection(&ctx.query, mode, items, None))
}

/// 人物按来源分组校验：来源内有一人不符合模型时，该来源整组没有结果。
async fn search_persons(
    media_catalog: &dyn MediaCatalog,
    name: &str,
    sources: SearchSources<'_>,
) -> Vec<Found> {
    let mut found = Vec::new();
    for group in media_catalog.search_persons(name, sources).await {
        match group.persons.iter().map(media_schema::person).collect() {
            Ok(persons) => found.extend(Vec::<Value>::into_iter(persons).map(Found::Person)),
            Err::<_, String>(error) => {
                tracing::error!(
                    "运行模块 {}.async_search_persons 出错：{error}",
                    group.module
                );
            }
        }
    }
    found
}

/// `GET /media/{media_id}`：识别不到时返回空的媒体信息。
async fn detail(
    State(state): State<AppState>,
    media_id: Option<Path<String>>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    // 挂在固定路径 `/media/status` 上时没有路径参数。
    let media_id = media_id.map_or_else(|| "status".to_owned(), |Path(media_id)| media_id);
    let type_name = ctx.query.str("type_name").unwrap_or_default();
    let kind = identity::type_from_agent(type_name)
        .or_else(|| MediaType::from_zh(type_name))
        .ok_or_else(|| internal(format!("无效的媒体类型 {type_name:?}")))?;
    let Some((source, media_id)) = resolve_explicit(ctx.query.str("media_source"), Some(&media_id))
    else {
        return Ok(response::ok(media_schema::empty_media()));
    };
    let media_catalog = state.media_catalog()?;
    let media = media_catalog
        .recognize(&source, &media_id, kind, true)
        .await
        .map_err(internal)?;
    let Some(mut media) = media else {
        return Ok(response::ok(media_schema::empty_media()));
    };
    media_catalog.obtain_images(&mut media).await;
    Ok(response::ok(
        media_schema::media(&media).map_err(schema_error)?,
    ))
}

// ---------------------------------------------------------------------------
// 季与剧集组
// ---------------------------------------------------------------------------

/// `GET /media/group/seasons/{episode_group}`：剧集组各组的名称、集数与首集播出日期。
async fn group_seasons(
    State(state): State<AppState>,
    Path(group): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let Some((_, group_id)) = resolve_explicit(Some(TMDB), Some(&group)) else {
        return Ok(collection(&ctx, Vec::new()));
    };
    let groups = state.media_catalog()?.tmdb_group_seasons(&group_id).await;
    let seasons = groups.iter().map(|group| {
        let episodes = group.get("episodes").and_then(Value::as_array);
        let first = episodes.and_then(|episodes| episodes.first());
        tmdb_season(&json!({
            "season_number": group.get("order"),
            "name": group.get("name"),
            "episode_count": episodes.map_or(0, Vec::len),
            "air_date": first.and_then(|episode| episode.get("air_date")),
        }))
    });
    Ok(collection(
        &ctx,
        module_seasons("async_tmdb_group_seasons", seasons.collect()),
    ))
}

/// 先收窄为 `TmdbSeason`，再补成响应的 `MediaSeason`。
fn tmdb_season(season: &Value) -> Result<Value, String> {
    let season = season.as_object().ok_or("季信息不是对象")?;
    media_schema::season(&media_schema::tmdb_season(season)?)
}

/// TMDB 模块内构造季信息失败时只记日志，视为没有结果。
fn module_seasons(method: &str, seasons: Result<Vec<Value>, String>) -> Vec<Value> {
    seasons.unwrap_or_else(|error| {
        tracing::error!("运行模块 TheMovieDbModule.{method} 出错：{error}");
        Vec::new()
    })
}

/// `GET /media/groups/{tmdbid}`：电视剧详情里的剧集组。
async fn groups(
    State(state): State<AppState>,
    Path(tmdbid): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let tmdbid = crate::registry::path_int("tmdbid", &tmdbid)
        .map_err(|issue| ApiError::validation(vec![issue]))?;
    if tmdbid == 0 {
        return Ok(collection(&ctx, Vec::new()));
    }
    let media = state
        .media_catalog()?
        .recognize(TMDB, &tmdbid.to_string(), MediaType::Tv, true)
        .await
        .map_err(internal)?;
    let groups = match media.as_ref().and_then(|media| media.get("episode_groups")) {
        Some(groups) => media_schema::episode_groups(groups).map_err(schema_error)?,
        None => Vec::new(),
    };
    Ok(collection(&ctx, groups))
}

/// TMDB 的季列表；查不到时为 `None`，有结果但没有指定的季时为空列表。
async fn tmdb_seasons(
    media_catalog: &dyn MediaCatalog,
    media_id: &str,
    season: Option<i64>,
) -> Result<Option<Vec<Value>>, ApiError> {
    let tmdb_id = parse_py_int(media_id).ok_or_else(|| internal("TMDB 标识超出范围"))?;
    let seasons = media_catalog.tmdb_seasons(tmdb_id).await;
    let seasons = seasons
        .into_iter()
        .map(|season| tmdb_season(&Value::Object(season)))
        .collect();
    let mut seasons = module_seasons("async_tmdb_seasons", seasons);
    if seasons.is_empty() {
        return Ok(None);
    }
    if let Some(season) = season {
        seasons.retain(|item| item["season_number"] == json!(season));
    }
    Ok(Some(seasons))
}

/// Python `str.isdigit()`（只认十进制数字）。
fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.chars().all(char::is_numeric)
}

/// `GET /media/seasons`：给出来源或编号时只按身份查询，不再按标题查找，避免其他来源的信息替换主身份。
async fn seasons(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let season = ctx.query.int("season");
    let (source, media_id) = (ctx.query.str("media_source"), ctx.query.str("media_id"));
    let items = if source.is_some() || media_id.is_some() {
        match resolve_explicit(source, media_id) {
            Some((source, media_id)) => {
                seasons_by_identity(&state, &source, &media_id, season).await?
            }
            None => Vec::new(),
        }
    } else {
        match ctx.query.str("title").filter(|title| !title.is_empty()) {
            Some(title) => seasons_by_title(&state, title, ctx.query.str("year"), season).await?,
            None => Vec::new(),
        }
    };
    Ok(collection(&ctx, items))
}

async fn seasons_by_identity(
    state: &AppState,
    source: &str,
    media_id: &str,
    season: Option<i64>,
) -> Result<Vec<Value>, ApiError> {
    let media_catalog = state.media_catalog()?;
    if source == TMDB && is_digits(media_id) {
        let seasons = tmdb_seasons(media_catalog.as_ref(), media_id, season).await?;
        return Ok(seasons.unwrap_or_default());
    }
    let media = media_catalog
        .recognize(source, media_id, MediaType::Tv, false)
        .await
        .map_err(internal)?;
    media.map_or_else(|| Ok(Vec::new()), |media| media_seasons(&media, season))
}

async fn seasons_by_title(
    state: &AppState,
    title: &str,
    year: Option<&str>,
    season: Option<i64>,
) -> Result<Vec<Value>, ApiError> {
    let recognizer = state.recognizer(&state.auth()?);
    let mut meta = mp_meta::parse_metainfo(title, None, None, &recognizer.parse_options());
    if let Some(year) = year.filter(|year| !year.is_empty()) {
        meta.year = Some(year.to_owned());
    }
    meta.media_type = MediaType::Tv;
    let media = recognizer
        .recognize_by_meta(&mut meta, MetaQuery::default())
        .await
        .map_err(internal)?;
    let Some(media) = media else {
        return Ok(Vec::new());
    };
    let identity = resolve_explicit(
        media.get("media_source").and_then(Value::as_str),
        media.get("media_id").and_then(Value::as_str),
    );
    if let Some((source, media_id)) = identity
        && source == TMDB
        && is_digits(&media_id)
        && let Some(seasons) =
            tmdb_seasons(state.media_catalog()?.as_ref(), &media_id, season).await?
    {
        return Ok(seasons);
    }
    media_seasons(&media, season)
}

/// 媒体信息转换为季信息：优先取季详情，其次按各季集列表、指定的季或当前季推出。
fn media_seasons(media: &MediaInfo, season: Option<i64>) -> Result<Vec<Value>, ApiError> {
    let get = |name: &str| media.get(name).cloned().unwrap_or(Value::Null);
    let details = get("season_info");
    let poster = get("poster_path");
    let mut items = Vec::new();
    for detail in details.as_array().into_iter().flatten() {
        let field = |name: &str| detail.get(name).cloned().unwrap_or(Value::Null);
        let number = field("season_number");
        if season.is_some_and(|season| number != json!(season)) {
            continue;
        }
        let own_poster = Some(field("poster_path")).filter(mp_auth::lax::py_truthy);
        items.push(json!({
            "air_date": field("air_date"),
            "episode_count": field("episode_count"),
            "name": field("name"),
            "overview": field("overview"),
            "poster_path": own_poster.unwrap_or_else(|| poster.clone()),
            "season_number": number,
            "vote_average": field("vote_average"),
        }));
    }
    if items.is_empty() {
        let episodes = get("seasons");
        let mut numbers: Vec<i64> = match season {
            Some(season) => vec![season],
            None => episodes
                .as_object()
                .into_iter()
                .flat_map(Map::keys)
                .filter_map(|number| number.parse().ok())
                .collect(),
        };
        numbers.sort_unstable();
        if numbers.is_empty() {
            numbers.push(get("season").as_i64().filter(|n| *n != 0).unwrap_or(1));
        }
        items.extend(numbers.into_iter().map(|number| {
            let known = episodes
                .get(number.to_string())
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            json!({
                "season_number": number,
                "poster_path": poster,
                "name": format!("第 {number} 季"),
                "air_date": get("release_date"),
                "overview": get("overview"),
                "vote_average": get("vote_average"),
                "episode_count": if known > 0 { json!(known) } else { get("number_of_episodes") },
            })
        }));
    }
    items
        .iter()
        .map(|item| media_schema::season(item).map_err(schema_error))
        .collect()
}

// ---------------------------------------------------------------------------
// TMDB 共享关系
// ---------------------------------------------------------------------------

/// 非 TMDB 的规范来源。
fn mapping_source(raw: &str) -> Option<String> {
    identity::normalize_source(raw).filter(|source| source != TMDB)
}

/// `GET /media/mapping`：只查缓存与共享服务的已有关系，不匹配名称；未命中、未启用或服务故障都为 `null`。
async fn mapping(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let query = MediaMappingQuery::new(
        ctx.query.str("media_source").unwrap_or_default(),
        ctx.query.str("media_id").unwrap_or_default(),
        ctx.query.str("type").and_then(MappingKind::parse),
        ctx.query.int("season"),
    )
    .ok_or_else(|| internal("共享关系查询参数无效"))?;
    let found = match state.media_mapping() {
        Some(port) => port.query(&query).await,
        None => None,
    };
    Ok(response::ok(mapping_value(found.as_ref())))
}

fn mapping_value(mapping: Option<&MediaMapping>) -> Value {
    mapping.map_or(Value::Null, MediaMapping::to_value)
}

/// `POST /media/mapping/match`：没有已知关系时执行与订阅相同的转换，并把结果写回共享服务。
async fn match_mapping(
    State(state): State<AppState>,
    _ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let query = match_query(&headers, &body)?;
    let failed = |status, message: &str| Err(ApiError::new(status, message));
    let Some(lookup) = state.media_mapping_lookup() else {
        return failed(StatusCode::SERVICE_UNAVAILABLE, "TMDB 链接查找服务尚未就绪");
    };
    match lookup.lookup(&query).await {
        Ok(found) => Ok(response::ok(mapping_value(found.as_ref()))),
        Err(LookupError::Busy) => failed(
            StatusCode::TOO_MANY_REQUESTS,
            "同时查找的条目过多，请稍后重试",
        ),
        Err(LookupError::Failed) => {
            failed(StatusCode::BAD_GATEWAY, "查找 TMDB 链接失败，请稍后重试")
        }
        Err(LookupError::Unavailable) => {
            failed(StatusCode::SERVICE_UNAVAILABLE, "TMDB 链接查找服务暂不可用")
        }
    }
}

/// `MediaMappingMatchQuery` 请求体。
fn match_query(headers: &HeaderMap, body: &Bytes) -> Result<MediaMappingQuery, ApiError> {
    const FIELDS: [&str; 4] = ["media_source", "media_id", "type", "season"];
    let mut parsed = response::Fields::parse_json_body(body, content_type(headers));
    if !parsed.body_ok() {
        return Err(ApiError::validation(parsed.issues));
    }
    let object = parsed.object().clone();
    let mut fields = Fields {
        object: &object,
        location: vec![json!("body")],
        issues: &mut parsed.issues,
    };
    let source = match object.get("media_source") {
        None => {
            fields.issue("media_source", "Field required", "missing");
            None
        }
        Some(value) => {
            let source = value.as_str().and_then(mapping_source);
            if source.is_none() {
                let message = format!("Value error, {MAPPING_SOURCE_ERROR}");
                fields.issue("media_source", message, "value_error");
            }
            source
        }
    };
    let media_id = match_id(&mut fields);
    let kind = match object.get("type") {
        None => {
            fields.issue("type", "Field required", "missing");
            None
        }
        Some(value) => {
            let kind = value.as_str().and_then(MappingKind::parse);
            if kind.is_none() {
                let message = format!("Input should be {}", expected_values(MAPPING_KINDS));
                fields.issue("type", message, "literal_error");
            }
            kind
        }
    };
    let season = fields.int("season", Value::Null).as_i64();
    if season.is_some_and(|season| season < 0) {
        let message = "Input should be greater than or equal to 0";
        fields.issue("season", message, "greater_than_equal");
    }
    if season.is_some_and(|season| season > 10_000) {
        let message = "Input should be less than or equal to 10000";
        fields.issue("season", message, "less_than_equal");
    }
    for name in object
        .keys()
        .filter(|name| !FIELDS.contains(&name.as_str()))
    {
        fields.issue(name, "Extra inputs are not permitted", "extra_forbidden");
    }
    finish(parsed.issues)?;
    if kind == Some(MappingKind::Movie) && season.is_some() {
        return Err(ApiError::validation(vec![ValidationIssue::new(
            &["body"],
            "Value error, 电影来源不能指定季号",
            "value_error",
        )]));
    }
    source
        .zip(media_id)
        .and_then(|(source, id)| MediaMappingQuery::new(&source, &id, kind, season))
        .ok_or_else(|| internal("共享关系查询参数无效"))
}

fn match_id(fields: &mut Fields<'_>) -> Option<String> {
    let Some(value) = fields.object.get("media_id") else {
        fields.issue("media_id", "Field required", "missing");
        return None;
    };
    let Some(text) = value.as_str().map(str::trim) else {
        fields.issue("media_id", "Input should be a valid string", "string_type");
        return None;
    };
    let (message, kind) = if text.is_empty() {
        (
            "String should have at least 1 character".to_owned(),
            "string_too_short",
        )
    } else if text.chars().count() > MAPPING_ID_LENGTH {
        (
            format!("String should have at most {MAPPING_ID_LENGTH} characters"),
            "string_too_long",
        )
    } else if text == "0" {
        (format!("Value error, {MAPPING_ID_ERROR}"), "value_error")
    } else {
        return Some(text.to_owned());
    };
    fields.issue("media_id", message, kind);
    None
}
