//! TMDB 资料与识别缓存接口（工单 #89；Python `app/api/endpoints/tmdb.py`）。
//!
//! | 路径（`{API_V1_STR}` 下） | 鉴权 | 说明 |
//! |---|---|---|
//! | `GET /tmdb/cache` | 超管 | 识别缓存的统计与明细 |
//! | `DELETE /tmdb/cache`、`/tmdb/cache/{cache_key:path}` | 超管 | 清空识别缓存，删除一条识别缓存 |
//! | `GET /tmdb/seasons/{tmdbid}`、`/tmdb/{tmdbid}/{season}` | 令牌 | 剧集的季，某季（或剧集组某组）的集 |
//! | `GET /tmdb/similar/{tmdbid}/{type_name}`、`/tmdb/recommend/{tmdbid}/{type_name}` | 令牌 | 相似与推荐 |
//! | `GET /tmdb/collection/{collection_id}` | 令牌 | 合集里的电影 |
//! | `GET /tmdb/credits/{tmdbid}/{type_name}` | 令牌 | 演员阵容，每页 24 人 |
//! | `GET /tmdb/person/{person_id}`、`/tmdb/person/credits/{person_id}` | 令牌 | 人物详情与参演作品 |
//!
//! 数据经 [`crate::media::MediaCatalog::chain`] 的识别链读取，识别缓存就是识别、定时保存与“清理缓存”用的那一个。
//! 查不到或查询失败都是空结果；上游条目不符合响应模型时，在 Python 模块内构造的模型（季、集、人物）丢弃整次结果，
//! 媒体信息则整个请求为 500。
//!
//! 与 Python 版的差异：识别缓存在阻塞线程上操作，写文件时不占用识别要用的锁；剧集组编号编码成一个路径段再请求；
//! 超出 64 位的整数编号与页码为 422（Python 接受任意大小的整数）。

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::{delete, get};
use mp_media::Record;
use mp_meta::MediaType;
use mp_recognize::details::TMDB_MODULE;
use mp_recognize::{MediaInfo, RecognitionChain, TmdbCache, identity};
use serde_json::{Value, json};

use crate::AppState;
use crate::media_schema;
use crate::query::{PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode};

/// 相似、推荐与合集的默认每页条数。
const MEDIA_COUNT: i64 = 20;
/// 按 `page`、`count` 分页的媒体列表（默认第 1 页，每页 20 条）。
pub(super) const MEDIA_PAGE: CollectionMode = CollectionMode::Plain {
    page: Some(1),
    count: Some(MEDIA_COUNT),
};
/// 只有 `page` 的列表，每页条数由来源决定。
pub(super) const SOURCE_PAGE: CollectionMode = CollectionMode::Plain {
    page: Some(1),
    count: None,
};
/// `page` 与 `count`，没有取值范围限制。
pub(super) const MEDIA_WINDOW: &[Param] = &[Param::int("page"), Param::int("count")];
pub(super) const PAGE: &[Param] = &[Param::int("page")];

