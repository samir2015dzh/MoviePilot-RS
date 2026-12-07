//! `/auth`：登录方式发现与插件票据兑换（Python `app/api/endpoints/auth.py`）。
//!
//! Rust 版没有插件系统：提供方只有内建的通行密钥，票据兑换一律视为无效票据。

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, header};
use axum::response::Response;
use axum::routing::{get, post};
use mp_auth::store;
use serde_json::{Value, json};

use crate::AppState;
use crate::response::{
    self, ApiError, COLLECTION_PAGE_HEADER, COLLECTION_PAGE_SIZE_HEADER, COLLECTION_RESULT_HEADER,
    COLLECTION_TOTAL_HEADER, Fields,
};

/// 路由（挂在 `{API_V1_STR}/auth` 下）。
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/providers", get(providers))
        .route("/exchange", post(exchange))
}

/// `GET /auth/providers`：启用的登录方式（兼容可选分页）。
async fn providers(State(state): State<AppState>, request: Request) -> Result<Response, ApiError> {
    let query: Vec<(String, String)> = request
        .uri()
        .query()
        .map(|q| {
            form_urlencoded::parse(q.as_bytes())
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect()
        })
        .unwrap_or_default();
    let (page, count) = response::pagination_params(&query)?;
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
    let total = providers.len();
    let items: Vec<Value> = match response::resolve_pagination(page, count) {
        Some((page, count)) => {
            let start = usize::try_from((page - 1).saturating_mul(count)).unwrap_or(usize::MAX);
            let count = usize::try_from(count).unwrap_or(usize::MAX);
            providers.into_iter().skip(start).take(count).collect()
        }
        None => providers,
    };
    let result_count = items.len();
    let mut response = response::ok(Value::Array(items));
    response::set_header(&mut response, COLLECTION_TOTAL_HEADER, total.to_string());
    response::set_header(
        &mut response,
        COLLECTION_RESULT_HEADER,
        result_count.to_string(),
    );
    if let Some((page, count)) = response::resolve_pagination(page, count) {
        response::set_header(&mut response, COLLECTION_PAGE_HEADER, page.to_string());
        response::set_header(
            &mut response,
            COLLECTION_PAGE_SIZE_HEADER,
            count.to_string(),
        );
    }
    Ok(response)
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
