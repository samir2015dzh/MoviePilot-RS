//! 站点仓储与站点管理接口（工单 #60；Python `app/api/endpoints/site.py` 的对应部分）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `GET /site/` | 管理用户 | 按优先级的站点列表（兼容分页，`X-Total-Count` 为精确总数） |
//! | `POST /site/` | 管理用户 | 新增站点：需要认证等级 ≥ 2 与资源包里的索引定义 |
//! | `PUT /site/` | 管理用户 | 更新站点：地址规范化为 `scheme://netloc/`，域名按地址重算 |
//! | `GET /site/{site_id}` | 管理用户 | 站点详情 |
//! | `DELETE /site/{site_id}` | 管理用户 | 删除站点 |
//! | `POST /site/priorities` | 管理用户 | 批量更新优先级 |
//! | `POST /site/cookie/{site_id}/set` | 管理用户 | 直接保存 Cookie 与 User-Agent |
//! | `GET /site/mapping` | 超级用户 | 域名到站点名的映射 |
//! | `GET /site/statistic` | 令牌 | 站点访问统计（兼容分页） |
//! | `GET /site/statistic/{site_url}` | 令牌 | 单站访问统计（未命中时为空统计） |
//! | `GET /site/userdata/latest` | 管理用户 | 各站点最新用户数据（兼容分页） |
//! | `GET /site/userdata/{site_id}` | 管理用户 | 单站用户数据（按日期筛选、兼容分页、只保留最新一条的做种明细） |
//! | `GET /site/icon/{site_id}` | 令牌 | 站点图标（Base64 或地址） |
//! | `GET /site/domain/{site_url}` | 令牌 | 按域名取站点；非超级用户不返回认证凭据 |
//! | `GET /site/rss` | 令牌 | 系统配置 `RssSites` 选中的站点（未选时为全部；兼容分页） |
//!
//! 新增站点的索引定义经 [`AppState::site_catalog`] 取得，闭源资源包接通（工单 #61、#63）前一律不可用；
//! 认证等级取认证服务的 `auth_level`（默认 1，因此新增站点在接通前会提示“用户未通过认证”）。
//! 写操作提交后向事件总线发布 `SiteUpdated`/`SiteDeleted`。`SiteUpdated` 的订阅方（补全 RSS、缓存图标、
//! 刷新用户数据、清理站点配置）与 `SiteDeleted` 的订阅方（清理订阅与搜索站点引用）随后续工单接入。

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use mp_site::mutation::{self, SiteEvent, SiteMutationOutcome};
use mp_site::{SiteFilter, SiteRecord, domain, repository};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::extract::TokenAuth;
use crate::query::{PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{
    self, ApiError, COLLECTION_PAGE_HEADER, COLLECTION_PAGE_SIZE_HEADER, COLLECTION_RESULT_HEADER,
    COLLECTION_TOTAL_HEADER, CollectionMode, Fields, ValidationIssue, int_message,
    resolve_pagination, set_header,
};
use crate::routes::history::content_type;
use crate::routes::system::system_config;

const PLAIN: CollectionMode = CollectionMode::Plain {
    page: None,
    count: None,
};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const USERDATA: &[Param] = &[
        Param::str("workdate"),
        Param::PAGE,
        Param::COUNT,
        Param::bool("latest_seeding_only"),
    ];
    let manage = Guard::ManageUser;
    vec![
        route(Method::GET, "/site/", manage, PAGINATION, get(read_sites)).collection(PLAIN),
        route(Method::POST, "/site/", manage, &[], post(add_site)),
        route(Method::PUT, "/site/", manage, &[], put(update_site)),
        route(
            Method::POST,
            "/site/priorities",
            manage,
            &[],
            post(update_priorities),
        ),
        route(
            Method::POST,
            "/site/cookie/{site_id}/set",
            manage,
            &[],
            post(set_cookie),
        ),
        route(
            Method::GET,
            "/site/userdata/latest",
            manage,
            PAGINATION,
            get(userdata_latest),
        )
        .collection(PLAIN),
        route(
            Method::GET,
            "/site/userdata/{site_id}",
            manage,
            USERDATA,
            get(read_userdata),
        )
        .collection(PLAIN),
        route(
            Method::GET,
            "/site/icon/{site_id}",
            Guard::Token,
            &[],
            get(site_icon),
        ),
        route(
            Method::GET,
            "/site/domain/{site_url}",
            Guard::Token,
            &[],
            get(read_site_by_domain),
        ),
        route(
            Method::GET,
            "/site/statistic/{site_url}",
            Guard::Token,
            &[],
            get(read_statistic_by_domain),
        ),
        route(
            Method::GET,
            "/site/statistic",
            Guard::Token,
            PAGINATION,
            get(read_statistics),
        )
        .collection(PLAIN),
        route(
            Method::GET,
            "/site/rss",
            Guard::Token,
            PAGINATION,
            get(read_rss_sites),
        )
        .collection(PLAIN),
        route(
            Method::GET,
            "/site/mapping",
            Guard::Superuser,
            &[],
            get(site_mapping),
        ),
        route(Method::GET, "/site/{site_id}", manage, &[], get(read_site)),
        route(
            Method::DELETE,
            "/site/{site_id}",
            manage,
            &[],
            delete(delete_site),
        ),
    ]
}