/// 登记的路由；`/tmdb/{tmdbid}/{season}` 是通配路径，排在最后。
pub fn routes() -> Vec<Route> {
    const ID: &[Param] = &[Param::int("tmdbid")];
    const ID_TYPE: &[Param] = &[Param::int("tmdbid"), Param::str("type_name")];
    const PERSON: &[Param] = &[Param::int("person_id")];
    const EPISODES: &[Param] = &[Param::str("episode_group"), Param::PAGE, Param::COUNT];
    const TOKEN: Guard = Guard::Token;
    const ADMIN: Guard = Guard::Superuser;
    vec![
        route(Method::GET, "/tmdb/cache", ADMIN, &[], get(cache)),
        route(
            Method::DELETE,
            "/tmdb/cache/{cache_key:path}",
            ADMIN,
            &[],
            delete(delete_cache),
        )
        .also_at(&["/tmdb/cache/"]),
        route(
            Method::DELETE,
            "/tmdb/cache",
            ADMIN,
            &[],
            delete(clear_cache),
        ),
        route(
            Method::GET,
            "/tmdb/seasons/{tmdbid}",
            TOKEN,
            PAGINATION,
            get(seasons),
        )
        .path_params(ID)
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/tmdb/similar/{tmdbid}/{type_name}",
            TOKEN,
            MEDIA_WINDOW,
            get(similar),
        )
        .path_params(ID_TYPE)
        .collection(MEDIA_PAGE),
        route(
            Method::GET,
            "/tmdb/recommend/{tmdbid}/{type_name}",
            TOKEN,
            MEDIA_WINDOW,
            get(recommend),
        )
        .path_params(ID_TYPE)
        .collection(MEDIA_PAGE),
        route(
            Method::GET,
            "/tmdb/collection/{collection_id}",
            TOKEN,
            MEDIA_WINDOW,
            get(collection),
        )
        .path_params(const { &[Param::int("collection_id")] })
        .collection(MEDIA_PAGE),
        route(
            Method::GET,
            "/tmdb/credits/{tmdbid}/{type_name}",
            TOKEN,
            PAGE,
            get(credits),
        )
        .path_params(ID_TYPE)
        .collection(SOURCE_PAGE),
        route(
            Method::GET,
            "/tmdb/person/{person_id}",
            TOKEN,
            &[],
            get(person),
        )
        .path_params(PERSON),
        route(
            Method::GET,
            "/tmdb/person/credits/{person_id}",
            TOKEN,
            PAGE,
            get(person_credits),
        )
        .path_params(PERSON)
        .collection(SOURCE_PAGE),
        route(
            Method::GET,
            "/tmdb/{tmdbid}/{season}",
            TOKEN,
            EPISODES,
            get(episodes),
        )
        .path_params(const { &[Param::int("tmdbid"), Param::int("season")] })
        .collection(CollectionMode::Optional)
        // `/tmdb/cache/…` 只登记了删除，查询落到这里，因 `cache` 不是整数得到 422。
        .also_at(&["/tmdb/cache/{*cache_key}"]),
    ]
}

// ---------------------------------------------------------------------------
// 与豆瓣接口共用
// ---------------------------------------------------------------------------

/// 路径里的类型名：智能体类型名或中文类型名；其他取值在 Python 里抛 `ValueError`（500）。
pub(super) fn media_kind(ctx: &Ctx) -> Result<MediaType, ApiError> {
    let type_name = ctx.path.str("type_name").unwrap_or_default();
    identity::type_from_agent(type_name)
        .or_else(|| MediaType::from_zh(type_name))
        .ok_or_else(|| ApiError::internal(&format!("无效的媒体类型 {type_name:?}")))
}

/// 电影与电视剧之外的类型没有资料。
pub(super) fn has_details(kind: MediaType) -> bool {
    matches!(kind, MediaType::Movie | MediaType::Tv)
}

