//! `/storage`：存储类型目录、目录配置与存储用量（Python `app/api/endpoints/storage.py`）。
//!
//! `POST /storage/manage` 是存储模块的统一管理入口；目录设置页打开时会自动调用一次
//! `{"target": "local", "action": "usage"}` 查询本地存储容量，所以这里只实现本地存储的 `usage`
//! 动作（只读）。其余存储与动作属于存储模块（尚未移植），返回 `success=false`。

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, header};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::catalog;
use crate::query::{PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode, Fields};
use crate::routes::dashboard::local_usage;
use crate::routes::system::system_config;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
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
            Method::POST,
            "/storage/manage",
            Guard::Superuser,
            &[],
            post(manage),
        ),
    ]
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
fn directory_conf(value: &Value) -> Result<Map<String, Value>, ApiError> {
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

/// `POST /storage/manage`：只支持本地存储的 `usage`。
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
    fields.finish()?;
    let (target, action) = (target.unwrap_or_default(), action.unwrap_or_default());
    if target == "local" && action == "usage" {
        let service = state.auth()?;
        let dirs = system_config(&service, "Directories").await?;
        let (total, available) = local_usage(&dirs);
        return Ok(response::ok(
            json!({ "total": total, "available": available }),
        ));
    }
    Ok(response::fail("该存储管理操作尚未支持"))
}
