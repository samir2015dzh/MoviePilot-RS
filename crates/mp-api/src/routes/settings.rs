//! 系统设置的读取侧（Python `app/api/endpoints/settings.py` 与 `app/application/settings/service.py`）：
//!
//! - `GET /system/setting/{key}`：部署设置字段或派生属性，否则读系统配置；
//! - `GET /system/settings`：按设置合同发现或读取（默认对敏感值递归脱敏）；
//! - `GET /system/settings/catalog`、`GET /system/settings/describe/{setting_key}`。
//!
//! 设置合同（210 项）取自 [`catalog`]；脱敏判定、revision 与值摘要和 Python 逐项对拍。

use axum::extract::{Path, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use mp_auth::service::AuthService;
use mp_config::Settings;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::catalog;
use crate::json::{py_type_name, setting_revision};
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError};
use crate::routes::system::{self as system_routes, setting_json};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const QUERY: &[Param] = &[
        Param::str("setting_key"),
        Param::str("group"),
        Param::str("keyword"),
        Param::bool("include_values"),
        Param::bool("show_secrets"),
    ];
    const CATALOG: &[Param] = &[
        Param::str("group"),
        Param::str("keyword"),
        Param::str("source"),
        Param::int_range("offset", Some(0), None),
        Param::int_range("limit", Some(1), Some(500)),
    ];
    const DESCRIBE: &[Param] = &[Param::bool("include_value"), Param::bool("show_secrets")];
    vec![
        route(
            Method::GET,
            "/system/setting/{key}",
            Guard::Superuser,
            &[],
            get(get_setting),
        ),
        route(
            Method::GET,
            "/system/settings",
            Guard::Superuser,
            QUERY,
            get(query),
        ),
        route(
            Method::GET,
            "/system/settings/catalog",
            Guard::Superuser,
            CATALOG,
            get(catalog_route),
        ),
        route(
            Method::GET,
            "/system/settings/describe/{setting_key}",
            Guard::Superuser,
            DESCRIBE,
            get(describe_route),
        ),
    ]
}

// ---------------------------------------------------------------------------
// 敏感字段判定（Python `app/application/security/secrets.py`）
// ---------------------------------------------------------------------------

fn insert_boundaries(chars: &[char], boundary: impl Fn(&[char], usize) -> bool) -> Vec<char> {
    let mut out = Vec::with_capacity(chars.len() + 4);
    for (i, c) in chars.iter().enumerate() {
        if i > 0 && boundary(chars, i) {
            out.push('_');
        }
        out.push(*c);
    }
    out
}

/// Python `_normalize_field_name`：驼峰与缩写拆成下划线分隔的小写形式，非字母数字折叠为 `_`。
#[must_use]
pub fn normalize_field_name(value: &str) -> String {
    let max = catalog::secret_keys()["max_field_name_chars"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(256);
    let text = value.trim();
    let chars: Vec<char> = text.chars().collect();
    let chars = if chars.len() > max {
        chars[chars.len() - max..].to_vec()
    } else {
        chars
    };
    // (?<=[A-Z])(?=[A-Z][a-z])
    let chars = insert_boundaries(&chars, |c, i| {
        c[i - 1].is_ascii_uppercase()
            && c[i].is_ascii_uppercase()
            && c.get(i + 1).is_some_and(char::is_ascii_lowercase)
    });
    // (?<=[a-z0-9])(?=[A-Z])
    let chars = insert_boundaries(&chars, |c, i| {
        (c[i - 1].is_ascii_lowercase() || c[i - 1].is_ascii_digit()) && c[i].is_ascii_uppercase()
    });
    let lower: String = chars.iter().collect::<String>().to_lowercase();
    let mut out = String::new();
    let mut pending = false;
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if pending {
                out.push('_');
                pending = false;
            }
            out.push(c);
        } else {
            pending = true;
        }
    }
    if pending {
        out.push('_');
    }
    out.trim_matches('_').to_owned()
}

