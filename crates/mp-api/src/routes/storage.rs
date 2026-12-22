//! `/storage`：存储类型目录、存储实例、目录配置、统一管理入口与文件管理（Python
//! `app/api/endpoints/storage.py`）。
//!
//! `POST /storage/manage` 是存储模块的统一管理入口（Python `FileManagerModule.storage_manage`）：
//! 本地存储支持保存与重置配置、整理方式与容量查询；远端存储尚未移植，按“不支持的存储类型”返回。
//! 文件管理接口见 [`super::storage_files`]。

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::catalog;
use crate::query::{PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode, Fields, ValidationIssue};
use crate::routes::dashboard::local_usage;
use crate::routes::storage_files;
use crate::routes::system::{system_config, truthy};
use crate::store::update_system_config;

/// 登记的路由。
#[allow(clippy::too_many_lines)]
pub fn routes() -> Vec<Route> {
    const LIST: &[Param] = &[
        Param::str("sort"),
        Param::str("keyword"),
        Param::PAGE,
        Param::COUNT,
    ];
    const MKDIR: &[Param] = &[Param::required_str("name")];
    const RENAME: &[Param] = &[Param::required_str("new_name"), Param::bool("recursive")];
    const DIRECTORIES: &[Param] = &[
        Param::str("directory_type"),
        Param::str("storage_type"),
        Param::str("name"),
        Param::PAGE,
        Param::COUNT,
    ];
    vec![
        route(
            Method::GET,
            "/storage/catalog",
            Guard::ActiveUser,
            PAGINATION,
            get(storage_catalog),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/storage/directories",
            Guard::ManageUser,
            DIRECTORIES,
            get(directories),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/storage/options",
            Guard::ActiveUser,
            PAGINATION,
            get(options),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::POST,
            "/storage/instances",
            Guard::Superuser,
            &[],
            post(save_instances),
        )
        .collection(CollectionMode::Plain {
            page: None,
            count: None,
        }),
        route(
            Method::POST,
            "/storage/manage",
            Guard::Superuser,
            &[],
            post(manage),
        ),
        route(
            Method::POST,
            "/storage/list",
            Guard::ManageUser,
            LIST,
            post(storage_files::list),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::POST,
            "/storage/agent/list",
            Guard::ActiveUser,
            LIST,
            post(storage_files::agent_list),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::POST,
            "/storage/mkdir",
            Guard::ManageUser,
            MKDIR,
            post(storage_files::mkdir),
        ),
        route(
            Method::POST,
            "/storage/delete",
            Guard::ManageUser,
            &[],
            post(storage_files::delete),
        ),
        route(
            Method::POST,
            "/storage/download",
            Guard::ManageUser,
            &[],
            post(storage_files::download),
        ),
        route(
            Method::POST,
            "/storage/image",
            Guard::ManageUser,
            &[],
            post(storage_files::image),
        ),
        route(
            Method::POST,
            "/storage/rename",
            Guard::ManageUser,
            RENAME,
            post(storage_files::rename),
        ),
    ]
}

/// `GET /storage/options`：不含连接配置的实例 ID、名称与类型。
async fn options(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let items = storage_options(&service).await?;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}

async fn storage_options(service: &mp_auth::service::AuthService) -> Result<Vec<Value>, ApiError> {
    let storages = system_config(service, "Storages").await?;
    Ok(storages
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|storage| {
            let kind = storage
                .get("type")
                .and_then(Value::as_str)
                .filter(|k| !k.is_empty())?;
            let name = storage
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .unwrap_or(kind);
            Some(json!({
                "id": storage.get("id").cloned().unwrap_or(Value::Null),
                "name": name,
                "type": kind,
            }))
        })
        .collect())
}

