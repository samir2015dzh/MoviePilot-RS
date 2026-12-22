//! `/mcp/keys`：个人 MCP API 密钥的自助管理与管理员审计（Python `app/api/endpoints/mcpkey.py`，工单 #95）。
//!
//! 只有网页账号的登录会话能管理密钥，个人 MCP 密钥本身不能调用这组接口。完整密钥只在创建的响应里出现一次；全部响应
//! 都禁止缓存。密钥的使用见 [`crate::extract::McpAccess`]。

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post};
use mp_auth::mcpkey::MCP_KEY_CACHE_HEADERS;
use mp_auth::mcpkeys::{self, McpKeyInfo, McpKeyManageError, NewMcpKey};
use mp_auth::token::unix_now;
use serde_json::{Map, Value, json};

use super::history::content_type;
use crate::AppState;
use crate::config_schema::request;
use crate::config_write::detached;
use crate::extract::with_cache_headers;
use crate::query::{PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode, set_header};

const KEY: &[Param] = &[Param::uuid("key_id").required()];
const USER: &[Param] = &[Param::int("user_id").required()];
const USER_KEY: &[Param] = &[
    Param::int("user_id").required(),
    Param::uuid("key_id").required(),
];

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::GET,
            "/mcp/keys",
            Guard::LocalUser,
            PAGINATION,
            get(list_mine),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::POST,
            "/mcp/keys",
            Guard::LocalUser,
            &[],
            post(create_mine),
        ),
        route(
            Method::DELETE,
            "/mcp/keys/{key_id}",
            Guard::LocalUser,
            &[],
            delete(revoke_mine),
        )
        .path_params(KEY),
        route(
            Method::GET,
            "/mcp/keys/users/{user_id}",
            Guard::LocalSuperuser,
            PAGINATION,
            get(list_user),
        )
        .collection(CollectionMode::Optional)
        .path_params(USER),
        route(
            Method::DELETE,
            "/mcp/keys/users/{user_id}/{key_id}",
            Guard::LocalSuperuser,
            &[],
            delete(revoke_user),
        )
        .path_params(USER_KEY),
    ]
}

fn uncached(mut response: Response) -> Response {
    for (name, value) in MCP_KEY_CACHE_HEADERS {
        set_header(&mut response, name, value.to_owned());
    }
    response
}

/// Python `mcp_key_http_error`。
fn failed(error: &McpKeyManageError) -> ApiError {
    let status = match error {
        McpKeyManageError::Invalid(_) => StatusCode::BAD_REQUEST,
        McpKeyManageError::AccountInvalid => StatusCode::UNAUTHORIZED,
        McpKeyManageError::NotFound(_) => StatusCode::NOT_FOUND,
        McpKeyManageError::LimitReached => StatusCode::CONFLICT,
        McpKeyManageError::Db(error) => return ApiError::internal(error),
    };
    let mapped = with_cache_headers(ApiError::new(status, error.to_string()));
    if status == StatusCode::UNAUTHORIZED {
        mapped.with_header("www-authenticate", "Bearer")
    } else {
        mapped
    }
}

fn project(info: &McpKeyInfo, now: f64) -> Map<String, Value> {
    let fields = json!({
        "key_id": info.key_id,
        "name": info.name,
        "key_prefix": info.key_prefix,
        "read_only": info.read_only,
        "scopes": info.scopes,
        "operations": info.operations,
        "created_at": info.created_at,
        "expires_at": info.expires_at,
        "last_used_at": info.last_used_at,
        "is_expired": info.is_expired(now),
    });
    match fields {
        Value::Object(fields) => fields,
        _ => Map::new(),
    }
}

fn listing(ctx: &Ctx, keys: &[McpKeyInfo]) -> Response {
    let now = unix_now();
    let items = keys
        .iter()
        .map(|info| Value::Object(project(info, now)))
        .collect();
    uncached(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        items,
        None,
    ))
}

/// `GET /mcp/keys`：本人的全部密钥，不含明文与摘要。
async fn list_mine(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let user = ctx.user()?;
    let auth = state.auth()?;
    let keys = mcpkeys::list(auth.pool(), user.id, &user.notification_identity).await;
    Ok(listing(&ctx, &keys.map_err(|error| failed(&error))?))
}

/// 请求体的约束；类型与范围已由 [`request`] 校验。
fn new_key(fields: &Map<String, Value>) -> NewMcpKey {
    let texts = |name: &str| {
        let items = fields.get(name).and_then(Value::as_array)?;
        Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        )
    };
    let name = fields.get("name").and_then(Value::as_str);
    NewMcpKey {
        name: name.unwrap_or_default().to_owned(),
        expires_in_days: fields.get("expires_in_days").and_then(Value::as_i64),
        read_only: fields.get("read_only").and_then(Value::as_bool) == Some(true),
        scopes: texts("scopes"),
        operations: texts("operations"),
    }
}

/// `POST /mcp/keys`：创建一把密钥，明文只在这次响应里返回。
async fn create_mine(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = ctx.user()?.clone();
    let auth = state.auth()?;
    let fields = request("McpApiKeyCreateRequest", &body, content_type(&headers))?;
    let new = new_key(&fields);
    detached(async move {
        let now = unix_now();
        let owner = &user.notification_identity;
        let created = mcpkeys::create(auth.pool(), user.id, owner, &new, now)
            .await
            .map_err(|error| failed(&error))?;
        let mut data = project(&created.info, now);
        data.insert("secret".to_owned(), Value::String(created.secret));
        Ok(uncached(response::ok(Value::Object(data))))
    })
    .await
}

fn key_id(ctx: &Ctx) -> Result<String, ApiError> {
    let id = ctx.path.str("key_id").map(str::to_owned);
    id.ok_or_else(|| ApiError::internal(&"路由未声明 key_id"))
}

fn user_id(ctx: &Ctx) -> Result<i64, ApiError> {
    let id = ctx.path.int("user_id");
    id.ok_or_else(|| ApiError::internal(&"路由未声明 user_id"))
}

/// `DELETE /mcp/keys/{key_id}`：吊销本人的一把密钥，立即生效。
async fn revoke_mine(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let user = ctx.user()?.clone();
    let key_id = key_id(&ctx)?;
    let auth = state.auth()?;
    detached(async move {
        mcpkeys::revoke(auth.pool(), user.id, &user.notification_identity, &key_id)
            .await
            .map_err(|error| failed(&error))?;
        Ok(uncached(response::ok(Value::Null)))
    })
    .await
}

/// `GET /mcp/keys/users/{user_id}`：管理员查看指定用户的密钥。
async fn list_user(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let auth = state.auth()?;
    let keys = mcpkeys::list_for_admin(auth.pool(), user_id(&ctx)?).await;
    Ok(listing(&ctx, &keys.map_err(|error| failed(&error))?))
}

/// `DELETE /mcp/keys/users/{user_id}/{key_id}`：管理员吊销指定用户的一把密钥。
async fn revoke_user(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let (user_id, key_id) = (user_id(&ctx)?, key_id(&ctx)?);
    let auth = state.auth()?;
    detached(async move {
        mcpkeys::revoke_for_admin(auth.pool(), user_id, &key_id)
            .await
            .map_err(|error| failed(&error))?;
        Ok(uncached(response::ok(Value::Null)))
    })
    .await
}