/// Python `is_secret_setting_key`。
#[must_use]
pub fn is_secret_key(key: &str) -> bool {
    let normalized = normalize_field_name(key);
    if normalized.is_empty() {
        return false;
    }
    let data = catalog::secret_keys();
    let names = |field: &str| -> Vec<&'static str> {
        data[field]
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    };
    let fields = names("field_names");
    fields.contains(&normalized.as_str())
        || names("setting_names").contains(&normalized.as_str())
        || fields
            .iter()
            .any(|name| normalized.ends_with(&format!("_{name}")))
        || names("setting_endings")
            .iter()
            .any(|ending| normalized.ends_with(ending))
}

/// Python `redact_secret_value`。
#[must_use]
pub fn redact_secret_value(value: &Value, redact_scalar: bool) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, item)| {
                    let redacted = if is_secret_key(key) {
                        Value::String("***".to_owned())
                    } else {
                        redact_secret_value(item, redact_scalar)
                    };
                    (key.clone(), redacted)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_secret_value(item, redact_scalar))
                .collect(),
        ),
        Value::String(s) if redact_scalar && !s.is_empty() => Value::String("***".to_owned()),
        other => other.clone(),
    }
}

/// Python `_contains_secret_field`。
#[must_use]
pub fn contains_secret_field(value: &Value) -> bool {
    match value {
        Value::Object(object) => object
            .iter()
            .any(|(key, item)| is_secret_key(key) || contains_secret_field(item)),
        Value::Array(items) => items.iter().any(contains_secret_field),
        _ => false,
    }
}

/// Python `_summarize_setting_value`。
#[must_use]
pub fn summarize(value: &Value, redacted: bool) -> Map<String, Value> {
    let mut summary = Map::new();
    summary.insert("has_value".to_owned(), Value::Bool(!value.is_null()));
    summary.insert(
        "value_type".to_owned(),
        Value::String(py_type_name(value).to_owned()),
    );
    summary.insert("redacted".to_owned(), Value::Bool(redacted));
    match value {
        Value::Array(items) => {
            summary.insert("item_count".to_owned(), json!(items.len()));
            if let Some(first) = items.first() {
                summary.insert("item_type".to_owned(), json!(py_type_name(first)));
            }
        }
        Value::Object(object) => {
            let keys: Vec<&String> = object.keys().collect();
            summary.insert("item_count".to_owned(), json!(keys.len()));
            summary.insert(
                "keys_preview".to_owned(),
                json!(keys.iter().take(10).collect::<Vec<_>>()),
            );
            summary.insert("keys_truncated".to_owned(), json!(keys.len() > 10));
        }
        Value::String(s) => {
            let length = s.chars().count();
            summary.insert("length".to_owned(), json!(length));
            summary.insert(
                "value_preview".to_owned(),
                Value::String(s.chars().take(200).collect()),
            );
            summary.insert("value_truncated".to_owned(), json!(length > 200));
        }
        Value::Null => {}
        other => {
            summary.insert("value_preview".to_owned(), other.clone());
        }
    }
    summary
}

// ---------------------------------------------------------------------------
// 设置合同
// ---------------------------------------------------------------------------

fn normalize_token(value: &str) -> String {
    value.trim().to_lowercase().replace('-', "_")
}

/// Python `resolve_setting_spec`。
pub(crate) fn resolve_spec(setting_key: &str) -> Option<&'static Value> {
    if setting_key.is_empty() {
        return None;
    }
    let token = normalize_token(setting_key);
    let resolved = catalog::key_aliases()
        .get(&token)
        .or_else(|| catalog::single_key_group_aliases().get(&token))?
        .as_str()?;
    catalog::setting_spec(resolved)
}

/// Python `normalize_group`。
fn normalize_group(group: Option<&str>) -> Result<String, String> {
    let Some(group) = group.filter(|g| !g.is_empty()) else {
        return Ok("all".to_owned());
    };
    let token = normalize_token(group);
    if let Some(found) = catalog::group_aliases().get(&token).and_then(Value::as_str) {
        return Ok(found.to_owned());
    }
    if catalog::setting_groups()
        .iter()
        .any(|g| g == token.as_str())
    {
        return Ok(token);
    }
    let groups: Vec<&str> = catalog::setting_groups()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    Err(format!(
        "group 不支持，支持 all/settings/systemconfig 或目录返回的分类：{}",
        groups.join(", ")
    ))
}

pub(crate) fn spec_str<'a>(spec: &'a Value, field: &str) -> &'a str {
    spec[field].as_str().unwrap_or_default()
}

