//! `/auth`：登录方式发现与插件票据兑换（Python `app/api/endpoints/auth.py`）。
//!
//! Rust 版没有插件系统：提供方只有内建的通行密钥，票据兑换一律视为无效票据。

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, header};
use axum::response::Response;
use axum::routing::{get, post};
use mp_auth::store;
use serde_json::{Value, json};

use crate::AppState;
use crate::query::PAGINATION;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode, Fields};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::GET,
            "/auth/providers",
            Guard::Public,
            PAGINATION,
            get(providers),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::POST,
            "/auth/exchange",
            Guard::Public,
            &[],
            post(exchange),
        ),
    ]
}

/// `GET /auth/providers`：启用的登录方式（兼容可选分页）。
async fn providers(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let has_passkey = store::any_passkey(service.pool()).await?;
    let providers: Vec<Value> = [json!({
        "id": "system:passkey",
        "type": "system",
        "name": "通行密钥",
        "enabled": has_passkey,
        "method": "passkey",
        "icon": "material-symbols:passkey",
        "component": null,
        "plugin_id": null,
        "remote": null,
    })]
    .into_iter()
    .filter(|p| p["enabled"] != Value::Bool(false))
    .collect();
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        providers,
        None,
    ))
}

/// `POST /auth/exchange`：插件认证票据兑换。Rust 版不签发插件票据，校验请求体后固定返回 401。
async fn exchange(headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let mut fields = Fields::parse_json_body(&body, content_type);
    fields.required_str("ticket");
    fields.finish()?;
    Err(ApiError::unauthorized("认证票据无效或已过期"))
}