fn site_error(error: &mp_site::SiteError) -> ApiError {
    ApiError::internal(error)
}

/// 路径中的 `site_id`（pydantic 宽松整数）。
fn path_site_id(raw: &str) -> Result<i64, ApiError> {
    match mp_auth::lax::optional_int(Some(&Value::String(raw.to_owned()))) {
        Ok(Some(id)) => Ok(id),
        Ok(None) => Err(ApiError::validation(vec![ValidationIssue::new(
            &["path", "site_id"],
            int_message("int_parsing"),
            "int_parsing",
        )])),
        Err(e) => Err(ApiError::validation(vec![ValidationIssue::new(
            &["path", "site_id"],
            int_message(e.0),
            e.0,
        )])),
    }
}

fn page_window(ctx: &Ctx) -> Option<(i64, i64)> {
    resolve_pagination(ctx.query.int("page"), ctx.query.int("count"))
}

fn not_found(site_id: i64) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, format!("站点 {site_id} 不存在"))
}

/// 普通登录用户可读的站点：pydantic `Site` 响应模型下，未返回的认证凭据补成 `null`。
fn readable(site: &SiteRecord, super_user: bool) -> Value {
    let mut value = site.to_schema();
    if !super_user && let Value::Object(map) = &mut value {
        for key in ["rss", "cookie", "apikey", "token"] {
            map.insert(key.to_owned(), Value::Null);
        }
    }
    value
}

fn publish(state: &AppState, outcome: &SiteMutationOutcome) {
    let Some(event) = &outcome.event else {
        return;
    };
    state.record_site_event(event);
    if let Some(bus) = state.event_bus() {
        let (kind, data) = match event {
            SiteEvent::Updated(data) => (mp_runtime::event::EventType::SiteUpdated, data),
            SiteEvent::Deleted(data) => (mp_runtime::event::EventType::SiteDeleted, data),
        };
        bus.post(kind, Some(data.clone()), None);
    }
}

fn outcome_response(outcome: &SiteMutationOutcome) -> Response {
    response::reply(outcome.success, &outcome.message, Value::Null)
}

/// 普通集合语义的响应头（与 [`response::collection`] 的 `Plain` 分支相同），正文为给定信封。
fn plain_headers(mut response: Response, ctx: &Ctx, shown: usize, total: i64) -> Response {
    set_header(&mut response, COLLECTION_TOTAL_HEADER, total.to_string());
    set_header(&mut response, COLLECTION_RESULT_HEADER, shown.to_string());
    if let Some(page) = ctx.query.raw_int("page") {
        set_header(&mut response, COLLECTION_PAGE_HEADER, page.to_string());
    }
    if let Some(count) = ctx.query.raw_int("count") {
        set_header(
            &mut response,
            COLLECTION_PAGE_SIZE_HEADER,
            count.to_string(),
        );
    }
    response
}

fn total_u64(total: i64) -> Option<u64> {
    u64::try_from(total).ok()
}

// ---------------------------------------------------------------------------
// 查询
// ---------------------------------------------------------------------------

/// `GET /site/`：按优先级的站点列表。
async fn read_sites(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let mut conn = service
        .pool()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let filter = SiteFilter::default();
    let total = repository::count_sites(&mut conn, &filter)
        .await
        .map_err(|e| site_error(&e))?;
    let sites = repository::list_ordered(&mut conn, &filter, page_window(&ctx))
        .await
        .map_err(|e| site_error(&e))?;
    let items = sites.iter().map(SiteRecord::to_schema).collect();
    Ok(response::collection(
        &ctx.query,
        PLAIN,
        items,
        total_u64(total),
    ))
}

