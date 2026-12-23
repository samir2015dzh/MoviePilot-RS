//! `GET /github/auth/status`：只读部署设置与系统配置，不访问 GitHub（`valid` 恒为 `null`，等同 Python 版网络不可达时），
//! 也不刷新临近过期的 OAuth 令牌。授权登录不移植，网页据此显示已配置的令牌。

use axum::extract::State;
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use serde_json::{Value, json};

use crate::AppState;
use crate::registry::{Guard, Route, route};
use crate::response::{self, ApiError};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![route(
        Method::GET,
        "/github/auth/status",
        Guard::Superuser,
        &[],
        get(github_status),
    )]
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
