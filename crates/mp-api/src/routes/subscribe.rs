//! 订阅与订阅历史的查询和写命令接口（工单 #72；Python `app/api/endpoints/subscribe.py`、
//! `submaintenance.py` 的对应部分）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `GET /subscribe/` | 当前用户 | 订阅列表：管理员看全部，其他人只看自己的（兼容分页） |
//! | `GET /subscribe/page` | 当前用户 | 服务端筛选、排序、分页的订阅列表（官方 v3.4.2） |
//! | `GET /subscribe/list` | API 令牌 | 全部用户的订阅（兼容分页） |
//! | `GET /subscribe/user/{username}` | 当前用户 | 指定用户的订阅；非管理员查别人时为空列表 |
//! | `GET /subscribe/{subscribe_id}` | 当前用户 | 详情；不存在或无权访问时为空订阅 |
//! | `GET /subscribe/media/{media_id}` | 当前用户 | 依次按原生身份、共同 TMDB 身份、类型加标题年份查找 |
//! | `PUT /subscribe/` | 当前用户 | 只写入显式提交的字段，忽略系统维护的字段 |
//! | `PUT /subscribe/status/{subid}` | 当前用户 | 状态改为 `R`、`P` 或 `S` |
//! | `GET\|POST /subscribe/reset/{subid}` | 当前用户 | 清空进度并恢复为订阅中 |
//! | `DELETE /subscribe/{subscribe_id}` | 当前用户 | 删除订阅 |
//! | `DELETE /subscribe/media/{media_id}` | 当前用户 | 删除该媒体身份下可访问的全部订阅 |
//! | `GET /subscribe/history/{mtype}` | 当前用户 | 订阅历史（默认每页 30 条） |
//! | `DELETE /subscribe/history/{history_id}` | 当前用户 | 删除订阅历史 |
//!
//! 写操作提交后经 Outbox 向事件总线发布 `SubscribeModified`、`SubscribeDeleted`。与 Python 的差异：修改在
//! 行锁内由当前值推导（Python 先无锁读取再写），并发修改不会互相覆盖。批次接口在
//! [`super::subscribe_execution`]，新增、Seerr 通知与元数据检查在 [`super::subscribe_create`]，活动与日志在
//! [`super::subscribe_activity`]，文件明细在 [`super::subscribe_files`]；搜索与刷新接口由后续工单移植，在那之前
//! `/subscribe/search`、`/subscribe/refresh` 会落到 `/subscribe/{subscribe_id}`（`GET` 为 422，`POST` 为 405）。

