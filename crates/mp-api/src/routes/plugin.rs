//! `/plugin`：内置插件的列表、配置、页面、启停、日志等级与数据（Python `endpoints/plugin.py`、
//! `endpoints/plugintarget.py`、`endpoints/pluginloglevel.py`，工单 #98），以及插件自己登记的接口（[`dispatch`]）。
//!
//! 插件编译进程序，见 `mp-plugin`；安装、市场、来源与评分等接口不移植。配置、表单、数据页与插件数据可能含站点
//! Cookie、账号密码和令牌，与 Python 一样只给超级管理员，响应与日志以外的地方不再出现。

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use mp_mcp::sanitize::is_secret_setting_key;
use mp_plugin::data::DataError;
use mp_plugin::loglevel::LogLevelError;
use mp_plugin::runtime::{ChangeError, Status};
use mp_plugin::view::{self, ViewError};
use mp_plugin::{Api, ApiAuth, ApiReply, ApiRequest, PluginRuntime};
use mp_storage::mime;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::extract::{ApiKeyAuth, CurrentActiveSuperuser, TokenAuth};
use crate::pydatetime;
use crate::query::{PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, decode_path, route};
use crate::response::{self, ApiError, CollectionMode, Fields, ValidationIssue, json_body};

const PLAIN: CollectionMode = CollectionMode::Plain {
    page: None,
    count: None,
};
/// `GET /plugin/` 的查询参数。
const LIST: &[Param] = &[
    Param::str("state"),
    Param::bool("force"),
    Param::str("query"),
    Param::int_range("max_results", Some(1), Some(200)),
    Param::PAGE,
    Param::COUNT,
];
/// `GET /plugin/remotes` 的查询参数。
const REMOTES: &[Param] = &[Param::required_str("token"), Param::PAGE, Param::COUNT];

/// 登记的路由。`/plugin/{plugin_id}` 是通配路径，排在最后。
pub fn routes() -> Vec<Route> {
    let admin = Guard::Superuser;
    let optional = CollectionMode::Optional;
    let read = |path, query, handler| route(Method::GET, path, admin, query, handler);
    vec![
        read("/plugin/", LIST, get(list)).collection(PLAIN),
        read("/plugin/installed", PAGINATION, get(installed)).collection(optional),
        read("/plugin/runtime", &[], get(runtime_status)),
        route(
            Method::POST,
            "/plugin/reload/{plugin_id}",
            admin,
            &[],
            post(reload),
        ),
        route(
            Method::GET,
            "/plugin/remotes",
            Guard::Public,
            REMOTES,
            get(remotes),
        )
        .collection(optional),
        route(
            Method::GET,
            "/plugin/sidebar_nav",
            Guard::Token,
            PAGINATION,
            get(sidebar_nav),
        )
        .collection(optional),
        read("/plugin/form/{plugin_id}", &[], get(form)),
        read("/plugin/page/{plugin_id}", &[], get(page)),
        read("/plugin/dashboard/meta", PAGINATION, get(dashboard_meta)).collection(optional),
        read(
            "/plugin/dashboard/{plugin_id}/{key}",
            &[],
            get(dashboard_by_key),
        ),
        read("/plugin/dashboard/{plugin_id}", &[], get(dashboard)),
        read("/plugin/reset/{plugin_id}", &[], get(reset)),
        route(
            Method::GET,
            "/plugin/file/{plugin_id}/{filepath:path}",
            Guard::PluginFile,
            &[],
            get(static_file),
        ),
        read(
            "/plugin/runtime/capabilities",
            const { &[Param::str("plugin_id")] },
            get(capabilities),
        ),
        read(
            "/plugin/runtime/{plugin_id}/data",
            const { &[Param::str("key"), Param::int("max_chars")] },
            get(data),
        ),
        read(
            "/plugin/runtime/{plugin_id}/data/summary",
            &[],
            get(data_summary),
        ),
        route(
            Method::POST,
            "/plugin/instance/{instance_id}/enabled",
            admin,
            &[],
            post(set_enabled),
        ),
        read("/plugin/loglevel/{plugin_id}", &[], get(log_levels)),
        route(
            Method::PUT,
            "/plugin/loglevel/{plugin_id}/{instance_id}",
            admin,
            &[],
            put(set_log_level),
        ),
        route(
            Method::DELETE,
            "/plugin/loglevel/{plugin_id}/{instance_id}",
            admin,
            &[],
            axum::routing::delete(clear_log_level),
        ),
        read("/plugin/{plugin_id}", &[], get(config)),
        route(
            Method::PUT,
            "/plugin/{plugin_id}",
            admin,
            &[],
            put(set_config),
        ),
    ]
}

