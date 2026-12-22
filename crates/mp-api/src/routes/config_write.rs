//! 系统设置的写入接口（Python `app/api/endpoints/settings.py`、`app/api/endpoints/identifiers.py`）：
//!
//! - `POST /system/env`：批量更新部署设置；
//! - `POST /system/setting/{key}`：更新一项部署设置或系统配置；
//! - `POST /system/settings`：按设置合同更新（替换、合并字典、增删列表项，可带修订标识）；
//! - `GET`、`POST /system/identifiers`：自定义识别词。
//!
//! 全部只给超级管理员。写入规则见 [`crate::config_write`]。

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::config_schema::{object_body, request, scalar_or_container_body};
use crate::config_write::{
    SettingUpdate, WriteError, detached, update_by_contract, update_environment, update_setting,
};
use crate::registry::{Guard, Route, route};
use crate::response::{self, ApiError};
use crate::routes::history::content_type;
use crate::routes::system::system_config;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::POST,
            "/system/env",
            Guard::Superuser,
            &[],
            post(set_env),
        ),
        route(
            Method::POST,
            "/system/setting/{key}",
            Guard::Superuser,
            &[],
            post(set_setting),
        ),
        route(
            Method::POST,
            "/system/settings",
            Guard::Superuser,
            &[],
            post(update_settings),
        ),
        route(
            Method::GET,
            "/system/identifiers",
            Guard::Superuser,
            &[],
            get(identifiers),
        ),
        route(
            Method::POST,
            "/system/identifiers",
            Guard::Superuser,
            &[],
            post(update_identifiers),
        ),
    ]
}

/// `POST /system/env`。
async fn set_env(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let env = object_body(&body, content_type(&headers))?;
    let (success, message, data) = detached(update_environment(state, env)).await?;
    Ok(response::reply(success, &message, data))
}

/// `POST /system/setting/{key}`。
async fn set_setting(
    State(state): State<AppState>,
    Path(key): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let value = scalar_or_container_body(&body, content_type(&headers))?;
    let (success, message) = detached(update_setting(state, key, value)).await?;
    Ok(response::reply(success, &message, Value::Null))
}

/// 更新命令的响应：过期快照为 409，内容不合法为失败提示。
fn settle(result: Result<Map<String, Value>, WriteError>) -> Result<Response, ApiError> {
    match result {
        Ok(data) => {
            let message = data["message"].as_str().unwrap_or_default().to_owned();
            Ok(response::reply(true, &message, Value::Object(data)))
        }
        Err(WriteError::Conflict(message)) => Err(ApiError::new(StatusCode::CONFLICT, message)),
        Err(WriteError::Invalid(message)) => Ok(response::fail(&message)),
        Err(WriteError::Corrupt(message)) => Err(ApiError::internal(&message)),
        Err(WriteError::Internal(error)) => Err(error),
    }
}

/// `POST /system/settings`。
async fn update_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut payload = request("SystemSettingsUpdateRequest", &body, content_type(&headers))?;
    let text = |payload: &Map<String, Value>, field: &str| {
        payload
            .get(field)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let update = SettingUpdate {
        key: text(&payload, "setting_key").unwrap_or_default(),
        operation: text(&payload, "operation").unwrap_or_else(|| "replace".to_owned()),
        match_field: text(&payload, "match_field"),
        expected_revision: text(&payload, "expected_revision"),
        remove_keys: payload
            .get("remove_keys")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|key| key.as_str().map(str::to_owned))
            .collect(),
        value: payload.shift_remove("value").unwrap_or_default(),
        match_value: payload.shift_remove("match_value").unwrap_or_default(),
        ..SettingUpdate::default()
    };
    settle(detached(async move { Ok(update_by_contract(state, update).await) }).await?)
}

/// 识别词列表，只保留文本项。
fn identifier_lines(value: &Value) -> Vec<&Value> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item.is_string())
        .collect()
}

/// `GET /system/identifiers`。
async fn identifiers(State(state): State<AppState>) -> Result<Response, ApiError> {
    let value = system_config(&*state.auth()?, "CustomIdentifiers").await?;
    let lines = identifier_lines(&value);
    Ok(response::ok(
        json!({ "count": lines.len(), "identifiers": lines }),
    ))
}

/// `POST /system/identifiers`：整体替换，可带旧值防止覆盖其他会话的修改。
async fn update_identifiers(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut payload = request(
        "CustomIdentifiersUpdateRequest",
        &body,
        content_type(&headers),
    )?;
    let update = SettingUpdate {
        key: "CustomIdentifiers".to_owned(),
        operation: "replace".to_owned(),
        value: payload.shift_remove("identifiers").unwrap_or_default(),
        expected_value: payload
            .shift_remove("expected_identifiers")
            .filter(|value| !value.is_null()),
        managed: true,
        ..SettingUpdate::default()
    };
    let service = state.auth()?;
    let result = detached(async move { Ok(update_by_contract(state, update).await) }).await?;
    let result = match result {
        Ok(mut data) => {
            let value = system_config(&service, "CustomIdentifiers").await?;
            let lines = identifier_lines(&value);
            data.insert("count".to_owned(), json!(lines.len()));
            data.insert("identifiers".to_owned(), json!(lines));
            Ok(data)
        }
        failed => failed,
    };
    settle(result)
}