/// Python `list_setting_specs`：按分组与关键字筛选，按 `(source, group, key)` 排序。
fn list_specs(group: Option<&str>, keyword: Option<&str>) -> Result<Vec<&'static Value>, String> {
    let group = normalize_group(group)?;
    let mut specs: Vec<&'static Value> = catalog::setting_specs()
        .iter()
        .filter(|spec| match group.as_str() {
            "all" => true,
            "settings" | "systemconfig" => spec["source"] == group.as_str(),
            other => spec["group"] == other,
        })
        .collect();
    if let Some(keyword) = keyword.filter(|k| !k.is_empty()) {
        let keyword = normalize_token(keyword);
        specs.retain(|spec| {
            ["key", "group", "label", "description"]
                .iter()
                .any(|field| normalize_token(spec_str(spec, field)).contains(&keyword))
        });
    }
    specs.sort_by(|a, b| {
        (
            spec_str(a, "source"),
            spec_str(a, "group"),
            spec_str(a, "key"),
        )
            .cmp(&(
                spec_str(b, "source"),
                spec_str(b, "group"),
                spec_str(b, "key"),
            ))
    });
    Ok(specs)
}

pub(crate) async fn load(service: &AuthService, spec: &Value) -> Result<Value, ApiError> {
    if spec["source"] == "settings" {
        Ok(setting_json(&service.settings(), spec_str(spec, "key")).unwrap_or(Value::Null))
    } else {
        system_routes::system_config(service, spec_str(spec, "systemconfig_key")).await
    }
}

pub(crate) fn should_redact(spec: &Value, value: &Value) -> bool {
    spec["sensitive"] == true
        || is_secret_key(spec_str(spec, "key"))
        || contains_secret_field(value)
}

pub(crate) fn redact_setting_value(spec: &Value, value: &Value) -> Value {
    let redact_scalar =
        is_secret_key(spec_str(spec, "key")) || !(value.is_object() || value.is_array());
    redact_secret_value(value, redact_scalar)
}

fn copy_fields(spec: &Value, out: &mut Map<String, Value>, fields: &[&str]) {
    for field in fields {
        out.insert((*field).to_owned(), spec[*field].clone());
    }
}

fn definition(spec: &Value, value: &Value, sensitive: bool, include_schema: bool) -> Value {
    let schema = &spec["value_schema"];
    let mut out = Map::new();
    copy_fields(spec, &mut out, &["description", "declared_type"]);
    out.insert(
        "default".to_owned(),
        schema.get("default").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "value_shape".to_owned(),
        Value::String(if value.is_null() {
            "null".to_owned()
        } else {
            py_type_name(value).to_owned()
        }),
    );
    out.insert("nullable".to_owned(), spec["nullable"].clone());
    out.insert("sensitive".to_owned(), Value::Bool(sensitive));
    copy_fields(
        spec,
        &mut out,
        &[
            "generic_write_allowed",
            "update_operations",
            "default_match_field",
            "preferred_operation_ids",
            "dependencies",
            "conflicts",
            "apply_mode",
            "unit",
            "examples",
        ],
    );
    out.insert(
        "persistence".to_owned(),
        json!(if spec["source"] == "settings" {
            "app.env"
        } else {
            "database:systemconfig"
        }),
    );
    out.insert("source".to_owned(), json!({ "file": spec["source_file"] }));
    if include_schema {
        out.insert("value_schema".to_owned(), schema.clone());
    }
    Value::Object(out)
}

async fn setting_item(
    service: &AuthService,
    spec: &Value,
    include_value: bool,
    show_secrets: bool,
    include_schema: bool,
) -> Result<Value, ApiError> {
    let value = load(service, spec).await?;
    let sensitive = should_redact(spec, &value);
    let redacted = sensitive && !show_secrets;
    let response_value = if redacted {
        redact_setting_value(spec, &value)
    } else {
        value.clone()
    };
    let mut item = Map::new();
    item.insert("setting_key".to_owned(), spec["key"].clone());
    copy_fields(spec, &mut item, &["source", "group", "label"]);
    item.insert(
        "revision".to_owned(),
        Value::String(setting_revision(&value)),
    );
    item.insert(
        "definition".to_owned(),
        definition(spec, &value, sensitive, include_schema),
    );
    item.extend(summarize(&response_value, redacted));
    if include_value {
        item.insert("value".to_owned(), response_value);
    }
    Ok(Value::Object(item))
}

