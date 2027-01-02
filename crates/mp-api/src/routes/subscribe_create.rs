//! 新增订阅、Seerr 通知、元数据检查与刷新接口（工单 #79、#81；Python `app/api/endpoints/subscribe.py`、
//! `submaintenance.py` 的对应部分）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `POST /subscribe/` | 当前用户 | 识别媒体并新增订阅；归属总是当前用户，请求体里的 `username` 不起作用 |
//! | `POST /subscribe/seerr` | `Authorization` 头等于 `API_TOKEN` | 审批通过的 Seerr 通知在后台新增订阅 |
//! | `GET\|POST /subscribe/check` | 超级用户 | 在后台启动 `subscribe_tmdb` 定时任务（`GET` 为兼容入口） |
//! | `GET\|POST /subscribe/refresh` | 超级用户 | 在后台启动 `subscribe_refresh` 定时任务，立即刷新全部相关站点（`GET` 为兼容入口） |
//!
//! Seerr 通知按季依次新增（Python 每季一个后台任务，次序不定）；请求人不是文本时转成文本。
//!
//! 非超级用户调用 `/subscribe/check`、`/subscribe/refresh` 得到「订阅不存在」（与 Python 一致，不是 403）。Seerr 的
//! `Authorization` 头按原文比较，不接受 `Bearer` 前缀；`API_TOKEN` 未配置时一律拒绝。

use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use mp_auth::lax::py_truthy;
use mp_media::text::{parse_py_int, py_str};
use mp_meta::{MediaType, parse_metainfo};
use mp_recognize::identity::{TMDB, normalize_source, py_strip, resolve_explicit, type_from_agent};
use mp_subscribe::SubscribeChain;
use mp_subscribe::create::AddRequest;
use mp_subscribe::meta::media_type_from_value;
use mp_subscribe::view;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError};
use crate::routes::subscribe::{MISSING, SubmittedSubscribe, actor, internal, submitted};
use crate::routes::transfer::{MEDIA_TYPES, media_type};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const CHECK: &[Param] = &[Param::enumeration("type", MEDIA_TYPES, media_type)];
    let user = Guard::ActiveUser;
    vec![
        route(
            Method::POST,
            "/subscribe/",
            user,
            &[],
            post(create_subscribe),
        ),
        route(
            Method::POST,
            "/subscribe/seerr",
            Guard::Public,
            &[],
            post(seerr_subscribe),
        ),
        route(
            Method::GET,
            "/subscribe/check",
            user,
            CHECK,
            get(check_subscribes),
        ),
        route(
            Method::POST,
            "/subscribe/check",
            user,
            CHECK,
            post(check_subscribes),
        ),
        route(
            Method::GET,
            "/subscribe/refresh",
            user,
            CHECK,
            get(refresh_subscribes),
        ),
        route(
            Method::POST,
            "/subscribe/refresh",
            user,
            CHECK,
            post(refresh_subscribes),
        ),
    ]
}

// ---------------------------------------------------------------------------
// 新增
// ---------------------------------------------------------------------------

/// 请求中的媒体类型：接受英文别名与枚举值，空白视为没有限定。
fn requested_type(raw: Option<&str>) -> Result<Option<MediaType>, String> {
    let raw = py_strip(raw.unwrap_or_default());
    if raw.is_empty() {
        return Ok(None);
    }
    type_from_agent(raw)
        .or_else(|| media_type_from_value(raw))
        .map(Some)
        .ok_or_else(|| format!("订阅媒体类型无效：{raw}"))
}

/// 由请求体构造新增请求；`username` 只取当前用户，非超级用户只在自己名下查重。
fn add_request(
    SubmittedSubscribe(given): SubmittedSubscribe,
    username: String,
    owner_scope: bool,
    options: &mp_meta::ParseOptions,
) -> Result<AddRequest, String> {
    let text = |name: &str| given.get(name).and_then(Value::as_str);
    let mtype = requested_type(text("type"))?;
    // 省略的字段按模型默认值提交
    let mut full: Map<String, Value> = view::VIEW_FIELDS
        .iter()
        .map(|(name, _)| {
            let value = given.get(*name).cloned();
            let value = value.unwrap_or_else(|| view::default_value(name));
            ((*name).to_owned(), value)
        })
        .collect();
    let mut title = text("name").unwrap_or_default().to_owned();
    let mut season = given.get("season").and_then(Value::as_i64);
    let source = text("media_source").and_then(normalize_source);
    if source.is_some_and(|source| source != TMDB) {
        // 非 TMDB 来源的标题可能自带季标记
        let meta = parse_metainfo(&title, None, None, options);
        title = meta.name();
        full.insert("name".to_owned(), Value::from(title.as_str()));
        season = season.or(meta.begin_season);
    }
    let identity = resolve_explicit(text("media_source"), text("media_id"));
    if identity.is_none() && (text("media_source").is_some() || text("media_id").is_some()) {
        return Err("新增订阅时必须同时提供有效的 media_source 和 media_id".to_owned());
    }
    let (media_source, media_id) = identity.unzip();
    let mut options = Map::new();
    options.insert("owner_scope".to_owned(), Value::Bool(owner_scope));
    options.append(&mut SubmittedSubscribe(full).write_payload());
    if !given.contains_key("search_interval") {
        options.shift_remove("search_interval");
    }
    for field in [
        "year",
        "season",
        "episode_group",
        "media_source",
        "media_id",
        "username",
    ] {
        options.shift_remove(field);
    }
    Ok(AddRequest {
        year: text("year").map(str::to_owned),
        mtype,
        episode_group: text("episode_group").map(str::to_owned),
        season,
        username: Some(username),
        exist_ok: true,
        media_source,
        media_id,
        options,
        ..AddRequest::new(title)
    })
}