/// `GET /site/{site_id}`：站点详情。
async fn read_site(
    State(state): State<AppState>,
    Path(site_id): Path<String>,
) -> Result<Response, ApiError> {
    let site_id = path_site_id(&site_id)?;
    let service = state.auth()?;
    let mut conn = service
        .pool()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let site = repository::get(&mut conn, site_id)
        .await
        .map_err(|e| site_error(&e))?
        .ok_or_else(|| not_found(site_id))?;
    Ok(response::ok(site.to_schema()))
}

/// `GET /site/domain/{site_url}`：按域名取站点。
async fn read_site_by_domain(
    State(state): State<AppState>,
    TokenAuth(token): TokenAuth,
    Path(site_url): Path<String>,
) -> Result<Response, ApiError> {
    let domain = domain::site_domain(Some(&site_url)).map_err(|e| ApiError::internal(&e))?;
    let service = state.auth()?;
    let mut conn = service
        .pool()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let site = repository::get_by_domain(&mut conn, &domain)
        .await
        .map_err(|e| site_error(&e))?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("站点 {domain} 不存在")))?;
    Ok(response::ok(readable(
        &site,
        token.super_user == Some(true),
    )))
}

/// `GET /site/mapping`：域名到站点名的映射。
async fn site_mapping(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let sites = match service.pool().acquire().await {
        Ok(mut conn) => repository::list_ordered(&mut conn, &SiteFilter::default(), None)
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    Ok(match sites {
        Ok(sites) => {
            let mut mapping = Map::new();
            for site in sites {
                if let Some(domain) = site.domain.filter(|d| !d.is_empty())
                    && !site.name.is_empty()
                {
                    mapping.insert(domain, Value::String(site.name));
                }
            }
            response::ok(Value::Object(mapping))
        }
        Err(error) => response::fail(&format!("获取映射失败：{error}")),
    })
}

/// `GET /site/statistic/{site_url}`：单站访问统计。
async fn read_statistic_by_domain(
    State(state): State<AppState>,
    Path(site_url): Path<String>,
) -> Result<Response, ApiError> {
    let domain = domain::site_domain(Some(&site_url)).map_err(|e| ApiError::internal(&e))?;
    let service = state.auth()?;
    let mut conn = service
        .pool()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let statistic = repository::statistic_by_domain(&mut conn, &domain)
        .await
        .map_err(|e| site_error(&e))?;
    let data = match statistic {
        Some(statistic) => statistic.to_schema().map_err(|e| site_error(&e))?,
        None => mp_site::SiteStatisticRecord::empty_schema(&domain),
    };
    Ok(response::ok(data))
}

/// `GET /site/statistic`：全部站点访问统计。
async fn read_statistics(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let mut conn = service
        .pool()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let total = repository::count_statistics(&mut conn)
        .await
        .map_err(|e| site_error(&e))?;
    let items = repository::list_statistics(&mut conn, page_window(&ctx))
        .await
        .map_err(|e| site_error(&e))?
        .iter()
        .map(mp_site::SiteStatisticRecord::to_schema)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| site_error(&e))?;
    Ok(response::collection(
        &ctx.query,
        PLAIN,
        items,
        total_u64(total),
    ))
}

/// `GET /site/userdata/latest`：各站点最新用户数据。
async fn userdata_latest(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let mut conn = service
        .pool()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let total = repository::count_userdata_latest(&mut conn)
        .await
        .map_err(|e| site_error(&e))?;
    let items = repository::userdata_latest(&mut conn, page_window(&ctx))
        .await
        .map_err(|e| site_error(&e))?
        .iter()
        .map(mp_site::SiteUserDataRecord::to_schema)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| site_error(&e))?;
    Ok(response::collection(
        &ctx.query,
        PLAIN,
        items,
        total_u64(total),
    ))
}

