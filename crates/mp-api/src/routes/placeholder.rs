//! 依赖尚未移植的子系统的接口：返回 Python 版在该子系统“什么都没有配置”时的结果，保证登录后
//! 外壳与只读页面能正常渲染。子系统移植后由对应工单替换。
//!
//! | 接口 | 子系统 | 返回 |
//! |---|---|---|
//! | `GET /plugin/runtime` | 插件 | 就绪、代次 0、无待处理/失败/需重启插件 |
//! | `GET /plugin/`、`/plugin/sidebar_nav`、`/plugin/dashboard/meta`、`/plugin/remotes` | 插件 | 空列表 |
//! | `GET /subscribe/`、`/subscribe/user/{username}` | 订阅 | 空列表 |
//! | `GET /site/` | 站点 | 空列表 |
//! | `GET /transfer/queue/page` | 整理队列（内存态） | 空窗口，回显 `page`/`count` |
//! | `GET /history/transfer` | 整理历史 | `{"list": [], "total": 0}` |
//!
//! 另有 `GET /github/auth/status`：只读部署设置与系统配置，不访问 GitHub（`valid` 恒为 `null`，
//! 等同 Python 版网络不可达时），也不刷新临近过期的 OAuth 令牌。

use axum::extract::State;
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use serde_json::{Value, json};

use crate::AppState;
use crate::query::{PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode};

const PLAIN: CollectionMode = CollectionMode::Plain {
    page: None,
    count: None,
};

/// `GET /plugin/` 的查询参数。
const PLUGINS: &[Param] = &[
    Param::str("state"),
    Param::bool("force"),
    Param::str("query"),
    Param::int_range("max_results", Some(1), Some(200)),
    Param::PAGE,
    Param::COUNT,
];
/// `GET /plugin/remotes` 的查询参数。
const REMOTES: &[Param] = &[Param::required_str("token"), Param::PAGE, Param::COUNT];
/// `GET /transfer/queue/page` 的查询参数。
const QUEUE: &[Param] = &[
    Param::int_range("page", Some(1), None),
    Param::int_range("count", Some(1), Some(200)),
];
/// `GET /history/transfer` 的查询参数。
const HISTORY: &[Param] = &[
    Param::str("title"),
    Param::int_range("page", Some(1), None),
    Param::int_range("count", Some(1), None),
    Param::bool("status"),
    Param::literal("origin", &["external"]),
];

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::GET,
            "/plugin/runtime",
            Guard::Superuser,
            &[],
            get(plugin_runtime),
        ),
        route(
            Method::GET,
            "/plugin/",
            Guard::Superuser,
            PLUGINS,
            get(empty_plain),
        )
        .collection(PLAIN),
        route(
            Method::GET,
            "/plugin/sidebar_nav",
            Guard::Token,
            PAGINATION,
            get(empty_optional),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/plugin/dashboard/meta",
            Guard::Superuser,
            PAGINATION,
            get(empty_optional),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/plugin/remotes",
            Guard::Public,
            REMOTES,
            get(plugin_remotes),
        )
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/subscribe/",
            Guard::ActiveUser,
            PAGINATION,
            get(empty_plain),
        )
        .collection(PLAIN),
        route(
            Method::GET,
            "/subscribe/user/{username}",
            Guard::ActiveUser,
            PAGINATION,
            get(empty_plain),
        )
        .collection(PLAIN),
        route(
            Method::GET,
            "/site/",
            Guard::ManageUser,
            PAGINATION,
            get(empty_plain),
        )
        .collection(PLAIN),
        route(
            Method::GET,
            "/transfer/queue/page",
            Guard::Token,
            QUEUE,
            get(transfer_queue),
        ),
        route(
            Method::GET,
            "/history/transfer",
            Guard::Token,
            HISTORY,
            get(transfer_history),
        ),
        route(
            Method::GET,
            "/github/auth/status",
            Guard::Superuser,
            &[],
            get(github_status),
        ),
    ]
}

/// 空列表（普通列表语义）。
async fn empty_plain(ctx: Ctx) -> Response {
    response::collection(&ctx.query, PLAIN, Vec::new(), None)
}

/// 空列表（兼容分页语义）。
async fn empty_optional(ctx: Ctx) -> Response {
    response::collection(&ctx.query, CollectionMode::Optional, Vec::new(), None)
}

/// `GET /plugin/runtime`：没有插件时的运行时摘要。
async fn plugin_runtime() -> Response {
    response::ok(json!({
        "ready": true,
        "generation": 0,
        "pending_count": 0,
        "failed_count": 0,
        "restart_required_plugin_ids": [],
        "gil_enabled_plugin_ids": [],
        "active_operation": null,
    }))
}

/// `GET /plugin/remotes?token=moviepilot`：插件联邦组件。
async fn plugin_remotes(ctx: Ctx) -> Result<Response, ApiError> {
    if ctx.query.str("token") != Some("moviepilot") {
        return Err(ApiError::forbidden("Forbidden"));
    }
    Ok(response::collection(
        &ctx.query,
        CollectionMode::Optional,
        Vec::new(),
        None,
    ))
}

/// `GET /transfer/queue/page`：空整理队列窗口。
async fn transfer_queue(ctx: Ctx) -> Response {
    response::ok(json!({
        "items": [],
        "total": 0,
        "page": ctx.query.int("page").unwrap_or(1),
        "count": ctx.query.int("count").unwrap_or(100),
    }))
}

/// `GET /history/transfer`：空整理历史。
async fn transfer_history() -> Response {
    response::ok(json!({ "list": [], "total": 0 }))
}

/// GitHub 设备授权需要的权限范围。
const GITHUB_SCOPES: [&str; 3] = ["read:user", "repo", "workflow"];

fn mask_token(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() <= 8 {
        let head: String = chars.iter().take(2).collect();
        return format!("{head}…");
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

/// `GET /github/auth/status`：令牌脱敏状态。
async fn github_status(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = state.auth()?;
    let token = service
        .settings()
        .github_token
        .clone()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if token.is_empty() {
        return Ok(response::ok(json!({
            "configured": false,
            "valid": null,
            "source": null,
            "login": null,
            "masked_token": null,
            "expires_at": null,
            "needs_reauthorization": false,
        })));
    }
    let metadata = match crate::store::system_config(service.pool(), "GithubAuth").await? {
        Value::Object(object) => object,
        _ => serde_json::Map::new(),
    };
    let has_metadata = !metadata.is_empty();
    let mut needs_reauthorization = false;
    if has_metadata {
        let scope = match metadata.get("scope") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        let granted: Vec<&str> = scope
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .collect();
        needs_reauthorization = !GITHUB_SCOPES.iter().all(|s| granted.contains(s));
    }
    let login = match metadata.get("login") {
        Some(Value::String(s)) => Some(s.trim().to_owned()),
        Some(Value::Null) | None => None,
        Some(other) if crate::routes::system::truthy(other) => Some(other.to_string()),
        Some(_) => None,
    }
    .filter(|s| !s.is_empty());
    let expires_at = metadata
        .get("expires_at")
        .filter(|v| !v.is_null())
        .and_then(mp_auth::lax::py_int);
    Ok(response::ok(json!({
        "configured": true,
        "valid": null,
        "source": if has_metadata { "oauth" } else { "manual" },
        "login": login,
        "masked_token": mask_token(&token),
        "expires_at": expires_at,
        "needs_reauthorization": needs_reauthorization,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_mask() {
        assert_eq!(mask_token("ghp_1234567890abcd"), "ghp_…abcd");
        assert_eq!(mask_token("abcdefgh"), "ab…");
    }
}