use std::collections::BTreeSet;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use mp_auth::lax::{optional_int, py_truthy};
use mp_meta::{MediaType, parse_metainfo};
use mp_recognize::identity::{py_strip, resolve_explicit, type_from_agent};
use mp_subscribe::meta::media_type_from_value;
use mp_subscribe::page::{self, PageFilter, SortBy};
use mp_subscribe::query::View;
use mp_subscribe::service::{DeletionStatus, UpdateOutcome};
use mp_subscribe::{
    SubscribeError, SubscriptionActor, SubscriptionIdentity, SubscriptionSnapshot, view,
};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::query::{self, PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{
    self, ApiError, CollectionMode, ValidationIssue, int_message, resolve_pagination,
};
use crate::routes::download_submit::{Fields, legacy_media_source, validate_identity};
use crate::routes::history::content_type;
use crate::routes::transfer::{MEDIA_SOURCES, MEDIA_TYPES, media_source, media_type};

const PLAIN: CollectionMode = CollectionMode::Plain {
    page: None,
    count: None,
};

const HISTORY_MODE: CollectionMode = CollectionMode::Plain {
    page: Some(1),
    count: Some(30),
};

pub(super) const MISSING: &str = "订阅不存在";

/// 登记的路由。
#[allow(clippy::too_many_lines)]
pub fn routes() -> Vec<Route> {
    const SOURCE: Param = Param {
        required: true,
        ..Param::enumeration("media_source", MEDIA_SOURCES, media_source)
    };
    const MEDIA: &[Param] = &[
        SOURCE,
        Param::int("season"),
        Param::str("title"),
        Param::str("year"),
        Param::enumeration("mtype", MEDIA_TYPES, media_type),
        Param::str("episode_group"),
    ];
    const MEDIA_DELETE: &[Param] = &[SOURCE, Param::int("season")];
    const STATUS: &[Param] = &[Param::required_str("state")];
    const HISTORY: &[Param] = &[
        Param::int_range("page", Some(1), None),
        Param::int_range("count", Some(1), None),
    ];
    const PAGE: &[Param] = &[
        Param::int_range("page", Some(1), None),
        Param::int_range("count", Some(1), Some(200)),
        Param::str("type"),
        Param::str("status"),
        Param::str("keyword"),
        Param::str("sort_by"),
        Param::str("sort_order"),
        Param::bounded_str("blocks", 300),
    ];
    let user = Guard::ActiveUser;
    vec![
        route(
            Method::GET,
            "/subscribe/reset/{subid}",
            user,
            &[],
            get(reset_subscribe),
        ),
        route(
            Method::POST,
            "/subscribe/reset/{subid}",
            user,
            &[],
            post(reset_subscribe),
        ),
        route(
            Method::GET,
            "/subscribe/",
            user,
            PAGINATION,
            get(read_subscribes),
        )
        .collection(PLAIN),
        route(
            Method::GET,
            "/subscribe/page",
            user,
            PAGE,
            get(read_subscribe_page),
        ),
        route(
            Method::GET,
            "/subscribe/list",
            Guard::ApiToken,
            PAGINATION,
            get(list_subscribes),
        )
        .collection(PLAIN),
        route(Method::PUT, "/subscribe/", user, &[], put(update_subscribe)),
        route(
            Method::PUT,
            "/subscribe/status/{subid}",
            user,
            STATUS,
            put(update_status),
        )
        .path_params(const { &[Param::int("subid")] }),
        route(
            Method::GET,
            "/subscribe/media/{media_id}",
            user,
            MEDIA,
            get(read_by_media),
        ),
        route(
            Method::DELETE,
            "/subscribe/media/{media_id}",
            user,
            MEDIA_DELETE,
            delete(delete_by_media),
        ),
        route(
            Method::GET,
            "/subscribe/history/{mtype}",
            user,
            HISTORY,
            get(read_history),
        )
        .collection(HISTORY_MODE),
        route(
            Method::DELETE,
            "/subscribe/history/{history_id}",
            user,
            &[],
            delete(delete_history),
        ),
        route(
            Method::GET,
            "/subscribe/user/{username}",
            user,
            PAGINATION,
            get(user_subscribes),
        )
        .collection(PLAIN),
        route(
            Method::GET,
            "/subscribe/{subscribe_id}",
            user,
            &[],
            get(read_subscribe),
        ),
        route(
            Method::DELETE,
            "/subscribe/{subscribe_id}",
            user,
            &[],
            delete(delete_subscribe),
        ),
    ]
}

// ---------------------------------------------------------------------------
// 公共部分
// ---------------------------------------------------------------------------

pub(super) fn internal(error: &SubscribeError) -> ApiError {
    ApiError::internal(error)
}

/// 路径整数参数。
pub(super) fn path_int(name: &str, raw: &str) -> Result<i64, ApiError> {
    query::path_int(name, raw).map_err(|issue| ApiError::validation(vec![issue]))
}

pub(super) fn actor(ctx: &Ctx) -> Result<SubscriptionActor, ApiError> {
    let user = ctx.user()?;
    Ok(SubscriptionActor {
        name: user.name.clone(),
        is_superuser: user.is_superuser,
    })
}

/// 列表查询限定的用户：管理员不限。
fn scope(actor: &SubscriptionActor) -> Option<&str> {
    (!actor.is_superuser).then_some(actor.name.as_str())
}

/// 从候选订阅中取主体可访问的第一条。
fn accessible(views: Vec<View>, actor: &SubscriptionActor) -> Option<View> {
    views
        .into_iter()
        .find(|view| actor.can_access(view.get("username").and_then(Value::as_str)))
}

fn view_response(view: Option<View>) -> Result<Response, ApiError> {
    let view = match view {
        Some(view) => view,
        None => view::public_view(&Map::new()).map_err(|e| internal(&e))?,
    };
    Ok(response::ok(Value::Object(view)))
}

fn success(changed: bool) -> Response {
    if changed {
        response::reply(true, "", Value::Null)
    } else {
        response::fail(MISSING)
    }
}

fn deletion(
    status: DeletionStatus,
    missing: &'static str,
    forbidden: &'static str,
) -> Result<Response, ApiError> {
    match status {
        DeletionStatus::Deleted => Ok(response::ok(json!({"status": status.as_str()}))),
        DeletionStatus::NotFound => Err(ApiError::new(StatusCode::NOT_FOUND, missing)),
        DeletionStatus::Forbidden => Err(ApiError::new(StatusCode::FORBIDDEN, forbidden)),
    }
}

// ---------------------------------------------------------------------------
// 查询
// ---------------------------------------------------------------------------

/// 一页公开订阅（附加执行状态）与精确总数。
async fn page_of(
    state: &AppState,
    ctx: &Ctx,
    username: Option<&str>,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let query = state.subscription_query(&service);
    let window = resolve_pagination(ctx.query.int("page"), ctx.query.int("count"));
    let total = query
        .count_public(username)
        .await
        .map_err(|e| internal(&e))?;
    let mut views = query
        .list_public(username, window.map(|w| w.0), window.map(|w| w.1))
        .await
        .map_err(|e| internal(&e))?;
    view::attach_execution_status(&mut views, state.execution_source(&service).as_ref())
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok(response::collection(
        &ctx.query,
        PLAIN,
        views.into_iter().map(Value::Object).collect(),
        u64::try_from(total).ok(),
    ))
}

/// `GET /subscribe/`：当前用户可见的订阅。
async fn read_subscribes(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let actor = actor(&ctx)?;
    page_of(&state, &ctx, scope(&actor)).await
}

/// 前端每次滚动加载的条数，也是静默刷新比较变化的单位。
const BLOCK: usize = 24;

/// `GET /subscribe/page`：当前用户可见的订阅，在服务端筛选、排序、分页。
///
/// `usernames` 是可见的全部订阅的来源，不受筛选与翻页影响。带 `blocks=v1.<版本>.<版本>…` 时每 24 条一块，只返回版本变了的块，另给出各块当前的版本；前端据此刷新而不重复传输。
async fn read_subscribe_page(
    State(state): State<AppState>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let actor = actor(&ctx)?;
    let service = state.auth()?;
    let text = |name: &str| ctx.query.str(name).unwrap_or_default();
    let sort_by = SortBy::parse(text("sort_by"));
    let order = match sort_by {
        SortBy::Custom => custom_order(&state, &actor.name, text("type")).await?,
        _ => Vec::new(),
    };
    let views = state
        .subscription_query(&service)
        .list_public(scope(&actor), None, None)
        .await
        .map_err(|e| internal(&e))?;
    let usernames: BTreeSet<String> = views
        .iter()
        .filter_map(|view| view.get("username")?.as_str().map(str::to_owned))
        .collect();
    let found = page::select(
        views,
        &PageFilter {
            media_type: text("type"),
            status: text("status"),
            keyword: text("keyword"),
            sort_by,
            ascending: match text("sort_order") {
                "asc" => Some(true),
                "desc" => Some(false),
                _ => None,
            },
            order: &order,
        },
    );
    let number = |name: &str, default: usize| {
        let given = ctx.query.int(name);
        given.map_or(default, |given| usize::try_from(given).unwrap_or(default))
    };
    let (page, count, total) = (number("page", 1), number("count", BLOCK), found.len());
    let start = (page - 1).saturating_mul(count);
    let mut items: Vec<View> = found.into_iter().skip(start).take(count).collect();
    let more = start.saturating_add(items.len()) < total && !items.is_empty();
    view::attach_execution_status(&mut items, state.execution_source(&service).as_ref())
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let mut items: Vec<Value> = items.into_iter().map(Value::Object).collect();
    let mut body = json!({
        "total": total, "page": page, "count": count, "has_more": more, "usernames": usernames,
    });
    let mut known = text("blocks").split('.');
    if known.next() == Some("v1") {
        let (mut versions, mut changed) = (Vec::new(), Vec::new());
        for block in items.chunks(BLOCK) {
            // 换了账号，同样的内容也算变化。
            let source = json!([actor.name, actor.is_superuser, block]).to_string();
            let mut version = mp_outbox::sha256_hex(source.as_bytes());
            version.truncate(32);
            if known.next() != Some(version.as_str()) {
                changed.extend_from_slice(block);
            }
            versions.push(version);
        }
        items = changed;
        body["block_versions"] = json!(versions);
    }
    body["items"] = Value::Array(items);
    Ok(response::ok(body))
}

/// 用户保存的自定义顺序；没有限定类型时剧集在前、电影在后。
async fn custom_order(
    state: &AppState,
    username: &str,
    media_type: &str,
) -> Result<Vec<i64>, ApiError> {
    let keys: &[&str] = match media_type {
        "电影" | "movie" => &["SubscribeMovieOrder"],
        "电视剧" | "tv" => &["SubscribeTvOrder"],
        _ => &["SubscribeTvOrder", "SubscribeMovieOrder"],
    };
    let service = state.auth()?;
    let mut order = Vec::new();
    for key in keys {
        let saved = crate::store::user_config(service.pool(), username, key).await?;
        let entries = saved.as_array().into_iter().flatten();
        order.extend(entries.filter_map(|entry| entry.get("id").unwrap_or(entry).as_i64()));
    }
    Ok(order)
}

/// `GET /subscribe/list`：全部订阅。
async fn list_subscribes(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    page_of(&state, &ctx, None).await
}

/// `GET /subscribe/user/{username}`：指定用户的订阅。
async fn user_subscribes(
    State(state): State<AppState>,
    Path(username): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let actor = actor(&ctx)?;
    if !actor.is_superuser && username != actor.name {
        return Ok(response::collection(&ctx.query, PLAIN, Vec::new(), None));
    }
    page_of(&state, &ctx, Some(&username)).await
}

/// `GET /subscribe/{subscribe_id}`：订阅详情。
async fn read_subscribe(
    State(state): State<AppState>,
    Path(raw): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let subscribe_id = path_int("subscribe_id", &raw)?;
    let actor = actor(&ctx)?;
    if subscribe_id == 0 {
        return view_response(None);
    }
    let view = state
        .subscription_query(&state.auth()?)
        .get_public(subscribe_id)
        .await
        .map_err(|e| internal(&e))?;
    view_response(accessible(view.into_iter().collect(), &actor))
}

/// `GET /subscribe/media/{media_id}`：按媒体查找一条可访问的订阅。
async fn read_by_media(
    State(state): State<AppState>,
    Path(media_id): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let actor = actor(&ctx)?;
    let service = state.auth()?;
    let mut query = state.subscription_query(&service);
    let text = |name: &str| ctx.query.str(name);
    let source = text("media_source")
        .ok_or_else(|| ApiError::internal(&"查询参数未校验"))?
        .to_owned();
    let title = text("title")
        .filter(|title| !title.is_empty())
        .map(|title| {
            let options = state.recognizer(&service).parse_options();
            parse_metainfo(title, None, None, &options)
        });
    let season = ctx
        .query
        .int("season")
        .or_else(|| title.as_ref().and_then(|meta| meta.begin_season));
    let kind = text("mtype");
    let group = text("episode_group");
    let same_group =
        |view: &View| group.is_none() || view.get("episode_group").and_then(Value::as_str) == group;

    let mut native = query
        .list_by_media_identity(&source, &media_id)
        .await
        .map_err(|e| internal(&e))?;
    native.retain(|view| {
        (kind.is_none() || view.get("type").and_then(Value::as_str) == kind)
            && (season.is_none() || view.get("season").and_then(Value::as_i64) == season)
            && same_group(view)
    });
    let mut found = accessible(native, &actor);

    let video = kind
        .and_then(MediaType::from_zh)
        .filter(|kind| matches!(kind, MediaType::Movie | MediaType::Tv));
    if let (None, Some(kind)) = (&found, video) {
        let identity = SubscriptionIdentity {
            media_source: source,
            media_id,
            media_type: Some(kind.as_str().to_owned()),
            season,
            episode_group: group.map(str::to_owned),
        };
        let projected = query
            .list_by_projected_identity(&identity, scope(&actor))
            .await
            .map_err(|e| internal(&e))?;
        found = accessible(projected, &actor);
    }
    let name = title.as_ref().map(|meta| meta.name().clone());
    if let (None, Some(kind), Some(name)) = (&found, video, name.filter(|n| !n.is_empty())) {
        let mut titled = query
            .list_by_video_metadata(&name, text("year"), kind, season)
            .await
            .map_err(|e| internal(&e))?;
        titled.retain(same_group);
        found = accessible(titled, &actor);
    }
    view_response(found)
}

/// `GET /subscribe/history/{mtype}`：订阅历史。
async fn read_history(
    State(state): State<AppState>,
    Path(mtype): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let actor = actor(&ctx)?;
    let query = state.subscription_query(&state.auth()?);
    let page = ctx.query.int("page").unwrap_or(1);
    let count = ctx.query.int("count").unwrap_or(30);
    let items = query
        .list_history(&mtype, scope(&actor), page, count)
        .await
        .map_err(|e| internal(&e))?;
    let total = query
        .count_history(&mtype, scope(&actor))
        .await
        .map_err(|e| internal(&e))?;
    Ok(response::collection(
        &ctx.query,
        HISTORY_MODE,
        items.into_iter().map(Value::Object).collect(),
        u64::try_from(total).ok(),
    ))
}

// ---------------------------------------------------------------------------
// 修改
// ---------------------------------------------------------------------------

/// 校验后的 `Subscribe` 请求体：只含显式提交的字段（键顺序同模型声明）。
pub(super) struct SubmittedSubscribe(pub(super) Map<String, Value>);

fn int_list(fields: &mut Fields<'_>, field: &str) -> Value {
    match fields.object.get(field) {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                match item_int(item) {
                    Ok(value) => out.push(json!(value)),
                    Err(kind) => nested_issue(fields, field, json!(index), kind),
                }
            }
            Value::Array(out)
        }
        Some(_) => {
            fields.issue(field, "Input should be a valid list", "list_type");
            Value::Null
        }
    }
}

