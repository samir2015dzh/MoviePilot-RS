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
//! | `GET\|POST /site/cookie/{site_id}` | 管理用户 | 用账号密码仿真登录，更新 Cookie 与 User-Agent（#70） |
//! | `POST /site/cookie/{site_id}/set` | 管理用户 | 直接保存 Cookie 与 User-Agent |
//! | `GET /site/mapping` | 超级用户 | 域名到站点名的映射 |
//! | `GET /site/statistic` | 令牌 | 站点访问统计（兼容分页） |
//! | `GET /site/statistic/{site_url}` | 令牌 | 单站访问统计（未命中时为空统计） |
//! | `GET /site/userdata/latest` | 管理用户 | 各站点最新用户数据（兼容分页） |
//! | `GET /site/userdata/{site_id}` | 管理用户 | 单站用户数据（按日期筛选、兼容分页、只保留最新一条的做种明细） |
//! | `POST /site/userdata/{site_id}` | 管理用户 | 立即刷新单站用户数据并返回（#68） |
//! | `GET /site/icon/{site_id}` | 令牌 | 站点图标（Base64 或地址） |
//! | `GET /site/domain/{site_url}` | 令牌 | 按域名取站点；非超级用户不返回认证凭据 |
//! | `GET /site/rss` | 令牌 | 系统配置 `RssSites` 选中的站点（未选时为全部；兼容分页） |
//! | `GET /site/auth` | 令牌 | 资源包的认证站点（工单 #63） |
//! | `POST /site/auth` | 超级用户 | 用户站点认证：参数规范成 `站点_字段`，成功后保存 `UserSiteAuthParams`（#63） |
//! | `GET /site/supporting` | 超级用户 | 资源包的内置站点目录（#63） |
//! | `GET /site/category/{site_id}` | 令牌 | 站点分类：索引定义里列表值的分类按配置顺序合并去重（可选分页，#63） |
//! | `GET\|POST /site/reset` | 超级用户 | 清空站点、清空 `IndexerSites`/`RssSites`、触发 `cookiecloud`（#63） |
//! | `GET\|POST /site/cookiecloud` | 超级用户 | 在后台启动 `cookiecloud` 定时任务（#66） |
//! | `GET /site/test/{site_id}` | 令牌 | 测试站点连通性与登录状态（#67） |
//! | `GET /site/resource/{site_id}` | 管理用户 | 浏览或搜索站点种子，页码从 0 开始（#67） |
//! | `GET /site/media/{media_type}` | 管理用户 | 支持指定媒体类型的启用站点（兼容分页，#67） |
//! | `GET /site/agent` | 登录用户 | 按状态与名称筛选站点；非超级用户不返回认证凭据（兼容分页，#67） |
//!
//! 新增站点的索引定义经 [`AppState::site_catalog`] 取得（站点资源服务注入后来自闭源资源包）；认证等级取认证服务的
//! `auth_level`（站点资源服务缓存的等级，未认证为 1）。
//!
//! 用户认证成功后 Python 会重新初始化插件、插件定时任务、命令与插件接口；Rust 版还没有插件（P8b），这一步省略。
//! 写操作提交后向事件总线发布 `SiteUpdated`/`SiteDeleted`。`SiteUpdated` 的订阅方（缓存图标、刷新
//! 用户数据、清理站点配置、补全 RSS）由 `moviepilot` 登记（#68、#69）；`SiteDeleted` 的订阅方里，清理搜索
//! 站点由 `moviepilot` 登记（#73），清理订阅站点引用随订阅工单接入。

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use mp_meta::MediaType;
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
use mp_resource::auth::normalize_site_auth_params;
use mp_sitebridge::browser::BrowserCredentials;

const PLAIN: CollectionMode = CollectionMode::Plain {
    page: None,
    count: None,
};

/// 站点资源：页码从 0 开始，没有数量参数。
const RESOURCE_MODE: CollectionMode = CollectionMode::Plain {
    page: Some(0),
    count: None,
};