impl From<ViewError> for ApiError {
    fn from(error: ViewError) -> Self {
        match error {
            ViewError::NotLoaded(_) => Self::not_found(error.to_string()),
            ViewError::Failed(message) => Self::new(StatusCode::INTERNAL_SERVER_ERROR, message),
        }
    }
}

impl From<LogLevelError> for ApiError {
    fn from(error: LogLevelError) -> Self {
        match error {
            LogLevelError::NotFound(message) => Self::not_found(message),
            LogLevelError::Invalid(message) => Self::bad_request(message),
            LogLevelError::Store(cause) => cause.into(),
        }
    }
}

/// 变更结果：被拒绝时 200 与 `success: false`，数据库出错时 500。
fn changed(result: Result<(), ChangeError>) -> Result<Response, ApiError> {
    match result {
        Ok(()) => Ok(response::ok(Value::Null)),
        Err(ChangeError::Store(cause)) => Err(cause.into()),
        Err(cause) => Ok(response::fail(&cause.to_string())),
    }
}

/// `GET /plugin/`：已安装与可启用的内置插件。`force` 只为兼容而接受：没有需要刷新的市场。
async fn list(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let query = &ctx.query;
    let state_name = query.str("state").unwrap_or("all");
    let mut cards = state.plugins()?.cards(state_name).await?;
    if let Some(text) = query.str("query").filter(|text| !text.is_empty()) {
        cards = view::search(cards, text);
    }
    let total = cards.len();
    let size = |count: i64| usize::try_from(count).unwrap_or(usize::MAX);
    let (skip, take) = match response::resolve_pagination(query.int("page"), query.int("count")) {
        Some((page, count)) => (size((page - 1).saturating_mul(count)), size(count)),
        None => (0, query.int("max_results").map_or(usize::MAX, size)),
    };
    let items = cards.into_iter().skip(skip).take(take);
    let items = items.map(view::Card::into_value).collect();
    let total = u64::try_from(total).ok();
    Ok(response::collection(query, PLAIN, items, total))
}

/// `GET /plugin/installed`：已安装插件的标识。
async fn installed(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let ids = state.plugins()?.store().installed().await?;
    let ids = ids.into_iter().map(Value::from).collect();
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        ids,
        None,
    ))
}

/// `GET /plugin/runtime`：是否还在加载、失败个数与正在进行的变更。
async fn runtime_status(State(state): State<AppState>) -> Result<Response, ApiError> {
    Ok(response::ok(state.plugins()?.summary()))
}

/// `POST /plugin/reload/{plugin_id}`。
async fn reload(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    changed(match state.plugins()?.reload(&id).await {
        Ok(Status::Active) => Ok(()),
        Ok(Status::BlockedByPolicy) => {
            Err(ChangeError::Refused("未通过用户认证，请查看日志".into()))
        }
        Ok(_) => Err(ChangeError::Refused("插件加载失败，请查看插件日志".into())),
        Err(cause) => Err(cause),
    })
}

/// `GET /plugin/remotes?token=moviepilot`：联邦组件；内置插件都用网页自带的组件，恒为空。
async fn remotes(ctx: Ctx) -> Result<Response, ApiError> {
    if ctx.query.str("token") != Some("moviepilot") {
        return Err(ApiError::forbidden("Forbidden"));
    }
    Ok(sidebar_nav(ctx).await)
}

/// `GET /plugin/sidebar_nav`：侧栏入口只有联邦组件插件才有，恒为空。
async fn sidebar_nav(ctx: Ctx) -> Response {
    response::collection(&ctx.query, CollectionMode::Optional, Vec::new(), None)
}

/// `GET /plugin/form/{plugin_id}`：配置表单与当前配置。
async fn form(State(state): State<AppState>, Path(id): Path<String>) -> Result<Response, ApiError> {
    Ok(response::ok(state.plugins()?.form(&id).await?))
}

/// `GET /plugin/page/{plugin_id}`：数据页。
async fn page(State(state): State<AppState>, Path(id): Path<String>) -> Result<Response, ApiError> {
    Ok(response::ok(state.plugins()?.page(&id).await?))
}

/// `GET /plugin/dashboard/meta`：可以放到仪表盘上的插件组件。
async fn dashboard_meta(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let items = state.plugins()?.dashboard_meta();
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}