fn int_map(fields: &mut Fields<'_>, field: &str) -> Value {
    match fields.object.get(field) {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Object(items)) => {
            let mut out = Map::new();
            for (key, item) in items {
                match item_int(item) {
                    Ok(value) => {
                        out.insert(key.clone(), json!(value));
                    }
                    Err(kind) => nested_issue(fields, field, json!(key), kind),
                }
            }
            Value::Object(out)
        }
        Some(_) => {
            fields.issue(field, "Input should be a valid dictionary", "dict_type");
            Value::Null
        }
    }
}

/// 容器元素的必填整数。
fn item_int(item: &Value) -> Result<i64, &'static str> {
    match optional_int(Some(item)) {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Err("int_type"),
        Err(error) => Err(error.0),
    }
}

fn nested_issue(fields: &mut Fields<'_>, field: &str, key: Value, kind: &'static str) {
    let mut location = fields.location.clone();
    location.extend([json!(field), key]);
    fields.issues.push(ValidationIssue {
        location,
        message: int_message(kind).to_owned(),
        error_type: kind,
    });
}

/// `Optional[int] = Field(ge=1, le=8760)`。
fn search_interval(fields: &mut Fields<'_>) -> Value {
    let field = "search_interval";
    let value = fields.int(field, Value::Null);
    match value.as_i64() {
        Some(hours) if hours < 1 => {
            let message = "Input should be greater than or equal to 1";
            fields.issue(field, message, "greater_than_equal");
        }
        Some(hours) if hours > 8760 => {
            let message = "Input should be less than or equal to 8760";
            fields.issue(field, message, "less_than_equal");
        }
        _ => {}
    }
    value
}