/// `POST /subscribe/`：新增订阅。
async fn create_subscribe(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let submitted = submitted(&headers, &body)?;
    crate::access::ensure(ctx.user()?, "subscription.add", submitted.media_type())?;
    let actor = actor(&ctx)?;
    let chain = state.subscribe_chain(&state.auth()?).await?;
    let options = chain.media.parse_options();
    let request = match add_request(submitted, actor.name, !actor.is_superuser, &options) {
        Ok(request) => request,
        Err(message) => return Ok(response::fail(&message)),
    };
    let (id, message) = Box::pin(chain.add(request))
        .await
        .map_err(|e| internal(&e))?;
    let created = id.is_some_and(|id| id != 0);
    Ok(response::reply(created, &message, json!({"id": id})))
}

// ---------------------------------------------------------------------------
// Seerr
// ---------------------------------------------------------------------------

/// 逐字节比较且不提前返回，避免由响应时间推断凭据。
fn same_secret(given: &[u8], expected: &[u8]) -> bool {
    given.len() == expected.len()
        && given
            .iter()
            .zip(expected)
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}

/// `Authorization` 头原文等于 `API_TOKEN`；重复的请求头、空值与未配置令牌都拒绝。
fn seerr_authorized(headers: &HeaderMap, token: Option<&str>) -> bool {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let (Some(given), None) = (values.next(), values.next()) else {
        return false;
    };
    token.is_some_and(|token| !token.is_empty() && same_secret(given.as_bytes(), token.as_bytes()))
}

/// 取对象字段：省略时为空对象，其他形状无法处理（Python `AttributeError`）。
fn section<'a>(
    payload: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a Map<String, Value>>, ApiError> {
    match payload.get(name) {
        None => Ok(None),
        Some(Value::Object(section)) => Ok(Some(section)),
        Some(_) => Err(ApiError::internal(&format!("Seerr 报文的 {name} 不是对象"))),
    }
}