/// 媒体列表响应；有一条不符合响应模型时整个请求为 500。
pub(super) fn media_list<'a>(
    ctx: &Ctx,
    mode: CollectionMode,
    medias: impl IntoIterator<Item = &'a MediaInfo>,
) -> Result<Response, ApiError> {
    let items = medias
        .into_iter()
        .map(|media| {
            media_schema::media(media)
                .map_err(|error| ApiError::internal(&format!("响应模型校验失败：{error}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(response::collection(&ctx.query, mode, items, None))
}

/// `_paginate_medias`：页码与条数小于 1 时按 1 处理，超出范围的页为空。
pub(super) fn media_page(ctx: &Ctx, medias: &[MediaInfo]) -> Result<Response, ApiError> {
    let page = ctx.query.int("page").unwrap_or(1).max(1);
    let count = ctx.query.int("count").unwrap_or(MEDIA_COUNT).max(1);
    let start = usize::try_from((page - 1).saturating_mul(count)).unwrap_or(usize::MAX);
    let count = usize::try_from(count).unwrap_or(usize::MAX);
    media_list(ctx, MEDIA_PAGE, medias.iter().skip(start).take(count))
}

/// 按 `MediaPerson` 校验一组人物；有一人不符合时记录并丢弃整组。
pub(super) fn people(
    chain: &RecognitionChain,
    module: &'static str,
    method: &'static str,
    persons: &[Record],
) -> Option<Vec<Value>> {
    module_models(
        chain,
        module,
        method,
        persons.iter().map(media_schema::person).collect(),
    )
}

/// 模块内构造的模型：校验失败时记录，视为没有结果。
pub(super) fn module_models<T>(
    chain: &RecognitionChain,
    module: &'static str,
    method: &'static str,
    models: Result<T, String>,
) -> Option<T> {
    models
        .map_err(|error| chain.invalid_result(module, method, error))
        .ok()
}

// ---------------------------------------------------------------------------
// 识别缓存
// ---------------------------------------------------------------------------

/// 在阻塞线程上操作当前的识别缓存：删除与清空会写文件，明细要复制全部条目。
async fn with_cache<T: Default + Send + 'static>(
    state: &AppState,
    action: impl FnOnce(&TmdbCache) -> T + Send + 'static,
) -> Result<T, ApiError> {
    let chain = state.media_chain()?;
    let Some(cache) = chain.tmdb().map(|tmdb| Arc::clone(tmdb.cache())) else {
        return Ok(T::default());
    };
    tokio::task::spawn_blocking(move || action(&cache))
        .await
        .map_err(|error| ApiError::internal(&error))
}

/// `GET /tmdb/cache`：识别缓存的条目，另附共享识别的开关与命中次数。
async fn cache(State(state): State<AppState>) -> Result<Response, ApiError> {
    let items = with_cache(&state, TmdbCache::list_items).await?;
    let recognized = items
        .iter()
        .filter(|item| mp_auth::lax::py_truthy(&item.tmdb_id))
        .count();
    let service = state.auth()?;
    let shared = crate::store::system_config(service.pool(), "MediaRecognizeShareCount")
        .await
        .map_err(|error| ApiError::internal(&error))?;
    let shared = if mp_auth::lax::py_truthy(&shared) {
        shared
    } else {
        json!(0)
    };
    let enabled = service.settings().media_recognize_share;
    let data = json!({
        "count": items.len(),
        "recognized": recognized,
        "unrecognized": items.len() - recognized,
        "shared_recognized": shared,
        "shared_recognize_enabled": enabled,
        "data": items.into_iter().map(|item| json!({
            "key": item.key,
            "tmdb_id": item.tmdb_id,
            "title": item.title,
            "year": item.year,
            "media_type": item.media_type,
            "poster_path": item.poster_path,
            "backdrop_path": item.backdrop_path,
        })).collect::<Vec<_>>(),
    });
    media_schema::recognition_cache(&data)
        .map(response::ok)
        .map_err(|error| ApiError::internal(&format!("响应模型校验失败：{error}")))
}

/// `DELETE /tmdb/cache/{cache_key}`：键里可以有 `/`；返回时文件已更新。
async fn delete_cache(
    State(state): State<AppState>,
    cache_key: Option<Path<String>>,
) -> Result<Response, ApiError> {
    // 挂在 `/tmdb/cache/` 上时没有路径参数，对应空的键。
    let cache_key = cache_key.map_or_else(String::new, |Path(key)| key);
    let deleted = with_cache(&state, move |cache| cache.delete(&cache_key)).await?;
    Ok(if deleted.is_empty() {
        response::fail("TheMovieDb 识别缓存不存在")
    } else {
        response::reply(true, "TheMovieDb 识别缓存删除成功", Value::Null)
    })
}

/// `DELETE /tmdb/cache`：只清空识别缓存，不清接口响应缓存。
async fn clear_cache(State(state): State<AppState>) -> Result<Response, ApiError> {
    with_cache(&state, TmdbCache::clear).await?;
    Ok(response::reply(
        true,
        "TheMovieDb 识别缓存清理完成",
        Value::Null,
    ))
}

// ---------------------------------------------------------------------------
// 资料
// ---------------------------------------------------------------------------

fn id(ctx: &Ctx, name: &str) -> i64 {
    ctx.path.int(name).unwrap_or_default()
}

pub(super) fn page(ctx: &Ctx) -> i64 {
    ctx.query.int("page").unwrap_or(1)
}

/// `GET /tmdb/seasons/{tmdbid}`。
async fn seasons(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let chain = state.media_chain()?;
    let seasons = chain.tmdb_seasons(id(&ctx, "tmdbid")).await;
    let seasons = module_models(
        &chain,
        TMDB_MODULE,
        "async_tmdb_seasons",
        seasons.iter().map(media_schema::tmdb_season).collect(),
    );
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        seasons.unwrap_or_default(),
        None,
    ))
}

/// `GET /tmdb/similar/{tmdbid}/{type_name}`。
async fn similar(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let kind = media_kind(&ctx)?;
    let medias = if has_details(kind) {
        let chain = state.media_chain()?;
        chain.tmdb_similar(kind, id(&ctx, "tmdbid")).await
    } else {
        Vec::new()
    };
    media_page(&ctx, &medias)
}

/// `GET /tmdb/recommend/{tmdbid}/{type_name}`。
async fn recommend(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let kind = media_kind(&ctx)?;
    let medias = if has_details(kind) {
        let chain = state.media_chain()?;
        chain.tmdb_recommend(kind, id(&ctx, "tmdbid")).await
    } else {
        Vec::new()
    };
    media_page(&ctx, &medias)
}

/// `GET /tmdb/collection/{collection_id}`。
async fn collection(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let chain = state.media_chain()?;
    let medias = chain.tmdb_collection(id(&ctx, "collection_id")).await;
    media_page(&ctx, &medias)
}

/// `GET /tmdb/credits/{tmdbid}/{type_name}`。
async fn credits(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let kind = media_kind(&ctx)?;
    let persons = if has_details(kind) {
        let chain = state.media_chain()?;
        let persons = chain
            .tmdb_credits(kind, id(&ctx, "tmdbid"), page(&ctx))
            .await;
        let method = RecognitionChain::tmdb_credits_method(kind);
        people(&chain, TMDB_MODULE, method, &persons)
    } else {
        None
    };
    Ok(response::collection(
        &ctx.query,
        SOURCE_PAGE,
        persons.unwrap_or_default(),
        None,
    ))
}

/// `GET /tmdb/person/{person_id}`：查不到时为空的人物；条目不符合模型时 `data` 为 `null`。
async fn person(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let chain = state.media_chain()?;
    let person = chain.tmdb_person(id(&ctx, "person_id")).await;
    let person = person.and_then(|person| {
        let model = media_schema::person(&person);
        module_models(&chain, TMDB_MODULE, "async_tmdb_person_detail", model)
    });
    Ok(response::ok(person.unwrap_or_default()))
}

/// `GET /tmdb/person/credits/{person_id}`。
async fn person_credits(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let chain = state.media_chain()?;
    let medias = chain
        .tmdb_person_credits(id(&ctx, "person_id"), page(&ctx))
        .await;
    media_list(&ctx, SOURCE_PAGE, &medias)
}

/// `GET /tmdb/{tmdbid}/{season}`：指定剧集组时按组内序号返回。
async fn episodes(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let chain = state.media_chain()?;
    let episodes = chain
        .tmdb_episodes(
            id(&ctx, "tmdbid"),
            id(&ctx, "season"),
            ctx.query.str("episode_group"),
        )
        .await;
    let episodes = module_models(
        &chain,
        TMDB_MODULE,
        "async_tmdb_episodes",
        episodes.iter().map(media_schema::tmdb_episode).collect(),
    );
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        episodes.unwrap_or_default(),
        None,
    ))
}