/// `Optional[SubscriptionExecutionStatus]`：只用于响应，提交时仅校验形状。
fn check_execution_status(fields: &mut Fields<'_>) {
    let field = "execution_status";
    let object = match fields.object.get(field) {
        None | Some(Value::Null) => return,
        Some(Value::Object(object)) => object,
        Some(_) => {
            fields.issue(
                field,
                "Input should be a valid dictionary or object to extract fields from",
                "model_attributes_type",
            );
            return;
        }
    };
    let mut location = fields.location.clone();
    location.push(json!(field));
    let mut status = Fields {
        object,
        location,
        issues: &mut *fields.issues,
    };
    for name in ["state", "phase", "updated_at"] {
        match object.get(name) {
            None => status.issue(name, "Field required", "missing"),
            Some(Value::String(_)) => {}
            Some(_) => status.issue(name, "Input should be a valid string", "string_type"),
        }
    }
    for name in ["source", "batch_id", "task_id"] {
        status.text(name);
    }
    status.int("current_site_id", Value::Null);
    for name in ["next_run_at", "error"] {
        status.text(name);
    }
    if object.get("can_cancel").is_some_and(Value::is_null) {
        status.issue("can_cancel", "Input should be a valid boolean", "bool_type");
    } else {
        status.boolean("can_cancel", Value::Null);
    }
    if object.get("submitted_count").is_some_and(Value::is_null) {
        let message = int_message("int_type");
        status.issue("submitted_count", message, "int_type");
    } else {
        status.int("submitted_count", Value::Null);
    }
}

