//! `/user`：用户列表、详情、当前用户与用户配置读取（Python `app/api/endpoints/user.py`）。

use axum::extract::{Path, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use mp_auth::store::{self, UserRecord};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::query::PAGINATION;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::GET,
            "/user/",
            Guard::Superuser,
            PAGINATION,
            get(list_users),
        )
        .collection(CollectionMode::Plain {
            page: None,
            count: None,
        }),
        route(
            Method::GET,
            "/user/current",
            Guard::ActiveUser,
            &[],
            get(current_user),
        ),
        route(
            Method::GET,
            "/user/config/{key}",
            Guard::ActiveUser,
            &[],
            get(user_config),
        ),
        route(
            Method::GET,
            "/user/{username}",
            Guard::ActiveUser,
            &[],
            get(user_by_name),
        ),
    ]
}

/// pydantic 宽松布尔，失败时视为响应校验错误（500）。
fn strict_bool(value: &Value) -> Result<bool, ApiError> {
    mp_auth::lax::lax_bool(value)
        .map_err(|e| ApiError::internal(&format!("用户权限字段校验失败: {}", e.0)))
}

/// `UserPermissions`（`TypedDict(total=False)`）：按声明顺序输出已知键，丢弃未知键。
fn permissions_json(value: Option<&Value>) -> Result<Value, ApiError> {
    let object = match value {
        Some(Value::Object(object)) => object,
        // Python `value or {}`：假值视为空权限。
        None | Some(Value::Null | Value::Bool(false)) => return Ok(json!({})),
        Some(Value::Array(items)) if items.is_empty() => return Ok(json!({})),
        Some(Value::String(s)) if s.is_empty() => return Ok(json!({})),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => return Ok(json!({})),
        Some(_) => return Err(ApiError::internal(&"用户权限不是对象")),
    };
    let mut out = Map::new();
    for key in ["search", "subscribe", "manage", "admin"] {
        if let Some(item) = object.get(key) {
            out.insert(key.to_owned(), Value::Bool(strict_bool(item)?));
        }
    }
    if let Some(features) = object.get("features") {
        let Value::Object(features) = features else {
            return Err(ApiError::internal(&"用户功能权限不是对象"));
        };
        let mut normalized = Map::new();
        for (key, item) in features {
            normalized.insert(key.clone(), Value::Bool(strict_bool(item)?));
        }
        out.insert("features".to_owned(), Value::Object(normalized));
    }
    Ok(Value::Object(out))
}

/// `settings`：Python `value or {}`，非对象时为响应校验错误。
fn settings_json(value: Option<&Value>) -> Result<Value, ApiError> {
    match value {
        Some(Value::Object(object)) => Ok(Value::Object(object.clone())),
        None | Some(Value::Null | Value::Bool(false)) => Ok(json!({})),
        Some(Value::Array(items)) if items.is_empty() => Ok(json!({})),
        Some(Value::String(s)) if s.is_empty() => Ok(json!({})),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => Ok(json!({})),
        Some(_) => Err(ApiError::internal(&"用户设置不是对象")),
    }
}

/// Python `User` 响应模型（字段顺序：`UserBase` 字段在前，`id` 在后）。
pub fn user_json(user: &UserRecord) -> Result<Value, ApiError> {
    Ok(json!({
        "name": user.name,
        "email": user.email,
        "is_active": user.is_active,
        "is_superuser": user.is_superuser,
        "avatar": user.avatar,
        "is_otp": user.is_otp,
        "permissions": permissions_json(user.permissions.as_ref())?,
        "settings": settings_json(user.settings.as_ref())?,
        "id": user.id,
    }))
}

/// `GET /user/`：全部网页账号（超级管理员）；带 `page`/`count` 时按数据库窗口读取。
async fn list_users(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let window = response::resolve_pagination(ctx.query.int("page"), ctx.query.int("count"));
    let total = crate::store::count_users(service.pool()).await?;
    let users = crate::store::list_users(service.pool(), window).await?;
    let items = users.iter().map(user_json).collect::<Result<Vec<_>, _>>()?;
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Plain {
            page: None,
            count: None,
        },
        items,
        u64::try_from(total).ok(),
    ))
}

/// `GET /user/current`。
async fn current_user(ctx: Ctx) -> Result<Response, ApiError> {
    Ok(response::ok(user_json(ctx.user()?)?))
}

/// `GET /user/config/{key}`：当前用户的个人配置。
async fn user_config(
    State(state): State<AppState>,
    Path(key): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let value = crate::store::user_config(service.pool(), &ctx.user()?.name, &key).await?;
    Ok(response::ok(json!({ "value": value })))
}

/// `GET /user/{username}`：本人或超级管理员可查看。
async fn user_by_name(
    State(state): State<AppState>,
    Path(username): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let current = ctx.user()?;
    let Some(user) = store::user_by_name(service.pool(), &username).await? else {
        return Err(ApiError::not_found("用户不存在"));
    };
    if user.id != current.id && !current.is_superuser {
        return Err(ApiError::forbidden("用户权限不足"));
    }
    Ok(response::ok(user_json(&user)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions_follow_typed_dict() {
        let value = json!({"features": {"b": "yes", "a": 1}, "zzz": 1, "manage": "1", "search": 0});
        assert_eq!(
            crate::json::to_pydantic(&permissions_json(Some(&value)).unwrap()),
            br#"{"search":false,"manage":true,"features":{"b":true,"a":true}}"#
        );
        assert!(permissions_json(Some(&json!({"search": "maybe"}))).is_err());
        assert_eq!(permissions_json(Some(&json!([]))).unwrap(), json!({}));
    }
}