/// 登记的路由。
#[allow(clippy::too_many_lines)]
pub fn routes() -> Vec<Route> {
    const COOKIE: &[Param] = &[
        Param::required_str("username"),
        Param::required_str("password"),
        Param::str("code"),
    ];
    const USERDATA: &[Param] = &[
        Param::str("workdate"),
        Param::PAGE,
        Param::COUNT,
        Param::bool("latest_seeding_only"),
    ];
    const AGENT: &[Param] = &[
        Param::literal("status", &["active", "inactive", "all"]),
        Param::str("name"),
        Param::PAGE,
        Param::COUNT,
    ];
    const RESOURCE: &[Param] = &[
        Param::str("keyword"),
        Param::str("mtype"),
        Param::str("cat"),
        Param::int("page"),
    ];
    let manage = Guard::ManageUser;
    vec![
        route(
            Method::GET,
            "/site/agent",
            Guard::ActiveUser,
            AGENT,
            get(read_agent_sites),
        )
        .collection(PLAIN),
        route(
            Method::GET,
            "/site/media/{media_type}",
            manage,
            PAGINATION,
            get(read_media_sites),
        )
        .collection(PLAIN),
        route(
            Method::GET,
            "/site/test/{site_id}",
            Guard::Token,
            &[],
            get(test_site),
        ),
        route(
            Method::GET,
            "/site/resource/{site_id}",
            manage,
            RESOURCE,
            get(site_resource),
        )
        .collection(RESOURCE_MODE),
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
            Method::GET,
            "/site/cookie/{site_id}",
            manage,
            COOKIE,
            get(update_cookie),
        ),
        route(
            Method::POST,
            "/site/cookie/{site_id}",
            manage,
            &[],
            post(update_cookie_by_body),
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
            Method::POST,
            "/site/userdata/{site_id}",
            manage,
            &[],
            post(refresh_userdata),
        ),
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
        route(
            Method::GET,
            "/site/auth",
            Guard::Token,
            &[],
            get(read_auth_sites),
        ),
        route(
            Method::POST,
            "/site/auth",
            Guard::Superuser,
            &[],
            post(auth_site),
        ),
        route(
            Method::GET,
            "/site/supporting",
            Guard::Superuser,
            &[],
            get(support_sites),
        ),
        route(
            Method::GET,
            "/site/category/{site_id}",
            Guard::Token,
            PAGINATION,
            get(site_category),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/site/cookiecloud",
            Guard::Superuser,
            &[],
            get(sync_cookiecloud),
        ),
        route(
            Method::POST,
            "/site/cookiecloud",
            Guard::Superuser,
            &[],
            post(sync_cookiecloud),
        ),
        route(
            Method::GET,
            "/site/reset",
            Guard::Superuser,
            &[],
            get(reset_sites),
        ),
        route(
            Method::POST,
            "/site/reset",
            Guard::Superuser,
            &[],
            post(reset_sites),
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

/// 按筛选读取一页站点与精确总数。
async fn filtered_sites(
    state: &AppState,
    ctx: &Ctx,
    filter: &SiteFilter,
) -> Result<(Vec<SiteRecord>, i64), ApiError> {
    let service = state.auth()?;
    let mut conn = service
        .pool()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let total = repository::count_sites(&mut conn, filter)
        .await
        .map_err(|e| site_error(&e))?;
    let sites = repository::list_ordered(&mut conn, filter, page_window(ctx))
        .await
        .map_err(|e| site_error(&e))?;
    Ok((sites, total))
}

/// `GET /site/agent`：按状态与名称筛选站点；非超级用户去掉认证字段。
async fn read_agent_sites(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    const FIELDS: [&str; 17] = [
        "id",
        "name",
        "domain",
        "url",
        "pri",
        "is_active",
        "downloader",
        "ua",
        "proxy",
        "filter",
        "render",
        "public",
        "note",
        "limit_interval",
        "limit_count",
        "limit_seconds",
        "timeout",
    ];
    const SECRETS: [&str; 4] = ["rss", "cookie", "apikey", "token"];
    let filter = SiteFilter {
        is_active: match ctx.query.str("status") {
            Some("active") => Some(true),
            Some("inactive") => Some(false),
            _ => None,
        },
        name: ctx.query.str("name").map(str::to_owned),
        ..SiteFilter::default()
    };
    let secrets: &[&str] = if ctx.user()?.is_superuser {
        &SECRETS
    } else {
        &[]
    };
    let (sites, total) = filtered_sites(&state, &ctx, &filter).await?;
    let items = sites
        .iter()
        .map(|site| {
            let schema = site.to_schema();
            FIELDS
                .iter()
                .chain(secrets)
                .map(|name| {
                    let value = schema.get(*name).cloned().unwrap_or(Value::Null);
                    ((*name).to_owned(), value)
                })
                .collect::<Map<_, _>>()
                .into()
        })
        .collect();
    Ok(response::collection(
        &ctx.query,
        PLAIN,
        items,
        total_u64(total),
    ))
}

/// Agent 媒体类型名称或中文取值（`MediaType.from_agent(...) or MediaType(...)`）。
fn media_type(value: &str) -> Option<MediaType> {
    match value.trim().to_lowercase().as_str() {
        "movie" => Some(MediaType::Movie),
        "tv" => Some(MediaType::Tv),
        _ => MediaType::from_zh(value),
    }
}

/// `_indexer_supports_media_type`：站点是否应出现在该媒体类型（`movie`、`tv`）的选择列表里。
fn supports_media_type(indexer: &Value, key: &str) -> bool {
    if mp_site_access::protocol::is_music_only_indexer(indexer) {
        return false;
    }
    if let Some(declared) = indexer.get("media_type").and_then(Value::as_str) {
        let declared = declared.trim().to_lowercase();
        if matches!(declared.as_str(), "movie" | "tv") {
            return declared == key;
        }
    }
    let Some(Value::Object(categories)) = indexer.get("category") else {
        return true;
    };
    let declared = |name: &str| categories.get(name).is_some_and(mp_site_truthy);
    if declared("movie") || declared("tv") {
        return declared(key);
    }
    true
}

/// `GET /site/media/{media_type}`：支持指定媒体类型的启用站点。
async fn read_media_sites(
    State(state): State<AppState>,
    Path(raw): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let key = match media_type(&raw) {
        Some(MediaType::Movie) => "movie",
        Some(MediaType::Tv) => "tv",
        _ => {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "不支持的媒体类型"));
        }
    };
    let indexers = state
        .sites_api()?
        .indexers()
        .await
        .map_err(|e| resource_error(&e))?;
    let mut site_ids = std::collections::BTreeSet::new();
    let mut domains = std::collections::BTreeSet::new();
    for indexer in indexers.iter().filter(|i| supports_media_type(i, key)) {
        if let Some(id) = indexer.get("id") {
            site_ids.extend(normalize_site_ids(&json!([id])));
        }
        let domain = domain::site_domain(indexer.get("domain").and_then(Value::as_str))
            .map_err(|e| ApiError::internal(&e))?;
        if !domain.is_empty() {
            domains.insert(domain);
        }
    }
    let filter = SiteFilter {
        is_active: Some(true),
        site_ids: Some(site_ids.into_iter().collect()),
        domains: Some(domains.into_iter().collect()),
        ..SiteFilter::default()
    };
    let (sites, total) = filtered_sites(&state, &ctx, &filter).await?;
    let items = sites.iter().map(SiteRecord::to_schema).collect();
    Ok(response::collection(
        &ctx.query,
        PLAIN,
        items,
        total_u64(total),
    ))
}