/// `GET /site/userdata/{site_id}`：单站用户数据。
async fn read_userdata(
    State(state): State<AppState>,
    Path(site_id): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let site_id = path_site_id(&site_id)?;
    let service = state.auth()?;
    let mut conn = service
        .pool()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let site = repository::get(&mut conn, site_id)
        .await
        .map_err(|e| site_error(&e))?
        .ok_or_else(|| not_found(site_id))?;
    let Some(domain) = site.domain.filter(|d| !d.is_empty()) else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!("站点 {site_id} 未配置域名"),
        ));
    };
    let workdate = ctx.query.str("workdate");
    let total = repository::count_userdata_by_domain(&mut conn, &domain, workdate)
        .await
        .map_err(|e| site_error(&e))?;
    let records = repository::userdata_by_domain(&mut conn, &domain, workdate, page_window(&ctx))
        .await
        .map_err(|e| site_error(&e))?;
    if records.is_empty() {
        let response = response::reply(false, "", Value::Array(Vec::new()));
        return Ok(plain_headers(response, &ctx, 0, total));
    }
    let mut items = records
        .iter()
        .map(mp_site::SiteUserDataRecord::to_schema)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| site_error(&e))?;
    if ctx.query.bool("latest_seeding_only") == Some(true) {
        let key = |r: &mp_site::SiteUserDataRecord| {
            (
                r.updated_day.clone().unwrap_or_default(),
                r.updated_time.clone().unwrap_or_default(),
            )
        };
        let mut latest = 0;
        for (index, record) in records.iter().enumerate() {
            if key(record) > key(&records[latest]) {
                latest = index;
            }
        }
        for (index, item) in items.iter_mut().enumerate() {
            if index != latest
                && let Value::Object(map) = item
            {
                map.insert("seeding_info".to_owned(), Value::Array(Vec::new()));
            }
        }
    }
    Ok(response::collection(
        &ctx.query,
        PLAIN,
        items,
        total_u64(total),
    ))
}

/// `GET /site/icon/{site_id}`：站点图标。
async fn site_icon(
    State(state): State<AppState>,
    Path(site_id): Path<String>,
) -> Result<Response, ApiError> {
    let site_id = path_site_id(&site_id)?;
    let service = state.auth()?;
    let mut conn = service
        .pool()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let site = repository::get(&mut conn, site_id)
        .await
        .map_err(|e| site_error(&e))?
        .ok_or_else(|| not_found(site_id))?;
    let Some(domain) = site.domain.filter(|d| !d.is_empty()) else {
        return Ok(response::fail("站点域名未配置"));
    };
    let icon = repository::icon_by_domain(&mut conn, &domain)
        .await
        .map_err(|e| site_error(&e))?;
    Ok(match icon {
        Some(icon) => response::ok(json!({"icon": icon.icon()})),
        None => response::fail("站点图标不存在！"),
    })
}

/// Python `_normalize_site_ids`：配置里的站点标识按 `int()` 转换，无法转换的跳过，保序去重。
fn normalize_site_ids(values: &Value) -> Vec<i64> {
    let items: Vec<Value> = match values {
        Value::Array(items) => items.clone(),
        Value::String(s) => s.chars().map(|c| Value::String(c.to_string())).collect(),
        Value::Object(map) => map.keys().map(|k| Value::String(k.clone())).collect(),
        _ => Vec::new(),
    };
    let mut out: Vec<i64> = Vec::new();
    for item in &items {
        let id = match item {
            Value::Null | Value::Array(_) | Value::Object(_) => None,
            other => mp_auth::lax::py_int(other),
        };
        if let Some(id) = id
            && !out.contains(&id)
        {
            out.push(id);
        }
    }
    out
}

/// `GET /site/rss`：`RssSites` 选中的站点。
async fn read_rss_sites(
    State(state): State<AppState>,
    TokenAuth(token): TokenAuth,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let selected = system_config(&service, "RssSites").await?;
    let filter = SiteFilter {
        site_ids: mp_auth::lax::py_truthy(&selected).then(|| normalize_site_ids(&selected)),
        ..SiteFilter::default()
    };
    let mut conn = service
        .pool()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let total = repository::count_sites(&mut conn, &filter)
        .await
        .map_err(|e| site_error(&e))?;
    let sites = repository::list_ordered(&mut conn, &filter, page_window(&ctx))
        .await
        .map_err(|e| site_error(&e))?;
    let super_user = token.super_user == Some(true);
    let items = sites.iter().map(|s| readable(s, super_user)).collect();
    Ok(response::collection(
        &ctx.query,
        PLAIN,
        items,
        total_u64(total),
    ))
}

// ---------------------------------------------------------------------------
// 写入
// ---------------------------------------------------------------------------