/// `extra` 中第一个 `Requested Seasons` 的季号；不是整数的片段忽略。
fn requested_seasons(payload: &Map<String, Value>) -> Result<Vec<i64>, ApiError> {
    let malformed = || ApiError::internal(&"Seerr 报文的 extra 格式不正确");
    let extras = match payload.get("extra") {
        None => return Ok(Vec::new()),
        Some(extras) => extras.as_array().ok_or_else(malformed)?,
    };
    for extra in extras {
        let extra = extra.as_object().ok_or_else(malformed)?;
        if extra.get("name").and_then(Value::as_str) != Some("Requested Seasons") {
            continue;
        }
        let value = extra.get("value").and_then(Value::as_str);
        return Ok(value
            .ok_or_else(malformed)?
            .split(", ")
            .filter(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            .filter_map(parse_py_int)
            .collect());
    }
    Ok(Vec::new())
}

/// 通知对应的新增请求：电影一条，电视剧每季一条；报文不完整时为 `None`。
fn seerr_requests(payload: &Map<String, Value>) -> Result<Option<Vec<AddRequest>>, ApiError> {
    let media = section(payload, "media")?;
    let field = |name: &str| media.and_then(|media| media.get(name));
    let is_movie = field("media_type").and_then(Value::as_str) == Some("movie");
    let (Some(tmdb_id), Some(subject)) = (
        field("tmdbId").filter(|id| py_truthy(id)),
        payload.get("subject").filter(|subject| py_truthy(subject)),
    ) else {
        return Ok(None);
    };
    let username = section(payload, "request")?
        .and_then(|request| request.get("requestedBy_username"))
        .filter(|name| !name.is_null())
        .map(py_str);
    // 电影不带季号，否则会被当作电视剧
    let seasons = if is_movie {
        vec![None]
    } else {
        requested_seasons(payload)?.into_iter().map(Some).collect()
    };
    let Some(title) = subject.as_str() else {
        tracing::error!("Seerr 通知的标题不是文本，无法添加订阅");
        return Ok(Some(Vec::new()));
    };
    let request = |season| AddRequest {
        mtype: Some(if is_movie {
            MediaType::Movie
        } else {
            MediaType::Tv
        }),
        season,
        username: username.clone(),
        media_source: Some(TMDB.to_owned()),
        media_id: Some(py_str(tmdb_id)),
        ..AddRequest::new(title)
    };
    Ok(Some(seasons.into_iter().map(request).collect()))
}

/// 依次新增；一条失败不影响其余各季。
async fn add_from_seerr(chain: SubscribeChain, requests: Vec<AddRequest>) {
    for request in requests {
        let (title, season) = (request.title.clone(), request.season);
        if let Err(error) = Box::pin(chain.add(request)).await {
            let season = season.map_or_else(String::new, |season| format!(" 第 {season} 季"));
            tracing::error!("Seerr 通知添加订阅失败：{title}{season}，{error}");
        }
    }
}

/// `POST /subscribe/seerr`：Overseerr/Jellyseerr 通知，审批通过的请求在后台新增订阅。
async fn seerr_subscribe(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let token = service.settings().api_token.clone();
    if !seerr_authorized(&headers, token.as_deref()) {
        return Err(ApiError::unauthorized("授权失败").with_header("www-authenticate", "Bearer"));
    }
    service.superuser_payload().await?;
    let payload: Value = serde_json::from_slice(&body)
        .map_err(|error| ApiError::internal(&format!("Seerr 报文不是有效的 JSON：{error}")))?;
    if !py_truthy(&payload) {
        return Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "报文内容为空",
        ));
    }
    let payload = payload
        .as_object()
        .ok_or_else(|| ApiError::internal(&"Seerr 报文不是对象"))?;
    let kind = payload.get("notification_type").and_then(Value::as_str);
    if !matches!(kind, Some("MEDIA_APPROVED" | "MEDIA_AUTO_APPROVED")) {
        return Ok(response::fail("不支持的通知类型"));
    }
    let Some(requests) = seerr_requests(payload)? else {
        return Ok(response::fail("请求参数不正确"));
    };
    let chain = state.subscribe_chain(&service).await?;
    state
        .subscriptions()
        .background
        .spawn(add_from_seerr(chain, requests));
    Ok(response::reply(true, "", Value::Null))
}

// ---------------------------------------------------------------------------
// 元数据检查与刷新
// ---------------------------------------------------------------------------

/// 在后台启动订阅的定时任务，可限定媒体类型；任务要逐条联网，不让请求等它结束。
fn start_job(
    state: &AppState,
    ctx: &Ctx,
    job: &'static str,
    mut kwargs: Map<String, Value>,
) -> Result<Response, ApiError> {
    if !actor(ctx)?.is_superuser {
        return Ok(response::fail(MISSING));
    }
    if let Some(mtype) = ctx.query.str("type") {
        kwargs.insert("mtype".to_owned(), Value::from(mtype));
    }
    if let Some(scheduler) = state.scheduler().cloned() {
        tokio::spawn(async move {
            scheduler.start(job, Some(kwargs)).await;
        });
    }
    Ok(response::reply(true, "", Value::Null))
}

/// `GET|POST /subscribe/check`：启动订阅元数据检查。
async fn check_subscribes(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    start_job(&state, &ctx, "subscribe_tmdb", Map::new())
}

/// `GET|POST /subscribe/refresh`：立即刷新订阅站点并匹配。
async fn refresh_subscribes(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let kwargs = Map::from_iter([("source".to_owned(), Value::from("manual"))]);
    start_job(&state, &ctx, "subscribe_refresh", kwargs)
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn headers(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    #[test]
    fn seerr_requires_the_exact_token() {
        let token = Some("seerr-token-000000");
        assert!(seerr_authorized(&headers(&["seerr-token-000000"]), token));
        for given in [
            &[][..],
            &[""],
            &["Bearer seerr-token-000000"],
            &["seerr-token-00000"],
            &["SEERR-TOKEN-000000"],
            &["wrong", "seerr-token-000000"],
        ] {
            assert!(!seerr_authorized(&headers(given), token), "{given:?}");
        }
        assert!(!seerr_authorized(&headers(&[""]), Some("")));
        assert!(!seerr_authorized(&headers(&["anything"]), None));
    }
}