/// 按主键取站点；不存在时为 404。
async fn site_by_id(state: &AppState, site_id: i64) -> Result<SiteRecord, ApiError> {
    let service = state.auth()?;
    let mut conn = service
        .pool()
        .acquire()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    repository::get(&mut conn, site_id)
        .await
        .map_err(|e| site_error(&e))?
        .ok_or_else(|| not_found(site_id))
}

/// `GET /site/test/{site_id}`：站点连接测试。
async fn test_site(
    State(state): State<AppState>,
    Path(site_id): Path<String>,
) -> Result<Response, ApiError> {
    let site = site_by_id(&state, path_site_id(&site_id)?).await?;
    let Some(domain) = site.domain.filter(|d| !d.is_empty()) else {
        return Ok(response::reply(false, "站点域名未配置", Value::Null));
    };
    let (success, message) = state
        .site_access(&state.auth()?)
        .test_site(&domain)
        .await
        .map_err(|e| site_error(&e))?;
    Ok(response::reply(success, &message, Value::Null))
}

/// `POST /site/userdata/{site_id}`：刷新站点用户数据。
async fn refresh_userdata(
    State(state): State<AppState>,
    Path(site_id): Path<String>,
) -> Result<Response, ApiError> {
    let site = site_by_id(&state, path_site_id(&site_id)?).await?;
    let Some(domain) = site.domain.filter(|d| !d.is_empty()) else {
        return Ok(response::reply(false, "站点域名未配置", Value::Null));
    };
    let indexer = state
        .sites_api()?
        .indexer(&domain)
        .await
        .map_err(|e| resource_error(&e))?;
    if !mp_site_truthy(&indexer) {
        let message = "站点不支持索引或未通过用户认证！";
        return Ok(response::reply(false, message, Value::Null));
    }
    let site_data = state.site_data(&state.auth()?);
    // 客户端中途断开时仍刷新到底，未读消息已在站点标记已读，不能丢掉通知。
    let data = tokio::spawn(async move { site_data.refresh(&indexer).await })
        .await
        .map_err(|e| ApiError::internal(&e))?
        .map_err(|e| ApiError::internal(&e))?;
    let data = data.unwrap_or_default();
    if !data.get("userid").is_some_and(mp_site_truthy) {
        let message = data
            .get("err_msg")
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
            .unwrap_or("未获取到站点用户数据，请检查 Cookie 是否有效！");
        return Ok(response::reply(false, message, Value::Null));
    }
    Ok(response::reply(true, "", Value::Object(data)))
}