/// `GET /plugin/dashboard/{plugin_id}/{key}`。
async fn dashboard_by_key(
    State(state): State<AppState>,
    Path((id, key)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    Ok(response::ok(state.plugins()?.dashboard(&id, &key).await?))
}

/// `GET /plugin/dashboard/{plugin_id}`：只有一个组件的插件。
async fn dashboard(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    Ok(response::ok(state.plugins()?.dashboard(&id, "").await?))
}

/// `GET /plugin/reset/{plugin_id}`：清除配置与数据并重新加载。
async fn reset(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    changed(state.plugins()?.reset(&id).await)
}

/// `GET /plugin/runtime/capabilities`：插件的命令与定时服务。
async fn capabilities(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let id = ctx.query.str("plugin_id");
    Ok(response::ok(state.plugins()?.capabilities(id)))
}

fn data_reply(result: Result<Value, DataError>) -> Result<Response, ApiError> {
    match result {
        Ok(data) => Ok(response::ok(data)),
        Err(DataError::NotFound(message)) => Ok(response::fail(&message)),
        Err(DataError::Store(cause)) => Err(cause.into()),
    }
}

/// `GET /plugin/runtime/{plugin_id}/data`：插件保存的数据，过长时截断。
async fn data(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let (key, limit) = (ctx.query.str("key"), ctx.query.int("max_chars"));
    data_reply(state.plugins()?.query_data(&id, key, limit).await)
}

/// `GET /plugin/runtime/{plugin_id}/data/summary`：各数据项的类型与大小，不含内容。
async fn data_summary(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let runtime = state.plugins()?;
    data_reply(runtime.data_summary(&id, is_secret_setting_key).await)
}

/// `POST /plugin/instance/{instance_id}/enabled`：启用或停用，配置与数据不变。
async fn set_enabled(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut fields = json_fields(&headers, &body);
    let enabled = fields.required_bool("enabled").unwrap_or_default();
    fields.finish()?;
    changed(match state.plugins()?.set_enabled(&id, enabled).await {
        Ok(true) => Ok(()),
        Ok(false) => {
            let name = if enabled { "启用" } else { "停用" };
            Err(ChangeError::Refused(format!(
                "实例 {id} 不存在或已处于{name}状态"
            )))
        }
        Err(cause) => Err(cause),
    })
}

/// `GET /plugin/loglevel/{plugin_id}`：本体与各分身的日志等级。
async fn log_levels(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    Ok(response::ok(state.plugins()?.log_levels(&id).await?))
}

/// 可选的时间；字符串或时间戳，不带时区的按 UTC（Python `normalize_log_expiry`）。
fn expiry(fields: &mut Fields) -> Result<Option<jiff::Timestamp>, ApiError> {
    const NAME: &[&str] = &["body", "expires_at"];
    let text = match fields.raw("expires_at") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(_) => {
            fields.issues.push(ValidationIssue::new(
                NAME,
                "Input should be a valid datetime",
                "datetime_type",
            ));
            return Ok(None);
        }
    };
    match pydatetime::parse(NAME, &text) {
        Ok(at) => {
            let utc = at
                .utc_or_naive()
                .map_err(|cause| ApiError::internal(&cause))?;
            let at = jiff::tz::TimeZone::UTC.to_timestamp(utc);
            at.map(Some).map_err(|cause| ApiError::internal(&cause))
        }
        Err(issue) => {
            fields.issues.push(issue);
            Ok(None)
        }
    }
}

