//! `/mediaserver` 接口（工单 #76；Python `app/api/endpoints/mediaserver.py`），全部要求令牌（`verify_token`）。
//!
//! | 路径（`{API_V1_STR}` 下） | 说明 |
//! |---|---|
//! | `GET /mediaserver/clients` | 已启用的媒体服务器名称与类型 |
//! | `GET /mediaserver/library` | 媒体库列表 |
//! | `GET /mediaserver/latest` | 最新入库；带 `page` 时按 `count` 切片，最多 200 条 |
//! | `GET /mediaserver/playing` | 继续观看 |
//! | `GET /mediaserver/episodes` | 电视剧全部已入库单集的条目编号 |
//! | `GET /mediaserver/exists` | 条目缓存中是否存在 |
//! | `POST /mediaserver/exists_remote` | 媒体服务器或本地媒体库中已存在的季集 |
//! | `POST /mediaserver/notexists` | 缺失的电影或季集 |
//!
//! 媒体库、最新入库与继续观看按令牌里的用户名读取同名媒体服务器用户的内容；服务器请求失败为 502。图片地址带代理
//! 签名（`#mp_sig=…&mp_purpose=image-proxy`）。
//!
//! 请求体只校验对象形状与媒体身份，其余字段宽松转换（与 `/download/` 相同）。查询参数与请求体同时非法时，422 只列出
//! 查询参数的错误（Python 一并列出）。

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use mp_auth::service::AuthService;
use mp_download::batch::selection::NotExistMediaInfo;
use mp_download::existence::{
    ItemQuery, MediaServerItemCache, NoExistsOptions, get_no_exists_info,
};
use mp_download::records::build_media_key;
use mp_library::MediaServerChain;
use mp_mediaserver::{MediaServerField, MediaServerQueryOptions};
use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::extract::TokenAuth;
use crate::query::{PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode};
use crate::routes::download_submit::{finish, media_model};
use crate::routes::history::json_object;
use crate::routes::system::system_config;
use crate::routes::transfer::{MEDIA_SOURCES, media_source};

/// 最新入库的默认条数。
const LATEST_COUNT: i64 = 20;
/// 继续观看的默认条数。
const PLAYING_COUNT: i64 = 12;
/// 最新入库分页的单页上限。
const LATEST_PAGE_LIMIT: i64 = 50;
/// 最新入库分页能翻到的总条数。
const LATEST_TOTAL_LIMIT: i64 = 200;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const EPISODES: &[Param] = &[Param::required_str("itemid"), Param::str("server")];
    const EXISTS: &[Param] = &[
        Param::str("title"),
        Param::str("year"),
        Param::str("mtype"),
        Param::enumeration("media_source", MEDIA_SOURCES, media_source),
        Param::str("media_id"),
        Param::int("season"),
    ];
    const LATEST: &[Param] = &[
        Param::required_str("server"),
        Param::int("count"),
        Param::int("page"),
    ];
    const PLAYING: &[Param] = &[Param::required_str("server"), Param::int("count")];
    const LIBRARY: &[Param] = &[
        Param::required_str("server"),
        Param::bool("hidden"),
        Param::PAGE,
        Param::COUNT,
    ];
    let token = Guard::Token;
    vec![
        route(
            Method::GET,
            "/mediaserver/episodes",
            token,
            EPISODES,
            get(episodes),
        ),
        route(
            Method::GET,
            "/mediaserver/exists",
            token,
            EXISTS,
            get(exists),
        ),
        route(
            Method::POST,
            "/mediaserver/exists_remote",
            token,
            &[],
            post(exists_remote),
        ),
        route(
            Method::POST,
            "/mediaserver/notexists",
            token,
            PAGINATION,
            post(not_exists),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/mediaserver/latest",
            token,
            LATEST,
            get(latest),
        )
        .collection(CollectionMode::Plain {
            page: None,
            count: Some(LATEST_COUNT),
        }),
        route(
            Method::GET,
            "/mediaserver/playing",
            token,
            PLAYING,
            get(playing),
        )
        .collection(CollectionMode::Plain {
            page: None,
            count: Some(PLAYING_COUNT),
        }),
        route(
            Method::GET,
            "/mediaserver/library",
            token,
            LIBRARY,
            get(library),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/mediaserver/clients",
            token,
            PAGINATION,
            get(clients),
        )
        .collection(CollectionMode::Optional),
    ]
}