/// `GET /site/resource/{site_id}`：浏览或搜索站点种子。
async fn site_resource(
    State(state): State<AppState>,
    Path(site_id): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let site = site_by_id(&state, path_site_id(&site_id)?).await?;
    let Some(domain) = site.domain.filter(|d| !d.is_empty()) else {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "站点域名未配置"));
    };
    let text = |name: &str| ctx.query.str(name).filter(|v| !v.is_empty());
    let mtype =
        match text("mtype") {
            Some(value) => Some(media_type(value).ok_or_else(|| {
                ApiError::internal(&format!("'{value}' is not a valid MediaType"))
            })?),
            None => None,
        };
    let sites = state.sites_api()?;
    tracing::info!("开始获取站点 {domain} 最新种子 ...");
    let indexer = sites
        .indexer(&domain)
        .await
        .map_err(|e| resource_error(&e))?;
    let torrents = if mp_site_truthy(&indexer) {
        state
            .site_access(&state.auth()?)
            .search_torrents(
                &indexer,
                text("keyword"),
                mtype,
                text("cat"),
                ctx.query.int("page").unwrap_or(0),
            )
            .await
            .torrents
    } else {
        tracing::error!("站点 {domain} 不存在！");
        Vec::new()
    };
    let now = jiff::Timestamp::now();
    let tz = jiff::tz::TimeZone::system();
    let mut items = Vec::with_capacity(torrents.len());
    for torrent in &torrents {
        let fields = mp_download::submission::TorrentInfo::from_dict(torrent).to_dict(now, &tz);
        let mut issues = Vec::new();
        let mut item = crate::routes::download_submit::torrent_model(&fields, &mut issues)
            .ok_or_else(|| ApiError::internal(&format!("种子字段无效：{issues:?}")))?;
        crate::torrent_secrets::hide_cookie(&mut item);
        items.push(Value::Object(item));
    }
    Ok(response::collection(&ctx.query, RESOURCE_MODE, items, None))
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