/// `PUT /plugin/loglevel/{plugin_id}/{instance_id}`：设置日志等级，立即生效。
async fn set_log_level(
    State(state): State<AppState>,
    Path((id, instance)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut fields = json_fields(&headers, &body);
    let level = fields.required_str("level").unwrap_or_default();
    let expires_at = expiry(&mut fields)?;
    fields.finish()?;
    let runtime = state.plugins()?;
    runtime
        .set_log_level(&id, &instance, &level, expires_at)
        .await?;
    Ok(response::ok(Value::Null))
}

/// `DELETE /plugin/loglevel/{plugin_id}/{instance_id}`：恢复全局等级。
async fn clear_log_level(
    State(state): State<AppState>,
    Path((id, instance)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    state.plugins()?.clear_log_level(&id, &instance).await?;
    Ok(response::ok(Value::Null))
}

/// `GET /plugin/{plugin_id}`：保存的配置。
async fn config(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let config = state.plugins()?.store().config(&id).await?;
    Ok(response::ok(Value::Object(config)))
}

/// `PUT /plugin/{plugin_id}`：保存完整配置并立即生效。
async fn set_config(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let config = match json_body(&body, content_type(&headers)) {
        Ok(Value::Object(config)) => config,
        Ok(_) => {
            return Err(ApiError::validation(vec![ValidationIssue::new(
                &["body"],
                "Input should be a valid dictionary",
                "dict_type",
            )]));
        }
        Err(issue) => return Err(ApiError::validation(vec![issue])),
    };
    changed(state.plugins()?.update_config(&id, config).await)
}

fn content_type(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::CONTENT_TYPE)?.to_str().ok()
}

fn json_fields(headers: &HeaderMap, body: &Bytes) -> Fields {
    Fields::parse_json_body(body, content_type(headers))
}

/// `GET /plugin/file/{plugin_id}/{filepath}`：编译进程序的插件资源。
///
/// 只在插件登记的资源里按名称查找，不读文件系统，路径写法不影响能取到什么；含 `..` 的仍照 Python 回 403。
/// 提示里不带服务器上的路径。
async fn static_file(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let prefix = format!("{}/plugin/file/", state.api_prefix());
    let rest = uri.path().strip_prefix(&prefix).unwrap_or_default();
    let (id, path) = rest.split_once('/').unwrap_or_default();
    let (id, path) = (decode_path(id), decode_path(path));
    if id.contains("..") || path.contains("..") {
        tracing::warn!("插件资源的路径含有上级目录，已拒绝：{id:?} {path:?}");
        return Err(ApiError::forbidden("Forbidden"));
    }
    let Some((asset, version)) = state.plugins()?.asset(&id, &path) else {
        return Err(ApiError::not_found("插件资源不存在"));
    };
    let etag = format!("\"{}\"", hex(&Sha256::digest(asset.bytes)));
    let wanted = form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes());
    let wanted = wanted.filter(|(name, _)| name == "v").last();
    let cache = if wanted.is_some_and(|(_, wanted)| wanted == version) {
        "private, max-age=31536000, immutable"
    } else {
        "private, no-cache"
    };
    let known = headers.get(header::IF_NONE_MATCH);
    let unchanged = known
        .and_then(|known| known.to_str().ok())
        .is_some_and(|known| {
            let mut tags = known
                .split(',')
                .map(|tag| tag.trim_matches([' ', 'W', '/']));
            tags.any(|tag| tag == etag)
        });
    let mut reply = if unchanged {
        // 长度未知的空正文，避免框架补上 `Content-Length: 0`。
        let empty = futures_util::stream::empty::<Result<Vec<u8>, std::convert::Infallible>>();
        (StatusCode::NOT_MODIFIED, Body::from_stream(empty)).into_response()
    } else {
        Body::from(asset.bytes).into_response()
    };
    let out = reply.headers_mut();
    out.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    if let Ok(etag) = HeaderValue::from_str(&etag) {
        out.insert(header::ETAG, etag);
    }
    if unchanged {
        return Ok(reply);
    }
    let name = asset.path.rsplit('/').next().unwrap_or_default();
    let script = std::path::Path::new(name)
        .extension()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("js") || kind.eq_ignore_ascii_case("mjs"));
    let media = if script {
        "application/javascript".to_owned()
    } else {
        mime::file_media_type(name)
    };
    for (key, value) in [
        (header::CONTENT_TYPE, media),
        (
            header::CONTENT_DISPOSITION,
            format!("inline; filename=\"{name}\""),
        ),
    ] {
        if let Ok(value) = HeaderValue::from_str(&value) {
            out.insert(key, value);
        }
    }
    Ok(reply)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// 请求路径对应的插件接口：`/plugin/{实例}{插件登记的路径}`，大小写与末尾斜杠都要一致。
fn find(state: &AppState, path: &str) -> Option<(PluginRuntime, String, &'static Api)> {
    let rest = path
        .strip_prefix(state.api_prefix())?
        .strip_prefix("/plugin/")?;
    let (id, _) = rest.split_once('/')?;
    let runtime = state.plugins().ok()?;
    let api = runtime.api(&decode_path(id), &decode_path(&rest[id.len()..]))?;
    Some((runtime.clone(), decode_path(id), api))
}

/// 处理插件自己登记的接口；没有匹配的插件接口时原样还回请求。登记表里的接口优先，这里只接未匹配的路径。
pub(crate) async fn dispatch(state: &AppState, request: Request) -> Result<Response, Request> {
    let Some((runtime, id, api)) = find(state, request.uri().path()) else {
        return Err(request);
    };
    if request.method() != Method::GET {
        let allow = [(header::ALLOW, "GET")];
        let error = ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
        return Ok((allow, error).into_response());
    }
    let (mut parts, _) = request.into_parts();
    let refused = match api.auth {
        ApiAuth::ApiKey => ApiKeyAuth::from_request_parts(&mut parts, state)
            .await
            .err(),
        ApiAuth::Bearer => TokenAuth::from_request_parts(&mut parts, state).await.err(),
        ApiAuth::Superuser => CurrentActiveSuperuser::from_request_parts(&mut parts, state)
            .await
            .err(),
    };
    if let Some(error) = refused {
        return Ok(error.into_response());
    }
    let query = form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes());
    let request = ApiRequest {
        path: api.path,
        query: query.into_owned().collect(),
    };
    Ok(match runtime.call_api(&id, request).await {
        Ok(ApiReply::Reply {
            success,
            message,
            data,
        }) => Json(json!({"success": success, "message": message, "data": data})).into_response(),
        Ok(ApiReply::Missing(name)) => {
            let issue = ValidationIssue::new(&["query", name], "Field required", "missing");
            ApiError::validation(vec![issue]).into_response()
        }
        Err(error) => ApiError::from(error).into_response(),
    })
}
