//! `/search` 接口（工单 #74；Python `app/api/endpoints/search.py`）。
//!
//! | 路径（`{API_V1_STR}` 下） | 鉴权 | 说明 |
//! |---|---|---|
//! | `GET /search/last` | 令牌 | 全局的上次搜索结果 |
//! | `GET /search/last/context` | 令牌 | 当前用户最近完成的搜索参数、结果与诊断 |
//! | `GET /search/title` | 令牌 | 按标题搜索；没有关键词时浏览站点首页 |
//! | `GET /search/title/stream` | 资源令牌 | 按标题搜索（SSE）；`manual_paging` 时只取一页 |
//! | `GET /search/media/{media_id}` | 令牌 | 按媒体来源与原生标识搜索 |
//! | `GET /search/media/{media_id}/stream` | 资源令牌 | 按媒体身份搜索（SSE）；`manual_paging` 时只取一页 |
//!
//! 站点、媒体类型与季号写错时与 Python 一样返回 500。事件流里的资源是未经响应模型裁剪的原始字段。

use axum::extract::{Path, State};
use axum::http::{Method, Uri};
use axum::response::Response;
use axum::routing::get;
use mp_meta::MediaType;
use mp_search::manual::{PageQuery, PageTarget};
use mp_search::{MediaQuery, TitleQuery};
use mp_transfer_manual::schema::context_model;
use serde_json::{Value, json};

use crate::AppState;
use crate::extract::{ResourceToken, TokenAuth};
use crate::query::{PAGINATION, Param, Query};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode};
use crate::routes::transfer::{MEDIA_SOURCES, media_source};
use crate::search_stream;
use crate::torrent_secrets::Sealer;

const INVALID_IDENTITY: &str = "媒体ID格式无效";
const NO_RESULTS: &str = "未搜索到任何资源";
/// 按标题搜索的集合语义：只有 `page`，默认 0。
const TITLE_MODE: CollectionMode = CollectionMode::Plain {
    page: Some(0),
    count: None,
};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const SOURCE: Param = Param {
        required: true,
        ..Param::enumeration("media_source", MEDIA_SOURCES, media_source)
    };
    const TITLE: &[Param] = &[
        Param::str("keyword"),
        Param::str("mtype"),
        Param::int("page"),
        Param::str("sites"),
    ];
    const TITLE_STREAM: &[Param] = &[
        Param::str("keyword"),
        Param::str("mtype"),
        Param::int("page"),
        Param::str("sites"),
        Param::bool("manual_paging"),
        Param::str("source"),
    ];
    const MEDIA: &[Param] = &[
        SOURCE,
        Param::str("mtype"),
        Param::str("area"),
        Param::str("season"),
        Param::str("sites"),
        Param::PAGE,
        Param::COUNT,
    ];
    const MEDIA_STREAM: &[Param] = &[
        SOURCE,
        Param::str("mtype"),
        Param::str("area"),
        Param::str("season"),
        Param::str("sites"),
        Param::bool("manual_paging"),
        Param::int("page"),
        Param::str("source"),
    ];
    vec![
        route(
            Method::GET,
            "/search/last",
            Guard::Token,
            PAGINATION,
            get(last),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/search/last/context",
            Guard::Token,
            &[],
            get(last_context),
        ),
        route(
            Method::GET,
            "/search/title",
            Guard::Token,
            TITLE,
            get(title),
        )
        .collection(TITLE_MODE),
        route(
            Method::GET,
            "/search/title/stream",
            Guard::ResourceToken,
            TITLE_STREAM,
            get(title_stream),
        ),
        route(
            Method::GET,
            "/search/media/{media_id}",
            Guard::Token,
            MEDIA,
            get(media),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/search/media/{media_id}/stream",
            Guard::ResourceToken,
            MEDIA_STREAM,
            get(media_stream),
        ),
    ]
}

/// 非空的文本参数。
fn text<'a>(query: &'a Query, name: &str) -> Option<&'a str> {
    query.str(name).filter(|value| !value.is_empty())
}

/// Python `int(text)`。
fn integer(raw: &str) -> Result<i64, ApiError> {
    mp_transfer_flow::format::py_int(raw).ok_or_else(|| {
        ApiError::internal(&format!("invalid literal for int() with base 10: '{raw}'"))
    })
}

fn site_list(query: &Query) -> Result<Vec<i64>, ApiError> {
    text(query, "sites")
        .unwrap_or_default()
        .split(',')
        .filter(|site| !site.is_empty())
        .map(integer)
        .collect()
}

/// 媒体类型：兼容 `movie`/`tv`，其余必须是 `MediaType` 的取值。
fn media_type(query: &Query) -> Result<Option<MediaType>, ApiError> {
    let Some(raw) = text(query, "mtype") else {
        return Ok(None);
    };
    mp_recognize::identity::type_from_agent(raw)
        .or_else(|| MediaType::from_zh(raw))
        .map(Some)
        .ok_or_else(|| ApiError::internal(&format!("'{raw}' is not a valid MediaType")))
}

fn title_query(query: &Query) -> Result<TitleQuery, ApiError> {
    Ok(TitleQuery {
        title: query.str("keyword").unwrap_or_default().to_owned(),
        page: query.int("page").unwrap_or(0),
        sites: site_list(query)?,
        mtype: media_type(query)?,
    })
}