/// `StorageInstanceSettings` 列表的校验（pydantic：`extra="forbid"`，三个非空字符串，`id` 至多 48 字）。
fn instance_settings(body: &Bytes, content_type: Option<&str>) -> Result<Value, ApiError> {
    if body.is_empty() {
        return Err(ApiError::validation(vec![ValidationIssue::new(
            &["body"],
            "Field required",
            "missing",
        )]));
    }
    let parsed = if response::is_json_content_type(content_type) {
        serde_json::from_slice::<Value>(body).ok()
    } else {
        // FastAPI 对非 JSON 媒体类型按原始字节校验，列表模型报 `list_type`。
        Some(Value::Null)
    };
    let Some(value) = parsed else {
        // 非法 JSON：与单模型请求体相同的 `json_invalid` 位置。
        Fields::parse_json_body(body, content_type).finish()?;
        return Err(ApiError::internal(&"请求体无效"));
    };
    let Value::Array(items) = &value else {
        return Err(ApiError::validation(vec![ValidationIssue::new(
            &["body"],
            "Input should be a valid list",
            "list_type",
        )]));
    };
    let mut issues = Vec::new();
    let mut out = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let at = |field: &str| vec![json!("body"), json!(index), json!(field)];
        let Value::Object(object) = item else {
            issues.push(ValidationIssue {
                location: vec![json!("body"), json!(index)],
                message:
                    "Input should be a valid dictionary or instance of StorageInstanceSettings"
                        .into(),
                error_type: "model_type",
            });
            continue;
        };
        let mut record = Map::new();
        for (field, max) in [("id", Some(48)), ("type", None), ("name", None)] {
            match object.get(field) {
                None => issues.push(ValidationIssue {
                    location: at(field),
                    message: "Field required".into(),
                    error_type: "missing",
                }),
                Some(Value::String(text)) => {
                    let length = text.chars().count();
                    if length < 1 {
                        issues.push(ValidationIssue {
                            location: at(field),
                            message: "String should have at least 1 character".into(),
                            error_type: "string_too_short",
                        });
                    } else if max.is_some_and(|m| length > m) {
                        issues.push(ValidationIssue {
                            location: at(field),
                            message: format!(
                                "String should have at most {} characters",
                                max.unwrap_or_default()
                            ),
                            error_type: "string_too_long",
                        });
                    } else {
                        record.insert(field.to_owned(), Value::String(text.clone()));
                    }
                }
                Some(_) => issues.push(ValidationIssue {
                    location: at(field),
                    message: "Input should be a valid string".into(),
                    error_type: "string_type",
                }),
            }
        }
        for key in object.keys() {
            if !["id", "type", "name"].contains(&key.as_str()) {
                issues.push(ValidationIssue {
                    location: at(key),
                    message: "Extra inputs are not permitted".into(),
                    error_type: "extra_forbidden",
                });
            }
        }
        out.push(Value::Object(record));
    }
    if issues.is_empty() {
        Ok(Value::Array(out))
    } else {
        Err(ApiError::validation(issues))
    }
}

/// `POST /storage/instances`：原子保存实例名称与顺序，连接配置取自库中最新记录。
async fn save_instances(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let instances = instance_settings(&body, content_type)?;
    let service = state.auth()?;
    let mut changed = false;
    let saved = update_system_config(service.pool(), "Storages", |current| {
        let saved = mp_storage::instances::save_storages(current, &instances)?;
        changed = !crate::json::py_eq(current, &saved);
        Ok(saved)
    })
    .await?;
    match saved {
        Ok(saved) if changed => state.publish_config_changed(["Storages"], saved).await?,
        Ok(_) => {}
        Err(mp_storage::instances::StorageConfigError(message)) => {
            return Err(ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, message));
        }
    }
    let items = storage_options(&service).await?;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Plain {
            page: None,
            count: None,
        },
        items,
        None,
    ))
}

/// `GET /storage/catalog`：内置存储类型，加上配置里出现的其他类型（远程、云图标）。
async fn storage_catalog(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let mut items: Vec<Value> = catalog::storage_catalog()
        .iter()
        .map(|item| {
            json!({
                "type": item["type"],
                "name": item["name"],
                "name_i18n": item["name"],
                "icon": item["icon"],
                "remote": item["remote"],
            })
        })
        .collect();
    let storages = system_config(&service, "Storages").await?;
    for storage in storages.as_array().map_or(&[][..], Vec::as_slice) {
        let Some(kind) = storage
            .get("type")
            .and_then(Value::as_str)
            .filter(|k| !k.is_empty())
        else {
            continue;
        };
        if items.iter().any(|item| item["type"] == kind) {
            continue;
        }
        items.push(json!({
            "type": kind,
            "name": kind,
            "name_i18n": kind,
            "icon": "mdi-cloud-outline",
            "remote": true,
        }));
    }
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}