/// 按 pydantic `Site` 校验请求体，返回 `model_dump()`（字段顺序同模型，模型外字段忽略）。
fn site_body(headers: &HeaderMap, body: &[u8]) -> Result<Map<String, Value>, ApiError> {
    #[derive(Clone, Copy)]
    enum Ty {
        Int,
        Str,
        Bool,
        Json,
    }
    const FIELDS: [(&str, Ty, Value); 21] = [
        ("id", Ty::Int, Value::Null),
        ("name", Ty::Str, Value::Null),
        ("domain", Ty::Str, Value::Null),
        ("url", Ty::Str, Value::Null),
        ("pri", Ty::Int, Value::Null),
        ("rss", Ty::Str, Value::Null),
        ("cookie", Ty::Str, Value::Null),
        ("ua", Ty::Str, Value::Null),
        ("apikey", Ty::Str, Value::Null),
        ("token", Ty::Str, Value::Null),
        ("proxy", Ty::Int, Value::Null),
        ("filter", Ty::Str, Value::Null),
        ("render", Ty::Int, Value::Null),
        ("public", Ty::Int, Value::Null),
        ("note", Ty::Json, Value::Null),
        ("timeout", Ty::Int, Value::Null),
        ("limit_interval", Ty::Int, Value::Null),
        ("limit_count", Ty::Int, Value::Null),
        ("limit_seconds", Ty::Int, Value::Null),
        ("is_active", Ty::Bool, Value::Null),
        ("downloader", Ty::Str, Value::Null),
    ];
    let defaults = |name: &str| -> Value {
        match name {
            "pri" | "proxy" | "render" | "public" => json!(0),
            "timeout" => json!(15),
            "is_active" => json!(true),
            _ => Value::Null,
        }
    };
    let fields = Fields::parse_json_body(body, content_type(headers));
    if !fields.body_ok() {
        fields.finish()?;
        return Err(ApiError::internal(&"请求体解析失败"));
    }
    let mut issues = Vec::new();
    let mut out = Map::new();
    for (name, ty, _) in &FIELDS {
        let value = match fields.raw(name) {
            None => defaults(name),
            Some(Value::Null) => Value::Null,
            Some(raw) => match ty {
                Ty::Json => raw.clone(),
                Ty::Str => {
                    if let Value::String(s) = raw {
                        Value::String(s.clone())
                    } else {
                        issues.push(ValidationIssue::new(
                            &["body", name],
                            "Input should be a valid string",
                            "string_type",
                        ));
                        Value::Null
                    }
                }
                Ty::Int => match mp_auth::lax::optional_int(Some(raw)) {
                    Ok(Some(n)) => json!(n),
                    Ok(None) => Value::Null,
                    Err(e) => {
                        issues.push(ValidationIssue::new(&["body", name], int_message(e.0), e.0));
                        Value::Null
                    }
                },
                Ty::Bool => match mp_auth::lax::lax_bool(raw) {
                    Ok(b) => Value::Bool(b),
                    Err(e) => {
                        let message = if e.0 == "bool_parsing" {
                            "Input should be a valid boolean, unable to interpret input"
                        } else {
                            "Input should be a valid boolean"
                        };
                        issues.push(ValidationIssue::new(&["body", name], message, e.0));
                        Value::Null
                    }
                },
            },
        };
        out.insert((*name).to_owned(), value);
    }
    if !issues.is_empty() {
        return Err(ApiError::validation(issues));
    }
    Ok(out)
}

/// `POST /site/`：新增站点。
async fn add_site(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let payload = site_body(&headers, &body)?;
    let service = state.auth()?;
    let catalog = state.site_catalog();
    let now = mp_runtime::clock::format_local(jiff::Timestamp::now());
    let outcome = mutation::create(
        service.pool(),
        &payload,
        service.auth_level(),
        catalog.as_ref(),
        &now,
    )
    .await
    .map_err(|e| site_error(&e))?;
    publish(&state, &outcome);
    Ok(outcome_response(&outcome))
}

/// `PUT /site/`：更新站点。
async fn update_site(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let payload = site_body(&headers, &body)?;
    let service = state.auth()?;
    let outcome = mutation::update(service.pool(), &payload)
        .await
        .map_err(|e| site_error(&e))?;
    publish(&state, &outcome);
    Ok(outcome_response(&outcome))
}