/// 登录站点并保存 Cookie。放进独立任务：浏览器登录可能要几分钟，客户端提前断开时仍完成保存（同 Python）。
async fn login_and_save(
    state: &AppState,
    site_id: i64,
    credentials: BrowserCredentials,
) -> Result<Response, ApiError> {
    let site = site_by_id(state, site_id).await.map_err(|error| {
        if error.status == StatusCode::NOT_FOUND {
            ApiError::new(StatusCode::NOT_FOUND, format!("站点 {site_id} 不存在！"))
        } else {
            error
        }
    })?;
    let outcome = save_login(state, site, credentials, false).await?;
    Ok(response::reply(
        outcome.success,
        &outcome.message,
        Value::Null,
    ))
}

/// 去掉文字里的账号；太短的值不替换，免得把普通文字换掉。
fn without<'a>(text: &str, typed: impl Iterator<Item = &'a String>) -> String {
    typed
        .filter(|value| value.chars().count() >= 3)
        .fold(text.to_owned(), |text, value| {
            text.replace(value.as_str(), "[已隐藏]")
        })
}

/// 用账号登录一个站点并保存 Cookie，成功后补全 RSS 链接。`same_host` 见 [`mp_site_access::LoginRequest::same_host`]。
pub(crate) async fn save_login(
    state: &AppState,
    site: SiteRecord,
    credentials: BrowserCredentials,
    same_host: bool,
) -> Result<mp_site_access::cookie::CookieUpdate, ApiError> {
    let service = state.auth()?;
    let login = state.site_login();
    let state = state.clone();
    // 站点给出的失败原因里可能带着刚填写的账号，不能写进日志。
    let typed = [
        Some(credentials.username.clone()),
        Some(credentials.password.clone()),
        credentials.two_step_code.clone(),
    ];
    tokio::spawn(async move {
        let outcome = mp_site_access::cookie::update_cookie(
            service.pool(),
            login.as_ref(),
            &site,
            credentials,
            same_host,
        )
        .await;
        match &outcome {
            Ok(update) if update.success => {
                tracing::info!("站点【{}】Cookie&UA更新成功", site.name);
            }
            Ok(update) => {
                let reason = without(&update.message, typed.iter().flatten());
                tracing::error!("站点【{}】Cookie&UA更新失败：{reason}", site.name);
            }
            Err(_) => {}
        }
        // 新 Cookie 保存后补全缺失的 RSS 链接（Python `ensure_site_rss`），失败只写日志。
        if let Ok(Some(domain)) = outcome.as_ref().map(|update| update.rss_domain.as_deref()) {
            let access = state.site_access(&service);
            state.rss().recovery.ensure(&access, domain, None).await;
        }
        outcome
    })
    .await
    .map_err(|e| ApiError::internal(&e))?
    .map_err(|e| site_error(&e))
}

/// `GET /site/cookie/{site_id}`：账号密码放在查询参数。
async fn update_cookie(
    State(state): State<AppState>,
    Path(site_id): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let text = |name: &str| ctx.query.str(name).map(str::to_owned);
    let credentials = BrowserCredentials {
        username: text("username").unwrap_or_default(),
        password: text("password").unwrap_or_default(),
        two_step_code: text("code"),
    };
    login_and_save(&state, path_site_id(&site_id)?, credentials).await
}

/// `POST /site/cookie/{site_id}`：账号密码放在请求体。
async fn update_cookie_by_body(
    State(state): State<AppState>,
    Path(site_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let site_id = path_site_id(&site_id)?;
    let mut fields = Fields::parse_json_body(&body, content_type(&headers));
    let username = fields.required_str("username");
    let password = fields.required_str("password");
    let code = if fields.body_ok() {
        fields.optional_str("code")
    } else {
        Some(None)
    };
    fields.finish()?;
    let (Some(username), Some(password), Some(two_step_code)) = (username, password, code) else {
        return Err(ApiError::internal(&"请求体解析失败"));
    };
    let credentials = BrowserCredentials {
        username,
        password,
        two_step_code,
    };
    login_and_save(&state, site_id, credentials).await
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
    let value = crate::response::json_body(body, content_type(headers))
        .map_err(|issue| ApiError::validation(vec![issue]))?;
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

// ---------------------------------------------------------------------------
// 资源包：认证站点、站点目录、分类与用户认证（工单 #63）
// ---------------------------------------------------------------------------

fn resource_error(error: &mp_sitebridge::BridgeError) -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("站点资源不可用：{error}"),
    )
}