/// 当前请求的媒体服务器处理链。
async fn chain(state: &AppState) -> Result<MediaServerChain, ApiError> {
    let service = state.auth()?;
    let secret = service.settings().resource_secret_key.clone();
    Ok(MediaServerChain::new(
        state.mediaserver(&service).await?,
        secret,
    ))
}

/// `_require_mediaserver_result`：没有结果是服务器请求失败，空列表是成功。
fn required<T: Serialize>(items: Option<Vec<T>>) -> Result<Vec<Value>, ApiError> {
    let items =
        items.ok_or_else(|| ApiError::new(StatusCode::BAD_GATEWAY, "媒体服务器请求失败"))?;
    items
        .iter()
        .map(|item| serde_json::to_value(item).map_err(|e| ApiError::internal(&e)))
        .collect()
}

fn server(ctx: &Ctx) -> &str {
    ctx.query.str("server").unwrap_or_default()
}

/// `GET /mediaserver/episodes`。
async fn episodes(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let chain = chain(&state).await?;
    let itemid = ctx.query.str("itemid").unwrap_or_default();
    let basic = MediaServerQueryOptions::with_only([]);
    let (server, item) = chain
        .find_item(itemid, ctx.query.str("server"), Some(&basic))
        .await
        .ok_or_else(|| ApiError::not_found("未找到已入库电视剧"))?;
    let item_id = item
        .item_id
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| itemid.to_owned());
    let seasons = chain
        .episodes(&server, &item_id, Some(&basic))
        .await
        .ok_or_else(|| ApiError::new(StatusCode::BAD_GATEWAY, "媒体服务器剧集查询失败"))?;
    let mut data = Map::new();
    for info in seasons {
        let Some(season) = info.season else {
            continue;
        };
        let existing = info.episodes.unwrap_or_default();
        let available: Map<String, Value> = chain
            .season_episode_ids(&server, &item_id, season)
            .await
            .into_iter()
            .filter(|(episode, id)| {
                !id.is_empty() && (existing.is_empty() || existing.contains(episode))
            })
            .map(|(episode, id)| (episode.to_string(), Value::String(id)))
            .collect();
        if !available.is_empty() {
            data.insert(season.to_string(), Value::Object(available));
        }
    }
    Ok(response::ok(Value::Object(data)))
}

/// `GET /mediaserver/exists`：查条目缓存。
async fn exists(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let text = |name: &str| ctx.query.str(name).map(str::to_owned);
    let present = |value: &Option<String>| value.as_ref().is_some_and(|v| !v.is_empty());
    let (media_source, media_id) = (text("media_source"), text("media_id"));
    if present(&media_source) != present(&media_id) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "media_source 和 media_id 必须同时提供",
        ));
    }
    let meta = text("title").filter(|t| !t.is_empty()).map(|title| {
        let options = state.recognizer(&service).parse_options();
        mp_meta::parse_metainfo(&title, None, None, &options)
    });
    let query = ItemQuery {
        server: None,
        mtype: text("mtype"),
        title: meta.as_ref().map(mp_meta::MetaInfo::name),
        year: text("year"),
        media_source,
        media_id,
        season: ctx
            .query
            .int("season")
            .or_else(|| meta.as_ref().and_then(|meta| meta.begin_season)),
    };
    let found = MediaServerItemCache::new(service.pool().clone())
        .get_item_ref(&query)
        .await?;
    let mut item = Map::new();
    if let Some(found) = found.filter(|found| !found.item_id.is_empty()) {
        item.insert("id".into(), json!(found.item_id));
        if !found.server.is_empty() {
            item.insert("server".into(), json!(found.server));
        }
    }
    Ok(response::ok(json!({ "item": item })))
}