/// 校验 `Subscribe` 请求体（FastAPI 单个模型参数）。
pub(super) fn submitted(headers: &HeaderMap, body: &[u8]) -> Result<SubmittedSubscribe, ApiError> {
    let parsed = response::Fields::parse_json_body(body, content_type(headers));
    let mut object = parsed.object().clone();
    parsed.finish()?;
    view::normalize_empty_strings(&mut object);
    if let Some(source) = legacy_media_source(&object).cloned() {
        object.insert("media_source".to_owned(), source);
    }
    if let Some(note) = object.get_mut("note") {
        *note = view::normalize_note(note);
    }
    let mut issues = Vec::new();
    let mut fields = Fields {
        object: &object,
        location: vec![json!("body")],
        issues: &mut issues,
    };
    let mut out = Map::new();
    for (name, kind) in &view::VIEW_FIELDS {
        let value = match kind {
            _ if *name == "search_interval" => search_interval(&mut fields),
            view::FieldKind::Text => fields.text(name),
            view::FieldKind::Int => fields.int(name, Value::Null),
            view::FieldKind::Float => fields.float(name, Value::Null),
            view::FieldKind::IntList => int_list(&mut fields, name),
            view::FieldKind::TextList => fields.str_list(name),
            view::FieldKind::IntMap => int_map(&mut fields, name),
            view::FieldKind::Source => fields.media_source(name, object.get(*name)),
            view::FieldKind::Status => {
                check_execution_status(&mut fields);
                Value::Null
            }
        };
        if object.contains_key(*name) {
            out.insert((*name).to_owned(), value);
        }
    }
    if issues.is_empty() {
        let field = |name: &str| out.get(name).cloned().unwrap_or_default();
        match validate_identity(&object, &field("media_source"), &field("media_id")) {
            Ok(id) => {
                if let Some(slot) = out.get_mut("media_id") {
                    *slot = id;
                }
            }
            Err(message) => issues.push(ValidationIssue::new(
                &["body"],
                format!("Value error, {message}"),
                "value_error",
            )),
        }
    }
    if issues.is_empty() {
        Ok(SubmittedSubscribe(out))
    } else {
        Err(ApiError::validation(issues))
    }
}