/// `GET /site/auth`：可认证站点。
async fn read_auth_sites(State(state): State<AppState>) -> Result<Response, ApiError> {
    let sites = state.sites_api()?;
    let value = sites.authsites().await.map_err(|e| resource_error(&e))?;
    Ok(response::ok(value))
}

/// `GET /site/supporting`：支持的站点目录。
async fn support_sites(State(state): State<AppState>) -> Result<Response, ApiError> {
    let sites = state.sites_api()?;
    let value = sites.indexsites().await.map_err(|e| resource_error(&e))?;
    Ok(response::ok(value))
}

/// pydantic `SiteAuth.params`（`Dict[str, Union[int, str]]`，默认 `{}`）：每个值先按整数（宽松）再按文本。
fn auth_params(fields: &mut Fields) -> Result<Option<Map<String, Value>>, ()> {
    let issue = |path: &[Value], message: &str, kind: &'static str| ValidationIssue {
        location: path.to_vec(),
        message: message.to_owned(),
        error_type: kind,
    };
    match fields.raw("params").cloned() {
        None => Ok(Some(Map::new())),
        Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => {
            let mut ok = true;
            let mut out = Map::new();
            for (key, value) in map {
                let base = [json!("body"), json!("params"), json!(key)];
                let converted = match &value {
                    Value::String(_) => Some(value.clone()),
                    Value::Number(n) if n.is_i64() || n.is_u64() => Some(value.clone()),
                    Value::Bool(b) => Some(json!(i64::from(*b))),
                    Value::Number(n) => n
                        .as_f64()
                        .filter(|f| f.fract() == 0.0)
                        .and_then(|f| format!("{f:.0}").parse::<i64>().ok())
                        .map(Value::from),
                    _ => None,
                };
                if let Some(converted) = converted {
                    out.insert(key, converted);
                    continue;
                }
                ok = false;
                let (int_message, int_kind) = if value.is_number() {
                    (
                        "Input should be a valid integer, got a number with a fractional part",
                        "int_from_float",
                    )
                } else {
                    ("Input should be a valid integer", "int_type")
                };
                let mut at_int = base.to_vec();
                at_int.push(json!("int"));
                fields.issues.push(issue(&at_int, int_message, int_kind));
                let mut at_str = base.to_vec();
                at_str.push(json!("str"));
                fields.issues.push(issue(
                    &at_str,
                    "Input should be a valid string",
                    "string_type",
                ));
            }
            if ok { Ok(Some(out)) } else { Err(()) }
        }
        Some(_) => {
            fields.issues.push(ValidationIssue::new(
                &["body", "params"],
                "Input should be a valid dictionary",
                "dict_type",
            ));
            Err(())
        }
    }
}