/// 整个请求体是媒体信息的 `model_dump()`。
fn media_body(headers: &HeaderMap, body: &Bytes) -> Result<Map<String, Value>, ApiError> {
    let object = json_object(headers, body)?;
    let mut issues = Vec::new();
    let media = media_model(&object, None, &mut issues);
    finish(issues)?;
    media.ok_or_else(|| ApiError::internal(&"请求体无效"))
}

/// `POST /mediaserver/exists_remote`：已存在的季集。
async fn exists_remote(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let media_in = media_body(&headers, &body)?;
    let media = MediaInfo::from_dict(&media_in).map_err(|e| ApiError::internal(&e.0))?;
    let found = state
        .existence(&service)
        .await?
        .find(&media, None, None, false)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let mut data = Map::new();
    if let Some(found) = found {
        if let Some(season) = media_in.get("season").and_then(Value::as_i64) {
            let episodes = found.seasons.get(&season).cloned().unwrap_or_default();
            data.insert(season.to_string(), json!(episodes));
        } else {
            data.extend(
                found
                    .seasons
                    .into_iter()
                    .map(|(season, episodes)| (season.to_string(), json!(episodes))),
            );
        }
    }
    Ok(response::ok(Value::Object(data)))
}

fn missing_value(info: &NotExistMediaInfo) -> Value {
    json!({
        "season": info.season,
        "episodes": info.episodes,
        "total_episode": info.total_episode,
        "start_episode": info.start_episode,
        "require_complete_coverage": info.require_complete_coverage,
    })
}

/// 请求里的媒体类型：兼容英文 `movie`/`tv`；无效值为 500（Python `MediaType(value)` 抛 `ValueError`）。
fn requested_type(media_in: &Map<String, Value>) -> Result<Option<MediaType>, ApiError> {
    let Some(raw) = media_in
        .get("type")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return Ok(None);
    };
    match mp_history::py::strip(raw).to_lowercase().as_str() {
        "movie" => Ok(Some(MediaType::Movie)),
        "tv" => Ok(Some(MediaType::Tv)),
        _ => MediaType::from_zh(raw)
            .map(Some)
            .ok_or_else(|| ApiError::internal(&format!("'{raw}' is not a valid MediaType"))),
    }
}

/// `POST /mediaserver/notexists`：缺失的电影或季集。
async fn not_exists(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let mut media_in = media_body(&headers, &body)?;
    let mtype = requested_type(&media_in)?;
    media_in.insert("type".into(), json!(mtype.map(MediaType::as_str)));
    let media = MediaInfo::from_dict(&media_in).map_err(|e| ApiError::internal(&e.0))?;
    let missing = missing_media(&state, &service, &media_in, mtype, &media).await?;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        missing.iter().map(missing_value).collect(),
        None,
    ))
}