impl SubmittedSubscribe {
    /// 提交的媒体类型。
    pub(super) fn media_type(&self) -> Option<&str> {
        self.0.get("type").and_then(Value::as_str)
    }

    fn int(&self, field: &str) -> Option<i64> {
        self.0.get(field).and_then(Value::as_i64)
    }

    /// 公共写入字段（`to_public_write_payload(exclude_unset=True)`）。
    pub(super) fn write_payload(&self) -> Map<String, Value> {
        let mut payload = self.0.clone();
        payload.retain(|name, _| !view::WRITE_EXCLUDED_FIELDS.contains(&name.as_str()));
        let blank = |name: &str| {
            payload
                .get(name)
                .and_then(Value::as_str)
                .is_none_or(|text| py_strip(text).is_empty())
        };
        if payload.get("media_category").is_some_and(py_truthy) && blank("media_category_id") {
            payload.shift_remove("media_category_id");
        }
        payload
    }

    /// 由锁内的当前订阅推导写入字段；提交内容不能保存时返回说明。
    fn changes(&self, current: &SubscriptionSnapshot) -> Result<Map<String, Value>, String> {
        let mut payload = self.write_payload();
        protect_core_fields(&mut payload, current)?;
        if self.0.contains_key("media_source") || self.0.contains_key("media_id") {
            let text = |name: &str| self.0.get(name).and_then(Value::as_str);
            let (source, media_id) = match resolve_explicit(text("media_source"), text("media_id"))
            {
                Some((source, media_id)) => (Value::from(source), Value::from(media_id)),
                None if text("media_source").is_none() && text("media_id").is_none() => {
                    (Value::Null, Value::Null)
                }
                None => {
                    return Err(
                        "更新媒体身份时必须同时提供有效的 media_source 和 media_id".to_owned()
                    );
                }
            };
            payload.insert("media_source".to_owned(), source);
            payload.insert("media_id".to_owned(), media_id);
        }
        payload.insert(
            "username".to_owned(),
            Value::from(current.username.as_deref()),
        );
        if self.0.contains_key("total_episode") {
            let submitted = self.int("total_episode");
            let known = current.total_episode.unwrap_or(0);
            if let Some(total) = submitted.filter(|total| *total != 0 && *total > known) {
                // 扩大目标范围时，新增的集数还没有下载，计入缺失
                let lack = current.lack_episode.unwrap_or(0) + (total - known);
                payload.insert("lack_episode".to_owned(), json!(lack));
            }
            if submitted != current.total_episode {
                payload.insert("manual_total_episode".to_owned(), json!(1));
            }
        }
        Ok(payload)
    }
}