/// `POST /site/auth`：用户站点认证。
async fn auth_site(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut fields = Fields::parse_json_body(&body, content_type(&headers));
    let (site, params) = if fields.body_ok() {
        (
            fields.optional_str("site").flatten(),
            auth_params(&mut fields).ok().flatten(),
        )
    } else {
        (None, None)
    };
    fields.finish()?;
    let (Some(site), Some(params)) = (site, params) else {
        return Ok(response::fail("请输入认证站点和认证参数"));
    };
    if site.is_empty() || params.is_empty() {
        return Ok(response::fail("请输入认证站点和认证参数"));
    }
    let sites = state.sites_api()?;
    let authsites = sites.authsites().await.map_err(|e| resource_error(&e))?;
    let params = normalize_site_auth_params(Some(&site), Some(&params), &authsites);
    if params.is_empty() {
        return Ok(response::fail("请输入认证站点和认证参数"));
    }
    let (status, message) = sites
        .check_user(Some(&site), Some(Value::Object(params.clone())))
        .await
        .map_err(|e| resource_error(&e))?;
    if status {
        let service = state.auth()?;
        let value = json!({"site": site, "params": params});
        crate::store::update_system_config(service.pool(), "UserSiteAuthParams", |_| {
            Ok::<_, std::convert::Infallible>(value)
        })
        .await
        .map_err(|e| ApiError::internal(&e))?
        .unwrap_or_else(|never| match never {});
    }
    Ok(response::reply(status, &message, Value::Null))
}

/// `GET /site/category/{site_id}`：站点分类。
async fn site_category(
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
    drop(conn);
    let Some(domain) = site.domain.filter(|d| !d.is_empty()) else {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "站点域名未配置"));
    };
    let sites = state.sites_api()?;
    let indexer = sites
        .indexer(&domain)
        .await
        .map_err(|e| resource_error(&e))?;
    if !mp_site_truthy(&indexer) {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            format!("站点 {domain} 不支持"),
        ));
    }
    let items: Vec<Value> = mp_resource::service::site_categories(&indexer)
        .iter()
        .map(mp_resource::service::category_schema)
        .collect();
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}

/// Python 真值判断（索引定义为空对象或 `None` 时不支持）。
fn mp_site_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Object(map) => !map.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(_) => true,
    }
}

/// 在后台启动 `cookiecloud` 定时任务：任务要逐站测试，不能让请求等它结束。
fn start_cookiecloud(state: &AppState, kwargs: Option<Map<String, Value>>) {
    if let Some(scheduler) = state.scheduler().cloned() {
        tokio::spawn(async move {
            scheduler.start("cookiecloud", kwargs).await;
        });
    }
}

/// `GET|POST /site/cookiecloud`：启动 `CookieCloud` 同步。
async fn sync_cookiecloud(State(state): State<AppState>) -> Response {
    start_cookiecloud(&state, None);
    response::reply(true, "CookieCloud同步任务已启动！", Value::Null)
}

/// `GET|POST /site/reset`：清空全部站点与搜索、订阅站点选择，再触发 `CookieCloud` 同步。
async fn reset_sites(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let outcome = mutation::reset(service.pool())
        .await
        .map_err(|e| site_error(&e))?;
    publish(&state, &outcome);
    for key in ["IndexerSites", "RssSites"] {
        let mut changed = false;
        crate::store::update_system_config(service.pool(), key, |current| {
            changed = *current != json!([]);
            Ok::<_, std::convert::Infallible>(json!([]))
        })
        .await
        .map_err(|e| ApiError::internal(&e))?
        .unwrap_or_else(|never| match never {});
        if changed {
            state.publish_config_changed([key], json!([])).await?;
        }
    }
    start_cookiecloud(&state, Some(crate::routes::system::manual_kwargs()));
    Ok(response::reply(
        outcome.success,
        "站点已重置！",
        Value::Null,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_accounts_stay_out_of_reasons() {
        let typed = ["member-a", "pw-secret", "ab"].map(str::to_owned);
        let clean = |text: &str| without(text, typed.iter());
        assert_eq!(
            clean("用户 member-a 的密码 pw-secret 不对"),
            "用户 [已隐藏] 的密码 [已隐藏] 不对"
        );
        // 两个字的用户名不替换，免得把普通文字换掉。
        assert_eq!(clean("Cannot open tab"), "Cannot open tab");
        assert_eq!(clean("网络连接失败"), "网络连接失败");
    }

    #[test]
    fn rss_site_ids() {
        assert_eq!(
            normalize_site_ids(&json!([3, "1", "x", 99, 3, 2.0, true, null])),
            vec![3, 1, 99, 2]
        );
        assert!(normalize_site_ids(&json!(["x", null])).is_empty());
    }
}
