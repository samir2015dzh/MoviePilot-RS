//! `/system`：登录后外壳用到的系统接口（Python `app/api/endpoints/system.py`、`module.py`）。
//!
//! - `/system/ping`、`/system/global`、`/system/global/user`、`/system/env`；
//! - `/system/setting/public/{key}`：普通用户可读的少量配置，存储只公开 `id`、`name`、`type`；
//! - `/system/module-catalog`、`/system/module-settings`、`/system/modulelist`：宿主模块目录，启用
//!   状态按 Python `should_run_host_module`、`should_expose_host_module_option` 由配置推导；
//! - `/system/update/{status,check,download,install}`：站点资源包的更新状态、立即检查（可刷新已下载未安装的旧包）、
//!   后台下载与确认安装（工单 #63，见 `mp-resource`）；站点资源服务未启动（没有配置辅助进程的解释器）时，
//!   状态只回显自动更新开关、`updates` 为空，下载与安装提示“当前运行环境不支持升级操作！”；
//! - `/system/message`：系统消息 SSE，账号失效后结束。

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::HeaderMap;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use mp_auth::service::AuthService;
use mp_auth::token::TokenPayload;
use mp_config::{FIELDS, Settings};
use mp_message::system::SystemMessages;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::catalog;
use crate::query::Param;
use crate::registry::{Guard, Route, route};
use crate::response::{self, ApiError};

/// 登记的路由。
#[allow(clippy::too_many_lines)]
pub fn routes() -> Vec<Route> {
    const TOKEN: &[Param] = &[Param::required_str("token")];
    const ROLE: &[Param] = &[Param::str("role")];
    const JOBID: &[Param] = &[Param::required_str("jobid")];
    vec![
        route(
            Method::GET,
            "/system/ping",
            Guard::ActiveUser,
            &[],
            get(ping),
        ),
        route(
            Method::GET,
            "/system/global",
            Guard::Public,
            TOKEN,
            get(global),
        ),
        route(
            Method::GET,
            "/system/global/user",
            Guard::ActiveUser,
            &[],
            get(global_user),
        ),
        route(Method::GET, "/system/env", Guard::Superuser, &[], get(env)),
        route(
            Method::GET,
            "/system/runscheduler",
            Guard::Superuser,
            JOBID,
            get(run_scheduler),
        ),
        route(
            Method::GET,
            "/system/runscheduler2",
            Guard::ApiToken,
            JOBID,
            get(run_scheduler),
        ),
        route(
            Method::GET,
            "/system/setting/public/{key}",
            Guard::ActiveUser,
            &[],
            get(public_setting),
        ),
        route(
            Method::GET,
            "/system/module-catalog",
            Guard::Token,
            &[],
            get(module_catalog),
        ),
        route(
            Method::GET,
            "/system/module-settings",
            Guard::Superuser,
            &[],
            get(module_settings),
        ),
        route(
            Method::GET,
            "/system/modulelist",
            Guard::Token,
            &[],
            get(module_list),
        ),
        route(
            Method::GET,
            "/system/update/status",
            Guard::Superuser,
            &[],
            get(update_status),
        ),
        route(
            Method::POST,
            "/system/update/check",
            Guard::Superuser,
            &[],
            post(update_check),
        ),
        route(
            Method::POST,
            "/system/update/download",
            Guard::Superuser,
            &[],
            post(update_download),
        ),
        route(
            Method::POST,
            "/system/update/install",
            Guard::Superuser,
            &[],
            post(update_install),
        ),
        route(
            Method::GET,
            "/system/message",
            Guard::ResourceToken,
            ROLE,
            get(message),
        ),
    ]
}

/// 部署设置的 JSON 值（字段名不存在时为 `None`）。
#[must_use]
pub fn setting_json(settings: &Settings, name: &str) -> Option<Value> {
    settings.values().get(name).map(|v| v.to_json())
}

/// Python `Settings.model_dump(include=..., exclude=...)`：按字段声明顺序。
#[must_use]
pub fn settings_snapshot(settings: &Settings, keep: impl Fn(&str) -> bool) -> Map<String, Value> {
    FIELDS
        .iter()
        .filter(|field| keep(field.name))
        .filter_map(|field| Some((field.name.to_owned(), setting_json(settings, field.name)?)))
        .collect()
}

/// Python 真值判断（JSON 值）。
#[must_use]
pub fn truthy(value: &Value) -> bool {
    mp_auth::lax::py_truthy(value)
}

/// 前端版本：`FRONTEND_PATH/version.txt`，缺失或为空时用发布声明的版本。
#[must_use]
pub fn frontend_version(settings: &Settings) -> String {
    let path = std::path::Path::new(&settings.frontend_path).join("version.txt");
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| catalog::frontend_version().to_owned())
}