/// 名称与类型不被空白提交清空，英文媒体类型归一（`_sanitize_subscribe_core_fields`）。
fn protect_core_fields(
    payload: &mut Map<String, Value>,
    current: &SubscriptionSnapshot,
) -> Result<(), String> {
    let submitted = |payload: &Map<String, Value>, name: &str| {
        payload.get(name).map(|value| {
            let text = value.as_str().unwrap_or("");
            py_strip(text).to_owned()
        })
    };
    let keep = |payload: &mut Map<String, Value>, name: &str, original: Option<&str>| match original
        .filter(|text| !text.is_empty())
    {
        Some(text) => {
            payload.insert(name.to_owned(), Value::from(text));
        }
        None => {
            payload.shift_remove(name);
        }
    };
    if submitted(payload, "name").is_some_and(|name| name.is_empty()) {
        keep(payload, "name", Some(&current.name));
    }
    let Some(raw) = submitted(payload, "type") else {
        return Ok(());
    };
    if raw.is_empty() {
        keep(payload, "type", current.media_type.as_deref());
        return Ok(());
    }
    let kind = type_from_agent(&raw)
        .or_else(|| media_type_from_value(&raw))
        .ok_or_else(|| format!("订阅媒体类型无效：{raw}"))?;
    payload.insert("type".to_owned(), Value::from(kind.as_str()));
    Ok(())
}