#[derive(Clone, Copy)]
enum FieldType {
    Str,
    Int,
    Bool,
}

/// `TransferDirectoryConf` 的字段（声明顺序）与默认值。
fn directory_fields() -> Vec<(&'static str, FieldType, Value)> {
    use FieldType::{Bool, Int, Str};
    vec![
        ("name", Str, Value::Null),
        ("priority", Int, json!(0)),
        ("storage", Str, Value::Null),
        ("download_path", Str, Value::Null),
        ("media_type", Str, Value::Null),
        ("media_category", Str, Value::Null),
        ("media_category_id", Str, Value::Null),
        ("download_type_folder", Bool, json!(false)),
        ("download_category_folder", Bool, json!(false)),
        ("monitor_type", Str, Value::Null),
        ("monitor_mode", Str, json!("fast")),
        ("transfer_type", Str, Value::Null),
        ("overwrite_mode", Str, Value::Null),
        ("library_path", Str, Value::Null),
        ("library_storage", Str, Value::Null),
        ("renaming", Bool, json!(false)),
        ("scraping", Bool, json!(false)),
        ("notify", Bool, json!(true)),
        ("library_type_folder", Bool, json!(false)),
        ("library_category_folder", Bool, json!(false)),
    ]
}

/// 按 `TransferDirectoryConf` 校验一条目录配置（宽松类型转换，未知字段丢弃）；不合法时为 500。
pub(crate) fn directory_conf(value: &Value) -> Result<Map<String, Value>, ApiError> {
    let Value::Object(object) = value else {
        return Err(ApiError::internal(&"目录配置不是对象"));
    };
    let mut out = Map::new();
    for (name, kind, default) in directory_fields() {
        let item = match object.get(name) {
            None => default,
            Some(Value::Null) => Value::Null,
            Some(raw) => match kind {
                FieldType::Str => match raw {
                    Value::String(_) => raw.clone(),
                    _ => return Err(ApiError::internal(&format!("目录配置 {name} 不是字符串"))),
                },
                FieldType::Int => mp_auth::lax::optional_int(Some(raw))
                    .map_err(|e| ApiError::internal(&format!("目录配置 {name}: {}", e.0)))?
                    .map_or(Value::Null, Value::from),
                FieldType::Bool => Value::Bool(
                    mp_auth::lax::lax_bool(raw)
                        .map_err(|e| ApiError::internal(&format!("目录配置 {name}: {}", e.0)))?,
                ),
            },
        };
        out.insert(name.to_owned(), item);
    }
    Ok(out)
}

fn has(dir: &Map<String, Value>, key: &str) -> bool {
    dir.get(key).is_some_and(crate::routes::system::truthy)
}

/// `GET /storage/directories`：按用途、存储类型和名称筛选目录配置。
async fn directories(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let q = &ctx.query;
    let directory_type = q.str("directory_type").unwrap_or("all");
    let storage_type = q.str("storage_type").unwrap_or("all");
    let raw = system_config(&service, "Directories").await?;
    let mut dirs = Vec::new();
    if crate::routes::system::truthy(&raw)
        && let Value::Array(items) = &raw
    {
        for item in items {
            dirs.push(directory_conf(item)?);
        }
    }
    let priority = |d: &Map<String, Value>| d.get("priority").and_then(Value::as_i64).unwrap_or(0);
    let dirs: Vec<Map<String, Value>> = match directory_type {
        "download" | "library" => {
            let key = if directory_type == "download" {
                "download_path"
            } else {
                "library_path"
            };
            let mut filtered: Vec<_> = dirs.into_iter().filter(|d| has(d, key)).collect();
            filtered.sort_by_key(priority);
            filtered
        }
        "all" => dirs,
        _ => return Ok(response::fail("directory_type 无效")),
    };
    let mut results = Vec::new();
    for dir in dirs {
        let storage = dir.get("storage").and_then(Value::as_str);
        let library_storage = dir.get("library_storage").and_then(Value::as_str);
        match storage_type {
            "local" => {
                if directory_type == "download" && storage != Some("local") {
                    continue;
                }
                if directory_type == "library" && library_storage != Some("local") {
                    continue;
                }
            }
            "remote" => {
                if directory_type == "download" && storage == Some("local") {
                    continue;
                }
                if directory_type == "library" && library_storage == Some("local") {
                    continue;
                }
            }
            "all" => {}
            _ => return Ok(response::fail("storage_type 无效")),
        }
        if let Some(name) = q.str("name").filter(|n| !n.is_empty()) {
            let own = dir.get("name").and_then(Value::as_str).unwrap_or_default();
            if !own.to_lowercase().contains(&name.to_lowercase()) {
                continue;
            }
        }
        results.push(Value::Object(dir));
    }
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        results,
        None,
    ))
}