/// `POST /site/cookie/{site_id}/set`：直接保存 Cookie 与 User-Agent。
async fn set_cookie(
    State(state): State<AppState>,
    Path(site_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let site_id = path_site_id(&site_id)?;
    let mut fields = Fields::parse_json_body(&body, content_type(&headers));
    let cookie = fields.required_str("cookie");
    let ua = if fields.body_ok() {
        fields.optional_str("ua")
    } else {
        Some(None)
    };
    fields.finish()?;
    let (Some(cookie), Some(ua)) = (cookie, ua) else {
        return Err(ApiError::internal(&"请求体解析失败"));
    };
    let service = state.auth()?;
    let outcome = mutation::set_cookie(service.pool(), site_id, &cookie, ua.as_deref())
        .await
        .map_err(|e| site_error(&e))?;
    publish(&state, &outcome);
    Ok(outcome_response(&outcome))
}

/// `POST /site/priorities` 的请求体：`List[SitePriorityUpdate]`。
fn priorities_body(headers: &HeaderMap, body: &[u8]) -> Result<Vec<(i64, i64)>, ApiError> {
    let list_issue = |location: Vec<Value>, message: &str, error_type: &'static str| {
        ApiError::validation(vec![ValidationIssue {
            location,
            message: message.to_owned(),
            error_type,
        }])
    };
    if body.is_empty() {
        return Err(list_issue(vec![json!("body")], "Field required", "missing"));
    }
    if !crate::response::is_json_content_type(content_type(headers)) {
        return Err(list_issue(
            vec![json!("body")],
            "Input should be a valid list",
            "list_type",
        ));
    }
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        // 与单个模型参数相同的 JSON 错误位置。
        let fields = Fields::parse_json_body(body, content_type(headers));
        fields.finish()?;
        return Err(ApiError::internal(&"请求体解析失败"));
    };
    let Value::Array(items) = value else {
        return Err(list_issue(
            vec![json!("body")],
            "Input should be a valid list",
            "list_type",
        ));
    };
    let mut issues = Vec::new();
    let mut out = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let Value::Object(object) = item else {
            issues.push(ValidationIssue {
                location: vec![json!("body"), json!(index)],
                message: "Input should be a valid dictionary or object to extract fields from"
                    .to_owned(),
                error_type: "model_attributes_type",
            });
            continue;
        };
        let mut read = |name: &str| -> Option<i64> {
            let location = vec![json!("body"), json!(index), json!(name)];
            match object.get(name) {
                None => {
                    issues.push(ValidationIssue {
                        location,
                        message: "Field required".to_owned(),
                        error_type: "missing",
                    });
                    None
                }
                Some(raw) => match mp_auth::lax::optional_int(Some(raw)) {
                    Ok(Some(n)) => Some(n),
                    Ok(None) => {
                        issues.push(ValidationIssue {
                            location,
                            message: "Input should be a valid integer".to_owned(),
                            error_type: "int_type",
                        });
                        None
                    }
                    Err(e) => {
                        issues.push(ValidationIssue {
                            location,
                            message: int_message(e.0).to_owned(),
                            error_type: e.0,
                        });
                        None
                    }
                },
            }
        };
        let id = read("id");
        let pri = read("pri");
        if let (Some(id), Some(pri)) = (id, pri) {
            out.push((id, pri));
        }
    }
    if !issues.is_empty() {
        return Err(ApiError::validation(issues));
    }
    Ok(out)
}

/// `POST /site/priorities`：批量更新优先级。
async fn update_priorities(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let priorities = priorities_body(&headers, &body)?;
    let service = state.auth()?;
    let outcome = mutation::update_priorities(service.pool(), &priorities)
        .await
        .map_err(|e| site_error(&e))?;
    Ok(outcome_response(&outcome))
}

/// `DELETE /site/{site_id}`：删除站点。
async fn delete_site(
    State(state): State<AppState>,
    Path(site_id): Path<String>,
) -> Result<Response, ApiError> {
    let site_id = path_site_id(&site_id)?;
    let service = state.auth()?;
    let outcome = mutation::delete(service.pool(), site_id)
        .await
        .map_err(|e| site_error(&e))?;
    publish(&state, &outcome);
    Ok(outcome_response(&outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rss_site_ids() {
        assert_eq!(
            normalize_site_ids(&json!([3, "1", "x", 99, 3, 2.0, true, null])),
            vec![3, 1, 99, 2]
        );
        assert!(normalize_site_ids(&json!(["x", null])).is_empty());
    }
}