/// 安装实例 ID：`sha256("{st_dev}-{st_ino}")`，取根目录的设备号与 inode。
#[must_use]
pub fn user_unique_id() -> String {
    use std::fmt::Write as _;
    use std::os::unix::fs::MetadataExt as _;
    let identity = std::fs::metadata("/")
        .map(|meta| format!("{}-{}", meta.dev(), meta.ino()))
        .unwrap_or_default();
    let digest = ring::digest::digest(&ring::digest::SHA256, identity.as_bytes());
    let mut out = String::new();
    for byte in digest.as_ref() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// `GET /system/ping`。
async fn ping() -> Response {
    response::ok(Value::Null)
}

/// 手动触发 `cookiecloud` 任务的参数。
pub(crate) fn manual_kwargs() -> Map<String, Value> {
    std::iter::once(("manual".to_owned(), Value::Bool(true))).collect()
}

/// `GET /system/runscheduler`（管理员）与 `/system/runscheduler2`（`API_TOKEN`）：按任务 ID 启动已登记的定时服务。
///
/// 与 Python `Scheduler.start` 相同：同步任务（如 `transfer`）执行完毕后返回，异步任务提交后返回；任务不存在或
/// 正在运行时同样返回成功。
async fn run_scheduler(
    State(state): State<AppState>,
    ctx: crate::registry::Ctx,
) -> Result<Response, ApiError> {
    let jobid = ctx.query.str("jobid").unwrap_or_default();
    if jobid.is_empty() {
        return Ok(response::fail("命令不能为空！"));
    }
    if let Some(scheduler) = state.scheduler() {
        // Python 对 `cookiecloud` 带上 `manual=True`，完成后发送系统消息。
        let kwargs = (jobid == "cookiecloud").then(manual_kwargs);
        scheduler.start(jobid, kwargs).await;
    }
    Ok(response::ok(Value::Null))
}

/// `GET /system/global?token=moviepilot`：登录前界面初始化所需的公开设置。
async fn global(
    State(state): State<AppState>,
    ctx: crate::registry::Ctx,
) -> Result<Response, ApiError> {
    if ctx.query.str("token") != Some("moviepilot") {
        return Err(ApiError::forbidden("Forbidden"));
    }
    let service = state.auth()?;
    let settings = service.settings();
    let mut info = settings_snapshot(&settings, |name| {
        matches!(name, "TMDB_IMAGE_DOMAIN" | "GLOBAL_IMAGE_CACHE")
    });
    info.insert(
        "FRONTEND_VERSION".to_owned(),
        Value::String(frontend_version(&settings)),
    );
    info.insert(
        "BACKEND_VERSION".to_owned(),
        Value::String(catalog::app_version().to_owned()),
    );
    if settings.dev {
        info.insert("BACKEND_DEV".to_owned(), Value::Bool(true));
    }
    Ok(response::ok(Value::Object(info)))
}

/// `GET /system/global/user`：登录后的业务设置与安装实例 ID。
async fn global_user(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let settings = service.settings();
    let mut info = settings_snapshot(&settings, |name| {
        matches!(
            name,
            "RECOGNIZE_SOURCE" | "SEARCH_SOURCE" | "APP_RESOURCE_SEARCH_ENABLE" | "TMDB_LOCALE"
        )
    });
    info.insert("PYTHON_FREE_THREADED".to_owned(), Value::Bool(false));
    info.insert("PYTHON_GIL_ENABLED".to_owned(), Value::Bool(true));
    info.insert("USER_UNIQUE_ID".to_owned(), Value::String(user_unique_id()));
    Ok(response::ok(Value::Object(info)))
}

/// `GET /system/env`：全部部署设置（不含两项密钥，`GITHUB_TOKEN` 置空）与版本、运行能力。
async fn env(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let settings = service.settings();
    let mut info = settings_snapshot(&settings, |name| {
        !matches!(name, "SECRET_KEY" | "RESOURCE_SECRET_KEY")
    });
    if info.contains_key("GITHUB_TOKEN") {
        info.insert("GITHUB_TOKEN".to_owned(), Value::Null);
    }
    let rust_accel = settings.rust_accel;
    for (key, value) in [
        ("VERSION", json!(catalog::app_version())),
        ("AUTH_VERSION", json!("")),
        ("INDEXER_VERSION", json!("")),
        ("FRONTEND_VERSION", json!(frontend_version(&settings))),
        ("PYTHON_FREE_THREADED", json!(false)),
        ("PYTHON_GIL_ENABLED", json!(true)),
        ("RUST_ACCEL", json!(rust_accel)),
        ("RUST_ACCEL_AVAILABLE", json!(true)),
        ("RUST_ACCEL_ENABLED", json!(rust_accel)),
        ("RUST_ACCEL_REQUIRED", json!(false)),
    ] {
        info.insert(key.to_owned(), value);
    }
    Ok(response::ok(Value::Object(info)))
}

/// 存储配置读取时的规范化（Python `normalize_storage_configurations`，不带旧值）：缺少 `id` 的
/// 记录补上稳定 ID（本地存储为 `local`，其余为按类型与序号推导的 UUID5）。
#[must_use]
pub fn normalize_storages(value: Value) -> Value {
    let Value::Array(items) = value else {
        return value;
    };
    let mut ordinals: std::collections::HashMap<Option<String>, usize> =
        std::collections::HashMap::default();
    let items = items
        .into_iter()
        .map(|item| {
            let Value::Object(mut record) = item else {
                return item;
            };
            let kind = record
                .get("type")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let ordinal = ordinals.entry(kind.clone()).or_default();
            let current = *ordinal;
            *ordinal += 1;
            let has_id = record.get("id").is_some_and(truthy);
            if !has_id {
                record.insert(
                    "id".to_owned(),
                    Value::String(legacy_storage_id(kind.as_deref(), current)),
                );
            }
            Value::Object(record)
        })
        .collect();
    Value::Array(items)
}

/// Python `_legacy_storage_id`：`storage-` + `uuid5(NAMESPACE_URL, "moviepilot/storage/{type}/{n}").hex`。
#[must_use]
pub fn legacy_storage_id(kind: Option<&str>, ordinal: usize) -> String {
    mp_storage::instances::legacy_storage_id(kind, ordinal)
}

/// 读取系统配置；`Storages` 按 Python 读取视图补齐 ID。
pub async fn system_config(service: &AuthService, key: &str) -> Result<Value, ApiError> {
    let value = crate::store::system_config(service.pool(), key).await?;
    Ok(match key {
        "Storages" => normalize_storages(value),
        mp_message::config::TEMPLATES_KEY => mp_message::template::editable(&value),
        _ => value,
    })
}

/// `GET /system/setting/public/{key}`。
async fn public_setting(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    if catalog::public_settings_keys()
        .iter()
        .any(|k| k == key.as_str())
    {
        let value = setting_json(&service.settings(), &key).unwrap_or(Value::Null);
        return Ok(response::ok(json!({ "value": value })));
    }
    if !catalog::public_system_config_keys()
        .iter()
        .any(|k| k == key.as_str())
    {
        return Err(ApiError::not_found("配置项不存在"));
    }
    let mut value = system_config(&service, &key).await?;
    if key == "Storages" {
        value = project_public_storages(&value);
    }
    Ok(response::ok(json!({ "value": value })))
}

/// 存储配置只公开 `id`、`name`（缺省为类型）、`type`。
fn project_public_storages(value: &Value) -> Value {
    let Value::Array(items) = value else {
        return json!([]);
    };
    Value::Array(
        items
            .iter()
            .filter_map(Value::as_object)
            .map(|item| {
                let kind = item.get("type").cloned().unwrap_or(Value::Null);
                let name = item
                    .get("name")
                    .filter(|n| truthy(n))
                    .cloned()
                    .unwrap_or_else(|| kind.clone());
                json!({ "id": item.get("id").cloned().unwrap_or(Value::Null), "name": name, "type": kind })
            })
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// 宿主模块
// ---------------------------------------------------------------------------

/// 一个宿主模块按当前配置得到的状态。
#[derive(Debug, Clone)]
pub struct ModuleState {
    /// 静态声明（见 [`catalog::modules`]）。
    pub spec: &'static Value,
    /// 是否作为前端选项暴露（`should_expose_host_module_option`）。
    pub exposed: bool,
    /// 是否应运行（`should_run_host_module`）。
    pub active: bool,
}

/// 按当前部署设置与系统配置计算全部宿主模块的状态。
pub async fn module_states(service: &AuthService) -> Result<Vec<ModuleState>, ApiError> {
    let module_enable = setting_json(&service.settings(), "MODULE_ENABLE").unwrap_or(Value::Null);
    let mut services: std::collections::HashMap<String, Vec<Value>> =
        std::collections::HashMap::default();
    for spec in catalog::modules() {
        let selector = &spec["selector"];
        if selector["kind"] == "system_config_item" {
            let key = selector["config"]["key"].as_str().unwrap_or_default();
            if !services.contains_key(key) {
                let items = match crate::store::system_config(service.pool(), key).await? {
                    Value::Array(items) => items,
                    _ => Vec::new(),
                };
                services.insert(key.to_owned(), items);
            }
        }
    }
    let mut states = Vec::new();
    for spec in catalog::modules() {
        let id = spec["id"].as_str().unwrap_or_default();
        let selector = &spec["selector"];
        let config = &selector["config"];
        let matching: Vec<&Value> = if selector["kind"] == "system_config_item" {
            let field = config["match_field"].as_str().unwrap_or("type");
            services
                .get(config["key"].as_str().unwrap_or_default())
                .map(|items| {
                    items
                        .iter()
                        .filter(|item| item.get(field) == Some(&config["match_value"]))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let enabled_field = config["enabled_field"].as_str().unwrap_or("enabled");
        let item_enabled = |item: &&Value| item.get(enabled_field).is_some_and(truthy);
        let active = match spec["activation"].as_str() {
            Some("bootstrap") => {
                spec["non_switchable"] == true
                    || module_enable
                        .as_object()
                        .is_none_or(|map| map.get(id) != Some(&Value::Bool(false)))
            }
            Some("when_configured") => match selector["kind"].as_str() {
                Some("setting_truthy") => config["key"]
                    .as_str()
                    .and_then(|key| setting_json(&service.settings(), key))
                    .is_some_and(|v| truthy(&v)),
                Some("system_config_item") => matching.iter().any(item_enabled),
                _ => false,
            },
            _ => false,
        };
        let exposed = if spec["activation"] == "when_configured"
            && selector["kind"] == "system_config_item"
        {
            matching.is_empty() || matching.iter().any(item_enabled)
        } else {
            active
        };
        states.push(ModuleState {
            spec,
            exposed,
            active,
        });
    }
    Ok(states)
}

fn name_fields(spec: &Value) -> Map<String, Value> {
    let id = spec["id"].as_str().unwrap_or_default();
    let mut item = Map::new();
    item.insert("id".to_owned(), spec["id"].clone());
    item.insert("name".to_owned(), spec["name"].clone());
    item.insert("name_i18n".to_owned(), spec["name_i18n"].clone());
    item.insert(
        "name_key".to_owned(),
        Value::String(format!("system.modules.{id}.name")),
    );
    item
}

fn description_fields(item: &mut Map<String, Value>, spec: &Value) {
    let id = spec["id"].as_str().unwrap_or_default();
    item.insert(
        "description_i18n".to_owned(),
        spec["description_i18n"].clone(),
    );
    item.insert(
        "description_key".to_owned(),
        Value::String(format!("system.modules.{id}.description")),
    );
}

/// `GET /system/module-catalog`。
async fn module_catalog(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let modules: Vec<Value> = module_states(&service)
        .await?
        .into_iter()
        .map(|module| {
            let spec = module.spec;
            let mut item = name_fields(spec);
            description_fields(&mut item, spec);
            item.insert("type".to_owned(), spec["type"].clone());
            item.insert("subtype".to_owned(), spec["subtype"].clone());
            let option_value = if spec["selector"]["kind"] == "system_config_item" {
                spec["selector"]["config"]["match_value"].clone()
            } else {
                Value::Null
            };
            item.insert("option_value".to_owned(), option_value);
            item.insert("enabled".to_owned(), Value::Bool(module.exposed));
            item.insert("active".to_owned(), Value::Bool(module.active));
            Value::Object(item)
        })
        .collect();
    Ok(response::ok(json!({ "modules": modules })))
}

/// `GET /system/module-settings`：可手动开关的内置模块。
async fn module_settings(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let configured = setting_json(&service.settings(), "MODULE_ENABLE").unwrap_or(Value::Null);
    let modules: Vec<Value> = catalog::modules()
        .iter()
        .filter(|spec| spec["switchable"] == true)
        .map(|spec| {
            let id = spec["id"].as_str().unwrap_or_default();
            let mut item = name_fields(spec);
            description_fields(&mut item, spec);
            let enabled = configured
                .as_object()
                .is_none_or(|map| map.get(id) != Some(&Value::Bool(false)));
            item.insert("enabled".to_owned(), Value::Bool(enabled));
            Value::Object(item)
        })
        .collect();
    Ok(response::ok(json!({ "modules": modules })))
}

/// `GET /system/modulelist`：应参与健康检查的模块（按配置推导的运行状态）。
async fn module_list(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let modules: Vec<Value> = module_states(&service)
        .await?
        .into_iter()
        .filter(|module| module.active)
        .map(|module| Value::Object(name_fields(module.spec)))
        .collect();
    Ok(response::ok(json!({ "modules": modules })))
}

/// `GET /system/update/status`：站点资源包的后台检查、下载或待安装状态。
async fn update_status(State(state): State<AppState>) -> Result<Response, ApiError> {
    if let Some(manager) = state
        .site_resources()
        .and_then(mp_resource::SiteResources::update_manager)
    {
        return Ok(response::ok(manager.status().await));
    }
    let service = state.auth()?;
    let auto_update =
        setting_json(&service.settings(), "AUTO_UPDATE_RESOURCE").unwrap_or(Value::Null);
    Ok(response::ok(
        json!({ "auto_update_resource": auto_update == Value::Bool(true), "updates": [] }),
    ))
}

/// `POST /system/update/check`：立即检查，可刷新已下载但尚未安装的旧资源包。
async fn update_check(State(state): State<AppState>) -> Result<Response, ApiError> {
    let Some(manager) = state
        .site_resources()
        .and_then(mp_resource::SiteResources::update_manager)
    else {
        return update_status(State(state)).await;
    };
    manager.check(true).await;
    Ok(response::ok(manager.status().await))
}

/// 可省略的请求体 `{"target": "resources"}`（`SiteResourceUpdateRequest`）。
fn update_target(headers: &HeaderMap, body: &[u8]) -> Result<(), ApiError> {
    if body.is_empty() || body == b"null" {
        return Ok(());
    }
    let mut fields =
        response::Fields::parse_json_body(body, crate::routes::history::content_type(headers));
    if fields.body_ok() {
        match fields.raw("target") {
            None => {}
            Some(Value::String(target)) if target == "resources" => {}
            Some(_) => fields.issues.push(response::ValidationIssue::new(
                &["body", "target"],
                "Input should be 'resources'",
                "literal_error",
            )),
        }
    }
    fields.finish()
}

/// `POST /system/update/download`：后台下载并校验最新资源包，立即返回状态。
async fn update_download(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    update_target(&headers, &body)?;
    let Some(manager) = state
        .site_resources()
        .and_then(mp_resource::SiteResources::update_manager)
    else {
        return Ok(response::fail("当前运行环境不支持升级操作！"));
    };
    manager.start_download().await;
    let status = manager.status().await;
    let error = status["updates"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|item| {
            item["error"]
                .as_str()
                .filter(|e| !e.is_empty())
                .map(str::to_owned)
        });
    Ok(response::reply(
        error.is_none(),
        error.as_deref().unwrap_or(""),
        status,
    ))
}

/// `POST /system/update/install`：确认安装；Rust 版在后台自检新资源包、替换资源目录并重启站点资源辅助进程。
async fn update_install(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    update_target(&headers, &body)?;
    let Some(resources) = state.site_resources() else {
        return Ok(response::fail("当前运行环境不支持升级操作！"));
    };
    let (success, message) = resources.install().await;
    Ok(response::reply(success, &message, Value::Null))
}

/// `GET /system/message`：SSE，每 3 秒推送一次积压的实时消息，没有时发空心跳；服务停止时结束。
///
/// 每条消息只推给先取到它的连接（与 Python 共用一个队列相同）。
/// 每次推送前重新核对登录身份：账号停用、降权或改密码后，已打开的连接也随之结束。
async fn message(
    State(state): State<AppState>,
    Extension(user): Extension<TokenPayload>,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let queue = state.messenger().map(|m| m.service().system().clone());
    let stop = state.subscriptions().stop;
    let stream = futures_util::stream::unfold(true, move |first| {
        let (service, user) = (Arc::clone(&service), user.clone());
        let (queue, stop) = (queue.clone(), stop.clone());
        async move {
            if !first {
                for _ in 0..30 {
                    if stop.is_stopped() {
                        return None;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                if service.validate_token_identity(&user).await.is_err() {
                    return None;
                }
            }
            let messages = queue
                .as_ref()
                .map(SystemMessages::drain)
                .unwrap_or_default();
            let text = if messages.is_empty() {
                "data: \n\n".to_owned()
            } else {
                messages.iter().fold(String::new(), |out, message| {
                    out + "data: " + message + "\n\n"
                })
            };
            Some((Ok::<_, std::convert::Infallible>(text), false))
        }
    });
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_storage_ids_match_python() {
        let fixture = catalog::data();
        for case in fixture["storage"]["legacy_ids"].as_array().unwrap() {
            let ordinal = usize::try_from(case[1].as_u64().unwrap()).unwrap();
            assert_eq!(
                legacy_storage_id(case[0].as_str(), ordinal),
                case[2].as_str().unwrap()
            );
        }
    }
}