async fn missing_media(
    state: &AppState,
    service: &Arc<AuthService>,
    media_in: &Map<String, Value>,
    mtype: Option<MediaType>,
    media: &MediaInfo,
) -> Result<Vec<NotExistMediaInfo>, ApiError> {
    let text = |name: &str| media_in.get(name).and_then(Value::as_str);
    let options = state.recognizer(service).parse_options();
    let mut meta = mp_meta::parse_metainfo(text("title").unwrap_or_default(), None, None, &options);
    if let Some(mtype) = mtype {
        meta.media_type = mtype;
    }
    if let Some(season) = media_in.get("season").and_then(Value::as_i64) {
        meta.begin_season = Some(season);
        meta.media_type = MediaType::Tv;
    }
    if let Some(year) = text("year").filter(|y| !y.is_empty()) {
        meta.year = Some(year.to_owned());
    }
    let source = state.existence(service).await?;
    let (exists, mut missing) = get_no_exists_info(
        &source,
        &meta,
        media,
        mp_download::batch::selection::NoExists::new(),
        &NoExistsOptions::default(),
    )
    .await
    .map_err(|e| ApiError::internal(&e))?;
    if media.media_type() == Some(MediaType::Movie) {
        // 电影没有分季，缺失时只返回一条默认信息。
        return Ok(if exists {
            Vec::new()
        } else {
            vec![NotExistMediaInfo::default()]
        });
    }
    let key = media
        .identity()
        .map(|(source, id)| build_media_key(Some(&source), Some(&id)))
        .unwrap_or_default();
    Ok(missing
        .shift_remove(&key)
        .map(|seasons| seasons.into_values().collect())
        .unwrap_or_default())
}

/// `GET /mediaserver/latest`。
async fn latest(
    State(state): State<AppState>,
    TokenAuth(user): TokenAuth,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let mode = CollectionMode::Plain {
        page: None,
        count: Some(LATEST_COUNT),
    };
    let count = ctx.query.int("count").unwrap_or(LATEST_COUNT);
    let window = ctx.query.int("page").filter(|page| *page >= 1).map(|page| {
        let size = if count == 0 { LATEST_COUNT } else { count }.clamp(1, LATEST_PAGE_LIMIT);
        ((page - 1).saturating_mul(size), size)
    });
    let fetch = match window {
        Some((offset, _)) if offset >= LATEST_TOTAL_LIMIT => {
            return Ok(response::collection(&ctx.query, mode, Vec::new(), None));
        }
        Some((offset, size)) => (offset + size).min(LATEST_TOTAL_LIMIT),
        None => count,
    };
    let query = MediaServerQueryOptions::with_only([
        MediaServerField::Year,
        MediaServerField::Images,
        MediaServerField::UserState,
    ]);
    let items = chain(&state)
        .await?
        .latest(
            server(&ctx),
            Some(fetch),
            user.username.as_deref(),
            Some(&query),
        )
        .await;
    let mut items = required(items)?;
    if let Some((offset, size)) = window {
        let position = |n: i64| usize::try_from(n).unwrap_or(usize::MAX);
        items = items
            .into_iter()
            .skip(position(offset))
            .take(position(size))
            .collect();
    }
    Ok(response::collection(&ctx.query, mode, items, None))
}

/// `GET /mediaserver/playing`。
async fn playing(
    State(state): State<AppState>,
    TokenAuth(user): TokenAuth,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let query = MediaServerQueryOptions::with_only([
        MediaServerField::Year,
        MediaServerField::Images,
        MediaServerField::UserState,
    ]);
    let count = ctx.query.int("count").unwrap_or(PLAYING_COUNT);
    let items = chain(&state)
        .await?
        .playing(
            server(&ctx),
            Some(count),
            user.username.as_deref(),
            Some(&query),
        )
        .await;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Plain {
            page: None,
            count: Some(PLAYING_COUNT),
        },
        required(items)?,
        None,
    ))
}

/// `GET /mediaserver/library`。
async fn library(
    State(state): State<AppState>,
    TokenAuth(user): TokenAuth,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let query = MediaServerQueryOptions::with_only([
        MediaServerField::Path,
        MediaServerField::Images,
        MediaServerField::Counts,
    ]);
    let items = chain(&state)
        .await?
        .librarys(
            server(&ctx),
            user.username.as_deref(),
            ctx.query.bool("hidden").unwrap_or(false),
            Some(&query),
        )
        .await;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        required(items)?,
        None,
    ))
}

/// `GET /mediaserver/clients`：已启用的媒体服务器。
async fn clients(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let servers = system_config(&service, "MediaServers").await?;
    let items = super::download::enabled_clients(&servers);
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}