/// 按媒体身份搜索的参数；来源与标识不成对有效时为 `None`。
fn media_query(query: &Query, media_id: &str) -> Result<Option<MediaQuery>, ApiError> {
    let mtype = media_type(query)?;
    let season = text(query, "season").map(integer).transpose()?;
    let identity =
        mp_recognize::identity::resolve_explicit(query.str("media_source"), Some(media_id));
    let Some((media_source, media_id)) = identity else {
        return Ok(None);
    };
    Ok(Some(MediaQuery {
        media_source,
        media_id,
        mtype,
        area: Some(query.str("area").unwrap_or("title").to_owned()),
        season,
        sites: site_list(query)?,
    }))
}

/// 资源列表：按响应模型裁剪字段，去掉站点凭据。
fn models(sealer: &Sealer, results: &[Value]) -> Vec<Value> {
    results
        .iter()
        .filter_map(Value::as_object)
        .map(|context| {
            let mut model = context_model(context);
            sealer.hide(&mut model);
            Value::Object(model)
        })
        .collect()
}

/// `GET /search/last`。
async fn last(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let results = state
        .search_service(&service)
        .await?
        .last_results()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        models(&Sealer::new(&service)?, &results),
        None,
    ))
}

/// `GET /search/last/context`：没有用户身份或还没有搜索过时为空快照。
async fn last_context(
    State(state): State<AppState>,
    TokenAuth(user): TokenAuth,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let context = state
        .search_service(&service)
        .await?
        .state()
        .load_context(user.sub)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .unwrap_or_default();
    let field = |name: &str| context.get(name).cloned().unwrap_or_default();
    let results = match context.get("results") {
        Some(Value::Array(results)) => models(&Sealer::new(&service)?, results),
        _ => Vec::new(),
    };
    let params = match field("params") {
        Value::Null => json!({}),
        params => params,
    };
    Ok(response::ok(json!({
        "params": params,
        "results": results,
        "diagnostics": field("diagnostics"),
    })))
}

fn results(sealer: &Sealer, query: &Query, mode: CollectionMode, results: &[Value]) -> Response {
    if results.is_empty() {
        response::fail(NO_RESULTS)
    } else {
        response::collection(query, mode, models(sealer, results), None)
    }
}

/// `GET /search/title`。
async fn title(
    State(state): State<AppState>,
    TokenAuth(user): TokenAuth,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let query = title_query(&ctx.query)?;
    let service = state.auth()?;
    let found = state
        .search_service(&service)
        .await?
        .search_title(&query, user.sub)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok(results(
        &Sealer::new(&service)?,
        &ctx.query,
        TITLE_MODE,
        &found,
    ))
}

/// `GET /search/media/{media_id}`。
async fn media(
    State(state): State<AppState>,
    TokenAuth(user): TokenAuth,
    Path(media_id): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let Some(query) = media_query(&ctx.query, &media_id)? else {
        return Ok(response::fail(INVALID_IDENTITY));
    };
    let service = state.auth()?;
    let found = state
        .search_service(&service)
        .await?
        .search_media(&query, user.sub)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok(results(
        &Sealer::new(&service)?,
        &ctx.query,
        CollectionMode::Optional,
        &found,
    ))
}

/// 手动分页请求；没有开启时为 `None`。
fn page_query(query: &Query, target: PageTarget) -> Option<PageQuery> {
    query
        .bool("manual_paging")
        .unwrap_or(false)
        .then(|| PageQuery {
            target,
            page: query.int("page").unwrap_or(0),
            source: text(query, "source").map(str::to_owned),
        })
}

/// `GET /search/title/stream`。手动分页要有关键词，没有时按普通搜索浏览首页。
async fn title_stream(
    State(state): State<AppState>,
    ResourceToken(user): ResourceToken,
    uri: Uri,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let query = title_query(&ctx.query)?;
    let service = state.auth()?;
    let search = state.search_service(&service).await?;
    let page = page_query(&ctx.query, PageTarget::Title(query.clone()))
        .filter(|_| !query.title.is_empty());
    let timing = state.search_runtime().timing;
    Ok(search_stream::respond(
        uri.path(),
        timing,
        Sealer::new(&service)?,
        |events| async move {
            let mut publish = move |event| {
                let _ = events.send(event);
            };
            match page {
                Some(page) => search.stream_page(&page, user.sub, &mut publish).await,
                None => search.stream_title(&query, user.sub, &mut publish).await,
            }
        },
    ))
}

/// `GET /search/media/{media_id}/stream`。
async fn media_stream(
    State(state): State<AppState>,
    ResourceToken(user): ResourceToken,
    Path(media_id): Path<String>,
    uri: Uri,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    // 站点写错与其他参数一样先于事件流报 500，标识无效则在事件流里说明。
    site_list(&ctx.query)?;
    let query = media_query(&ctx.query, &media_id)?;
    let service = state.auth()?;
    let search = state.search_service(&service).await?;
    let page = query
        .clone()
        .and_then(|query| page_query(&ctx.query, PageTarget::Media(query)));
    let timing = state.search_runtime().timing;
    Ok(search_stream::respond(
        uri.path(),
        timing,
        Sealer::new(&service)?,
        |events| async move {
            let mut publish = move |event| {
                let _ = events.send(event);
            };
            match (page, query) {
                (Some(page), _) => search.stream_page(&page, user.sub, &mut publish).await,
                (None, Some(query)) => search.stream_media(&query, user.sub, &mut publish).await,
                (None, None) => {
                    if let Value::Object(event) = json!({
                        "type": "error",
                        "success": false,
                        "message": INVALID_IDENTITY,
                    }) {
                        publish(event);
                    }
                    Ok(())
                }
            }
        },
    ))
}