/// `GET /system/setting/{key}`。
async fn get_setting(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let derived = derived_setting(&service.settings(), &key)?;
    let value = match derived {
        Some(value) => value,
        None => system_routes::system_config(&service, &key).await?,
    };
    Ok(response::ok(json!({ "value": value })))
}

/// 部署设置字段或派生属性（Python `hasattr(settings, key)` 为真的公开名称）；不是设置时为 `None`。
fn derived_setting(settings: &Settings, key: &str) -> Result<Option<Value>, ApiError> {
    if let Some(value) = setting_json(settings, key) {
        return Ok(Some(value));
    }
    let value = match key {
        "CONF" => {
            let conf = settings.conf();
            json!([
                ["torrents", conf.torrents],
                ["refresh", conf.refresh],
                ["tmdb", conf.tmdb],
                ["douban", conf.douban],
                ["fanart", conf.fanart],
                ["meta", conf.meta],
                ["scheduler", conf.scheduler],
                ["threadpool", conf.threadpool],
            ])
        }
        "PROXY" => settings
            .proxy()
            .map_or(Value::Null, |p| json!({ "http": p.http, "https": p.https })),
        "PROXY_SERVER" => settings.proxy_server().map_or(Value::Null, |p| {
            let mut out = Map::new();
            out.insert("server".to_owned(), json!(p.server));
            if let Some(username) = p.username {
                out.insert("username".to_owned(), json!(username));
            }
            if let Some(password) = p.password {
                out.insert("password".to_owned(), json!(password));
            }
            Value::Object(out)
        }),
        "GITHUB_HEADERS" => Value::Object(
            settings
                .github_headers()
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect(),
        ),
        "LOG_MAX_FILE_SIZE_BYTES" => json!(settings.log_max_file_size_bytes()),
        "DB_POSTGRESQL_SOCKET_MODE" => json!(settings.db_postgresql_socket_mode()),
        "DB_POSTGRESQL_TARGET" => json!(settings.db_postgresql_target()),
        "VERSION_FLAG" => json!(settings.version_flag()),
        "RESOURCE_VERSION_FLAG" => json!(settings.resource_version_flag()),
        "NORMAL_USER_AGENT" => json!(mp_config::NORMAL_USER_AGENT),
        "USER_AGENT" => json!(settings.user_agent(catalog::app_version())),
        // 路径属性在 Python 版无法序列化为 JSON，统一响应为 500。
        "CACHE_PATH"
        | "CONFIG_PATH"
        | "COOKIE_PATH"
        | "DATABASE_BACKUP_PATH"
        | "INNER_CONFIG_PATH"
        | "LOG_PATH"
        | "PACKAGE_CACHE_PATH"
        | "PLUGIN_DATA_PATH"
        | "ROOT_PATH"
        | "TEMP_PATH" => {
            return Err(ApiError::internal(&format!("{key} 是路径对象，无法序列化")));
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `GET /system/settings`。
async fn query(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let q = &ctx.query;
    let show_secrets = q.bool("show_secrets").unwrap_or(false);
    if let Some(setting_key) = q.str("setting_key").filter(|k| !k.is_empty()) {
        let include = q.bool("include_values").unwrap_or(true);
        let Some(spec) = resolve_spec(setting_key) else {
            return Ok(response::fail(&format!(
                "系统设置项 '{setting_key}' 不存在"
            )));
        };
        let item = setting_item(&service, spec, include, show_secrets, true).await?;
        return Ok(response::ok(json!({
            "matched_count": 1,
            "include_values": include,
            "show_secrets": show_secrets,
            "settings": [item],
        })));
    }
    let group = if q.last("group").is_some() {
        q.str("group")
    } else {
        Some("all")
    };
    let specs = match list_specs(group, q.str("keyword")) {
        Ok(specs) if specs.is_empty() => {
            return Ok(response::fail("没有找到匹配的系统设置项"));
        }
        Ok(specs) => specs,
        Err(message) => return Ok(response::fail(&message)),
    };
    let include = q.bool("include_values").unwrap_or(false);
    let mut items = Vec::with_capacity(specs.len());
    for spec in specs {
        items.push(setting_item(&service, spec, include, show_secrets, false).await?);
    }
    Ok(response::ok(json!({
        "matched_count": items.len(),
        "include_values": include,
        "show_secrets": show_secrets,
        "settings": items,
    })))
}

/// `GET /system/settings/catalog`：轻量合同列表，不读取当前值。
async fn catalog_route(ctx: Ctx) -> Response {
    let q = &ctx.query;
    let source = q.str("source");
    if source.is_some_and(|s| s != "settings" && s != "systemconfig") {
        return response::fail("source 仅支持 settings 或 systemconfig");
    }
    let group = if q.last("group").is_some() {
        q.str("group")
    } else {
        Some("all")
    };
    let mut specs = match list_specs(group, q.str("keyword")) {
        Ok(specs) => specs,
        Err(message) => return response::fail(&message),
    };
    if let Some(source) = source.filter(|s| !s.is_empty()) {
        specs.retain(|spec| spec["source"] == source);
    }
    let offset = usize::try_from(q.int("offset").unwrap_or(0)).unwrap_or(0);
    let limit = usize::try_from(q.int("limit").unwrap_or(100)).unwrap_or(100);
    let page: Vec<Value> = specs
        .iter()
        .skip(offset)
        .take(limit)
        .map(|spec| {
            let mut item = Map::new();
            item.insert("setting_key".to_owned(), spec["key"].clone());
            copy_fields(
                spec,
                &mut item,
                &[
                    "source",
                    "group",
                    "label",
                    "description",
                    "declared_type",
                    "sensitive",
                    "generic_write_allowed",
                    "update_operations",
                    "default_match_field",
                    "preferred_operation_ids",
                    "dependencies",
                    "conflicts",
                    "apply_mode",
                    "unit",
                    "examples",
                ],
            );
            Value::Object(item)
        })
        .collect();
    response::ok(json!({
        "matched_count": specs.len(),
        "returned_count": page.len(),
        "offset": offset,
        "limit": limit,
        "has_more": offset + page.len() < specs.len(),
        "settings": page,
    }))
}

/// `GET /system/settings/describe/{setting_key}`。
async fn describe_route(
    State(state): State<AppState>,
    Path(setting_key): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let Some(spec) = resolve_spec(&setting_key) else {
        return Ok(response::fail(&format!(
            "系统设置项 '{setting_key}' 不存在"
        )));
    };
    let include = ctx.query.bool("include_value").unwrap_or(true);
    let show_secrets = ctx.query.bool("show_secrets").unwrap_or(false);
    let item = setting_item(&service, spec, include, show_secrets, true).await?;
    Ok(response::ok(item))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_keys_match_python() {
        for case in catalog::secret_keys()["cases"].as_array().unwrap() {
            let name = case[0].as_str().unwrap();
            assert_eq!(
                Value::Bool(is_secret_key(name)),
                case[1],
                "is_secret_setting_key({name:?})"
            );
        }
    }

    #[test]
    fn summaries_and_redaction_match_python() {
        for case in catalog::data()["value_cases"].as_array().unwrap() {
            let value = &case["value"];
            if let Some(summary) = case.get("summary") {
                assert_eq!(&Value::Object(summarize(value, false)), summary, "{value}");
                assert_eq!(
                    &Value::Object(summarize(value, true)),
                    &case["summary_redacted"]
                );
            }
            if let Some(redacted) = case.get("redact") {
                assert_eq!(&redact_secret_value(value, false), redacted);
                assert_eq!(&redact_secret_value(value, true), &case["redact_scalar"]);
                assert_eq!(
                    Value::Bool(contains_secret_field(value)),
                    case["contains_secret"]
                );
            }
        }
    }

    #[test]
    fn spec_resolution_and_listing() {
        assert_eq!(resolve_spec("scrap-source").unwrap()["key"], "SCRAP_SOURCE");
        assert_eq!(resolve_spec("downloaders").unwrap()["key"], "Downloaders");
        assert!(resolve_spec("no_such_key").is_none());
        assert_eq!(list_specs(Some("all"), None).unwrap().len(), 210);
        assert!(list_specs(Some("nope"), None).is_err());
    }
}