/// `PUT /subscribe/`：更新订阅。
async fn update_subscribe(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let submitted = submitted(&headers, &body)?;
    crate::access::ensure(ctx.user()?, "subscription.update", submitted.media_type())?;
    let actor = actor(&ctx)?;
    let Some(subscribe_id) = submitted.int("id") else {
        return Ok(response::fail(MISSING));
    };
    let outcome = state
        .subscription_service(&state.auth()?)
        .await
        .update(subscribe_id, &actor, "update", |current| {
            submitted.changes(current)
        })
        .await;
    match outcome {
        Ok(UpdateOutcome::Updated(_)) => Ok(success(true)),
        Ok(UpdateOutcome::Missing) => Ok(success(false)),
        Ok(UpdateOutcome::Rejected(message)) => Ok(response::fail(&message)),
        Err(SubscribeError::IdentityConflict) => {
            Ok(response::fail("目标媒体身份已有订阅，当前修改已取消"))
        }
        Err(SubscribeError::Invalid(error)) => {
            tracing::error!("订阅分类设置无效：{error}");
            let message = "订阅分类设置无效，请重新选择分类后重试";
            Ok(response::fail(message))
        }
        Err(error) => Err(internal(&error)),
    }
}

/// `PUT /subscribe/status/{subid}`：更新订阅状态。
async fn update_status(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let subscribe_id = ctx.path.int("subid").unwrap_or_default();
    let status = ctx.query.str("state").unwrap_or_default();
    if !matches!(status, "R" | "P" | "S") {
        return Ok(response::fail("无效的订阅状态"));
    }
    let change = state
        .subscription_service(&state.auth()?)
        .await
        .update_status(subscribe_id, status, &actor(&ctx)?)
        .await
        .map_err(|e| internal(&e))?;
    Ok(success(change.is_some()))
}

/// `GET|POST /subscribe/reset/{subid}`：重置订阅。
async fn reset_subscribe(
    State(state): State<AppState>,
    Path(raw): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let subscribe_id = path_int("subid", &raw)?;
    let change = state
        .subscription_service(&state.auth()?)
        .await
        .reset(subscribe_id, &actor(&ctx)?)
        .await
        .map_err(|e| internal(&e))?;
    Ok(success(change.is_some()))
}

// ---------------------------------------------------------------------------
// 删除
// ---------------------------------------------------------------------------

/// `DELETE /subscribe/{subscribe_id}`：删除订阅。
async fn delete_subscribe(
    State(state): State<AppState>,
    Path(raw): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let subscribe_id = path_int("subscribe_id", &raw)?;
    let status = state
        .subscription_service(&state.auth()?)
        .await
        .delete(subscribe_id, &actor(&ctx)?)
        .await
        .map_err(|e| internal(&e))?;
    deletion(status, MISSING, "无权删除该订阅")
}

/// `DELETE /subscribe/media/{media_id}`：删除该媒体身份下可访问的订阅；没有匹配也算成功。
async fn delete_by_media(
    State(state): State<AppState>,
    Path(media_id): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let source = ctx.query.str("media_source").unwrap_or_default();
    state
        .subscription_service(&state.auth()?)
        .await
        .delete_by_identity(source, &media_id, ctx.query.int("season"), &actor(&ctx)?)
        .await
        .map_err(|e| internal(&e))?;
    Ok(success(true))
}

/// `DELETE /subscribe/history/{history_id}`：删除订阅历史。
async fn delete_history(
    State(state): State<AppState>,
    Path(raw): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let history_id = path_int("history_id", &raw)?;
    let status = state
        .subscription_service(&state.auth()?)
        .await
        .delete_history(history_id, &actor(&ctx)?)
        .await
        .map_err(|e| internal(&e))?;
    deletion(status, "订阅历史不存在", "无权删除该订阅历史")
}