/// 存储管理动作（Python `StorageAction`）。
const STORAGE_ACTIONS: &[&str] = &["save_config", "reset_config", "support_transtype", "usage"];

/// `POST /storage/manage`：存储统一管理入口。
async fn manage(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let mut fields = Fields::parse_json_body(&body, content_type);
    let target = fields.required_str("target");
    let action = fields.required_str("action");
    if fields.body_ok()
        && let Some(params) = fields.raw("params")
        && !params.is_object()
    {
        fields.issues.push(crate::response::ValidationIssue::new(
            &["body", "params"],
            "Input should be a valid dictionary",
            "dict_type",
        ));
    }
    let params = fields
        .raw("params")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    fields.finish()?;
    let (target, action) = (target.unwrap_or_default(), action.unwrap_or_default());
    // Python 把参数作为关键字参数透传，与 `storage`/`action` 重名时调用本身失败。
    if let Some(key) = params
        .keys()
        .find(|k| ["self", "storage", "action"].contains(&k.as_str()))
    {
        return Err(ApiError::internal(&format!(
            "manage_storage() got multiple values for argument '{key}'"
        )));
    }
    let service = state.auth()?;
    let (success, message, data) = manage_storage(&service, &target, &action, &params).await?;
    Ok(response::reply(success, &message, data))
}

/// Python `FileManagerModule.storage_manage`（经 `StorageChain.manage_storage`）。
async fn manage_storage(
    service: &mp_auth::service::AuthService,
    target: &str,
    action: &str,
    params: &Map<String, Value>,
) -> Result<(bool, String, Value), ApiError> {
    const DISABLED: &str = "该存储类型未启用或不支持此管理动作";
    if !STORAGE_ACTIONS.contains(&action) {
        return Ok((
            false,
            format!("不支持的存储管理动作：{action}"),
            Value::Null,
        ));
    }
    let storages = system_config(service, "Storages").await?;
    let records: Vec<mp_storage::instances::StorageRecord> = storages
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    let resolved = mp_storage::instances::resolve_storage(&records, target);
    if !resolved.is_local() {
        return Ok((
            false,
            format!("不支持的存储类型：{}", resolved.id),
            Value::Null,
        ));
    }
    let storage = mp_storage::fileitem::LOCAL;
    let written = match action {
        "save_config" => {
            let conf = params
                .get("conf")
                .filter(|c| truthy(c))
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            update_system_config(service.pool(), "Storages", |current| {
                mp_storage::instances::set_storage_config(current, storage, &conf)
            })
            .await
        }
        "reset_config" => {
            update_system_config(service.pool(), "Storages", |current| {
                mp_storage::instances::reset_storage_config(current, storage)
            })
            .await
        }
        "support_transtype" => {
            let transtype: Map<String, Value> = mp_storage::local::TRANSTYPE
                .iter()
                .map(|(k, v)| ((*k).to_owned(), json!(v)))
                .collect();
            return Ok((true, String::new(), json!({ "transtype": transtype })));
        }
        _ => {
            let dirs = system_config(service, "Directories").await?;
            let (total, available) = local_usage(&dirs);
            return Ok((
                true,
                String::new(),
                json!({ "total": total, "available": available }),
            ));
        }
    };
    // Python 的模块调度会吞掉存储实现的异常，统一报“未启用或不支持”。
    match written {
        Ok(Ok(_)) => Ok((true, String::new(), Value::Null)),
        Ok(Err(error)) => {
            tracing::warn!("保存存储配置失败：{}", error.0);
            Ok((false, DISABLED.to_owned(), Value::Null))
        }
        Err(error) => {
            tracing::error!("保存存储配置失败：{error}");
            Ok((false, DISABLED.to_owned(), Value::Null))
        }
    }
}
