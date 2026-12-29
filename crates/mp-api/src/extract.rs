//! 认证提取器（Python `app/adapters/web/security/access.py`、`app/api/dependencies/auth.py`、
//! `app/api/dependencies/mcpkey.py` 的 `FastAPI` 依赖）。
//!
//! 路由只要在参数里声明对应提取器即可得到同样的鉴权行为；同一请求内多次使用时，令牌载荷与当前
//! 用户会缓存在请求扩展里，不会重复查库（与 `FastAPI` 依赖缓存一致）。
//!
//! 依赖写入的响应头（资源令牌 `Set-Cookie`、MCP 禁止缓存头）先放进请求级的 [`ResponseHeaderSlot`]，
//! 由 [`response_header_layer`] 在处理结束后合并到响应；状态码不小于 400 时丢弃，等同 `FastAPI`
//! 抛出 `HTTPException` 时不带上 `Response` 参数上的头。

use std::sync::{Arc, Mutex};

use axum::extract::{FromRef, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use mp_auth::mcpkey::{self, MCP_KEY_CACHE_HEADERS, RequestOrigin};
use mp_auth::permissions::has_web_permission;
use mp_auth::service::{AuthError, AuthService, McpKeyAuthError};
use mp_auth::store::{self, UserRecord};
use mp_auth::token::TokenPayload;
use serde_json::{Map, Value};

use crate::AppState;
use crate::proxy::{ClientInfo, client_info};
use crate::response::{ApiError, append_headers};

// ---------------------------------------------------------------------------
// 响应头暂存
// ---------------------------------------------------------------------------

/// 请求级响应头暂存（FastAPI 依赖里的 `response: Response` 参数）。
#[derive(Debug, Clone, Default)]
pub struct ResponseHeaderSlot(Arc<Mutex<Vec<(HeaderName, String)>>>);

impl ResponseHeaderSlot {
    /// 追加一个响应头。
    pub fn push(&self, name: HeaderName, value: impl Into<String>) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((name, value.into()));
    }

    fn take(&self) -> Vec<(HeaderName, String)> {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// 中间件：为每个请求准备 [`ResponseHeaderSlot`]，处理成功（状态码 < 400）时合并暂存的响应头。
pub async fn response_header_layer(mut request: Request, next: Next) -> Response {
    let slot = ResponseHeaderSlot::default();
    request.extensions_mut().insert(slot.clone());
    let mut response = next.run(request).await;
    let headers = slot.take();
    if response.status().as_u16() < 400 {
        append_headers(response.headers_mut(), &headers);
    }
    response
}

/// 往当前请求的暂存区追加响应头（没有挂中间件时忽略）。
pub fn push_response_header(parts: &Parts, name: &'static str, value: impl Into<String>) {
    if let Some(slot) = parts.extensions.get::<ResponseHeaderSlot>() {
        slot.push(HeaderName::from_static(name), value);
    }
}

// ---------------------------------------------------------------------------
// 请求信息
// ---------------------------------------------------------------------------

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// `FastAPI` `get_authorization_scheme_param`：在第一个空格处切分，参数去首尾空白。
#[must_use]
pub fn authorization_scheme_param(header: Option<&str>) -> (String, String) {
    let Some(header) = header.filter(|h| !h.is_empty()) else {
        return (String::new(), String::new());
    };
    let (scheme, param) = header.split_once(' ').unwrap_or((header, ""));
    (scheme.to_owned(), param.trim().to_owned())
}

/// `Authorization: Bearer <token>` 中的令牌（`OAuth2PasswordBearer(auto_error=False)`）。
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let (scheme, param) = authorization_scheme_param(header_str(headers, "authorization"));
    (scheme.eq_ignore_ascii_case("bearer") && !param.is_empty()).then_some(param)
}

/// Starlette 的 Cookie 解析（`cookie_parser`）：按 `;` 切分，同名取最后一个，值去掉引号。
#[must_use]
pub fn request_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut found = None;
    for header in headers.get_all("cookie") {
        let Ok(header) = header.to_str() else {
            continue;
        };
        for chunk in header.split(';') {
            let (key, value) = chunk.split_once('=').unwrap_or(("", chunk));
            if key.trim() == name {
                found = Some(unquote_cookie(value.trim()));
            }
        }
    }
    found
}

/// `http.cookies._unquote`：去掉双引号并处理反斜杠转义（含三位八进制）。
fn unquote_cookie(value: &str) -> String {
    let Some(inner) = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .filter(|_| value.len() >= 2)
    else {
        return value.to_owned();
    };
    let chars: Vec<char> = inner.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            let octal: String = chars[i + 1..chars.len().min(i + 4)].iter().collect();
            if octal.chars().count() == 3
                && octal.starts_with(['0', '1', '2', '3'])
                && octal.chars().all(|c| c.is_digit(8))
                && let Ok(code) = u32::from_str_radix(&octal, 8)
                && let Some(c) = char::from_u32(code)
            {
                out.push(c);
                i += 4;
                continue;
            }
            out.push(chars[i + 1]);
            i += 2;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// 查询参数（同名取最后一个，空串视为未提供）。
#[must_use]
pub fn query_param(parts: &Parts, name: &str) -> Option<String> {
    let query = parts.uri.query()?;
    form_urlencoded::parse(query.as_bytes())
        .filter(|(k, _)| k == name)
        .last()
        .map(|(_, v)| v.into_owned())
        .filter(|v| !v.is_empty())
}

/// 请求是否经 HTTPS 到达（Python：`request.url.scheme == "https"` 或第一个 `X-Forwarded-Proto`
/// 转小写为 `https`）。
#[must_use]
pub fn is_https(client: &ClientInfo, headers: &HeaderMap) -> bool {
    client.scheme == "https"
        || header_str(headers, "x-forwarded-proto").is_some_and(|v| v.to_lowercase() == "https")
}

fn auth_service<S>(state: &S) -> Result<Arc<AuthService>, ApiError>
where
    AppState: FromRef<S>,
{
    AppState::from_ref(state).auth()
}

impl From<AuthError> for ApiError {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::Unauthorized(message) => Self::unauthorized(message),
            AuthError::Forbidden(message) => Self::forbidden(message),
            AuthError::Db(error) => Self::internal(&error),
        }
    }
}

/// 固定 API 凭据比对失败（Python `_verify_key`）。
fn verify_key(service: &AuthService, key: Option<&str>, key_type: &str) -> Result<(), ApiError> {
    if service.api_token_matches(key) {
        Ok(())
    } else {
        Err(ApiError::unauthorized(format!("{key_type} 校验不通过")))
    }
}

/// `X-API-KEY` 请求头，其次 `apikey` 查询参数（Python `_get_api_key`）。
fn api_key(parts: &Parts) -> Option<String> {
    header_str(&parts.headers, "x-api-key")
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .or_else(|| query_param(parts, "apikey"))
}

/// `X-API-KEY` 请求头，其次 `token` 查询参数（Python `_get_api_token`）。
fn api_token(parts: &Parts) -> Option<String> {
    header_str(&parts.headers, "x-api-key")
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .or_else(|| query_param(parts, "token"))
}

// ---------------------------------------------------------------------------
// verify_token 及用户依赖
// ---------------------------------------------------------------------------

/// 进程内调用（MCP）在鉴权之后收窄的身份：个人密钥的只读与分类约束。由 [`crate::mcp`] 放进请求扩展，外部请求无法携带；
/// 只会去掉账号原有的权限。
#[derive(Debug, Clone)]
pub(crate) struct NarrowedIdentity {
    /// 是否仍具备超级管理员能力。
    pub is_superuser: bool,
    /// 有效网页权限。
    pub permissions: Map<String, Value>,
}

impl NarrowedIdentity {
    /// 收窄账号记录；请求没有带收窄身份时不变。
    pub fn apply(parts: &Parts, user: &mut UserRecord) {
        if let Some(narrowed) = parts.extensions.get::<Self>() {
            user.is_superuser &= narrowed.is_superuser;
            user.permissions = Some(Value::Object(narrowed.permissions.clone()));
        }
    }
}

/// Python `verify_token`：按 JWT、API Key、API Token 的顺序认证，返回令牌载荷。
///
/// JWT 认证成功后签发或刷新资源令牌 Cookie；固定 API 凭据返回当前超级管理员身份。
#[derive(Debug, Clone)]
pub struct TokenAuth(pub TokenPayload);

#[derive(Clone)]
struct CachedPayload(TokenPayload);

impl<S> FromRequestParts<S> for TokenAuth
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        if let Some(CachedPayload(payload)) = parts.extensions.get::<CachedPayload>() {
            return Ok(Self(payload.clone()));
        }
        let app = AppState::from_ref(state);
        let service = app.auth()?;
        let mut payload = if let Some(token) = bearer_token(&parts.headers) {
            let (payload, user) = service.authenticate_jwt(&token).await?;
            parts.extensions.insert(TokenUser(user));
            let existing = request_cookie(&parts.headers, &service.cookie_name());
            let client = client_info(app.trusted_proxies(), &parts.extensions, &parts.headers);
            if let Some(cookie) = service.resource_cookie(
                existing.as_deref(),
                &payload,
                is_https(&client, &parts.headers),
            ) {
                push_response_header(parts, "set-cookie", cookie);
            }
            payload
        } else if let Some(key) = api_key(parts) {
            verify_key(&service, Some(&key), "apikey")?;
            service.superuser_payload().await?
        } else if let Some(token) = api_token(parts) {
            verify_key(&service, Some(&token), "token")?;
            service.superuser_payload().await?
        } else {
            return Err(ApiError::unauthorized("Not authenticated"));
        };
        if let Some(narrowed) = parts.extensions.get::<NarrowedIdentity>()
            && !narrowed.is_superuser
        {
            payload.super_user = Some(false);
        }
        parts.extensions.insert(CachedPayload(payload.clone()));
        Ok(Self(payload))
    }
}

/// 核对令牌时读到的账号记录。
#[derive(Clone)]
struct TokenUser(UserRecord);

/// Python `get_current_user`：令牌对应的用户记录（不检查启用状态，不含头像）。
#[derive(Debug, Clone)]
pub struct CurrentUser(pub UserRecord);

#[derive(Clone)]
struct CachedUser(UserRecord);

impl<S> FromRequestParts<S> for CurrentUser
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        if let Some(CachedUser(user)) = parts.extensions.get::<CachedUser>() {
            return Ok(Self(user.clone()));
        }
        let TokenAuth(payload) = TokenAuth::from_request_parts(parts, state).await?;
        let service = auth_service(state)?;
        let checked = parts
            .extensions
            .get::<TokenUser>()
            .map(|user| user.0.clone());
        let user = match (checked, payload.sub) {
            (Some(user), _) => Some(user),
            (None, Some(sub)) => store::session_user(service.pool(), sub).await?,
            (None, None) => None,
        };
        let mut user = user.ok_or_else(|| ApiError::unauthorized("用户不存在"))?;
        NarrowedIdentity::apply(parts, &mut user);
        parts.extensions.insert(CachedUser(user.clone()));
        Ok(Self(user))
    }
}

/// Python `get_current_active_user`：未启用时 401。
#[derive(Debug, Clone)]
pub struct CurrentActiveUser(pub UserRecord);

impl<S> FromRequestParts<S> for CurrentActiveUser
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let CurrentUser(user) = CurrentUser::from_request_parts(parts, state).await?;
        if !user.is_active {
            return Err(ApiError::unauthorized("用户未激活"));
        }
        Ok(Self(user))
    }
}

/// Python `get_current_active_superuser`：非超级管理员 403。
#[derive(Debug, Clone)]
pub struct CurrentActiveSuperuser(pub UserRecord);

impl<S> FromRequestParts<S> for CurrentActiveSuperuser
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let CurrentActiveUser(user) = CurrentActiveUser::from_request_parts(parts, state).await?;
        if !user.is_superuser {
            return Err(ApiError::forbidden("用户权限不足"));
        }
        Ok(Self(user))
    }
}

/// Python `get_current_active_manage_user`：超级管理员或 `permissions.manage` 为真值。
#[derive(Debug, Clone)]
pub struct CurrentActiveManageUser(pub UserRecord);

impl<S> FromRequestParts<S> for CurrentActiveManageUser
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let CurrentActiveUser(user) = CurrentActiveUser::from_request_parts(parts, state).await?;
        let manage = user
            .permissions
            .as_ref()
            .and_then(|p| p.get("manage"))
            .is_some_and(mp_auth::lax::py_truthy);
        if !user.is_superuser && !manage {
            return Err(ApiError::forbidden("用户权限不足"));
        }
        Ok(Self(user))
    }
}

/// Python `get_current_download_viewer`：管理员、下载管理权限，或具备搜索/订阅权限的用户。
#[derive(Debug, Clone)]
pub struct CurrentDownloadViewer(pub UserRecord);

impl<S> FromRequestParts<S> for CurrentDownloadViewer
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let CurrentActiveUser(user) = CurrentActiveUser::from_request_parts(parts, state).await?;
        let perms = user.permissions.as_ref();
        let allowed = user.is_superuser
            || has_web_permission(false, perms, "manage", Some("manage.downloading"))
            || has_web_permission(false, perms, "search", Some("search.resource"))
            || has_web_permission(false, perms, "subscribe", None);
        if !allowed {
            return Err(ApiError::forbidden("用户权限不足"));
        }
        Ok(Self(user))
    }
}

/// Python `verify_resource_token`：校验 Cookie 中的资源令牌（图片等静态资源接口）。
#[derive(Debug, Clone)]
pub struct ResourceToken(pub TokenPayload);

impl<S> FromRequestParts<S> for ResourceToken
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let service = auth_service(state)?;
        let cookie =
            request_cookie(&parts.headers, &service.cookie_name()).filter(|c| !c.is_empty());
        Ok(Self(
            service.verify_resource_token(cookie.as_deref()).await?,
        ))
    }
}

/// Python `verify_apitoken`：`X-API-KEY` 请求头或 `token` 查询参数，返回通过校验的凭据。
#[derive(Debug, Clone)]
pub struct ApiTokenAuth(pub String);

impl<S> FromRequestParts<S> for ApiTokenAuth
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let service = auth_service(state)?;
        let token = api_token(parts);
        verify_key(&service, token.as_deref(), "token")?;
        service.superuser_payload().await?;
        Ok(Self(token.unwrap_or_default()))
    }
}

/// Python `verify_apikey`：`X-API-KEY` 请求头或 `apikey` 查询参数，返回通过校验的凭据。
#[derive(Debug, Clone)]
pub struct ApiKeyAuth(pub String);

impl<S> FromRequestParts<S> for ApiKeyAuth
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let service = auth_service(state)?;
        let key = api_key(parts);
        verify_api_key_value(&service, key.as_deref()).await?;
        Ok(Self(key.unwrap_or_default()))
    }
}

async fn verify_api_key_value(service: &AuthService, key: Option<&str>) -> Result<(), ApiError> {
    verify_key(service, key, "apikey")?;
    service.superuser_payload().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// MCP
// ---------------------------------------------------------------------------

/// MCP 认证模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpMode {
    /// 全局 `API_TOKEN` 集成（管理员）。
    AdminIntegration,
    /// 个人 MCP 密钥。
    UserKey,
}

/// MCP 调用主体（Python `McpAccessPrincipal`）。
#[derive(Debug, Clone)]
pub struct McpPrincipal {
    /// 认证模式。
    pub mode: McpMode,
    /// 个人密钥对应的用户。
    pub user: Option<UserRecord>,
    /// 个人密钥 UUID。
    pub key_id: Option<String>,
    /// 是否只读。
    pub read_only: bool,
    /// 权限分类子集。
    pub scopes: Option<Vec<String>>,
    /// 业务操作白名单。
    pub operations: Option<Vec<String>>,
}

impl McpPrincipal {
    fn admin() -> Self {
        Self {
            mode: McpMode::AdminIntegration,
            user: None,
            key_id: None,
            read_only: false,
            scopes: None,
            operations: None,
        }
    }

    fn effective(&self) -> Option<(bool, Map<String, Value>)> {
        let user = self.user.as_ref()?;
        Some(mcpkey::effective_mcp_permissions(
            user.is_superuser,
            user.permissions.as_ref(),
            self.read_only,
            self.scopes.as_deref(),
        ))
    }

    /// 结合密钥约束后是否仍具备管理员能力。
    #[must_use]
    pub fn is_admin(&self) -> bool {
        match self.mode {
            McpMode::AdminIntegration => true,
            McpMode::UserKey => self.effective().is_some_and(|(admin, _)| admin),
        }
    }

    /// 有效网页权限。
    #[must_use]
    pub fn effective_permissions(&self) -> Map<String, Value> {
        self.effective().map(|(_, p)| p).unwrap_or_default()
    }
}

/// 给个人密钥相关的错误附上禁止缓存的响应头。
pub(crate) fn with_cache_headers(mut error: ApiError) -> ApiError {
    for (name, value) in MCP_KEY_CACHE_HEADERS {
        if let Ok(name) = HeaderName::from_bytes(name.to_ascii_lowercase().as_bytes()) {
            error.headers.push((name, value.to_owned()));
        }
    }
    error
}

fn mcp_unauthorized(message: impl Into<String>) -> ApiError {
    with_cache_headers(ApiError::new(StatusCode::UNAUTHORIZED, message))
        .with_header("www-authenticate", "Bearer")
}

/// Python `verify_mcp_access`：校验 `Origin` 后按 `X-API-KEY`、`Authorization: Bearer`、
/// `?apikey=` 的顺序认证；个人密钥不能放在查询参数里，网页 JWT 不能访问 MCP。
#[derive(Debug, Clone)]
pub struct McpAccess(pub McpPrincipal);

impl<S> FromRequestParts<S> for McpAccess
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        for (name, value) in MCP_KEY_CACHE_HEADERS {
            if let Some(slot) = parts.extensions.get::<ResponseHeaderSlot>()
                && let Ok(name) = HeaderName::from_bytes(name.to_ascii_lowercase().as_bytes())
            {
                slot.push(name, value);
            }
        }
        let app = AppState::from_ref(state);
        let service = app.auth()?;
        let client = client_info(app.trusted_proxies(), &parts.extensions, &parts.headers);
        let headers = &parts.headers;
        let netloc = header_str(headers, "host").unwrap_or("");
        let origin = RequestOrigin {
            origin: header_str(headers, "origin"),
            forwarded_proto: header_str(headers, "x-forwarded-proto"),
            forwarded_host: header_str(headers, "x-forwarded-host"),
            host: header_str(headers, "host"),
            url_scheme: &client.scheme,
            url_netloc: netloc,
        };
        let app_domain = service.settings().app_domain.clone();
        if !mcpkey::validate_mcp_origin(&origin, &app_domain) {
            return Err(with_cache_headers(ApiError::forbidden(
                "MCP 请求来源不受信任",
            )));
        }
        if let Some(key) = header_str(headers, "x-api-key").filter(|k| !k.is_empty()) {
            if mcpkey::is_personal_mcp_key(Some(key)) {
                return personal_key(&service, key).await.map(Self);
            }
            verify_api_key_value(&service, Some(key)).await?;
            return Ok(Self(McpPrincipal::admin()));
        }
        if let Some(token) = bearer_token(headers) {
            if mcpkey::is_personal_mcp_key(Some(&token)) {
                return personal_key(&service, &token).await.map(Self);
            }
            return Err(mcp_unauthorized(
                "MCP 入口仅接受全局 API 密钥或个人 MCP API 密钥",
            ));
        }
        if let Some(key) = query_param(parts, "apikey") {
            if mcpkey::is_personal_mcp_key(Some(&key)) {
                return Err(mcp_unauthorized(
                    "个人 MCP API 密钥仅支持通过请求头传递，不能放入 URL 查询参数",
                ));
            }
            verify_api_key_value(&service, Some(&key)).await?;
            return Ok(Self(McpPrincipal::admin()));
        }
        verify_api_key_value(&service, None).await?;
        Ok(Self(McpPrincipal::admin()))
    }
}

async fn personal_key(service: &AuthService, token: &str) -> Result<McpPrincipal, ApiError> {
    let grant = match service.authenticate_mcp_key(token).await {
        Ok(grant) => grant,
        Err(McpKeyAuthError::Key(error)) => return Err(mcp_unauthorized(error.to_string())),
        Err(McpKeyAuthError::Db(error)) => return Err(ApiError::internal(&error)),
    };
    if let Some(retry_after) = service.mcp_limiter().check(&grant.record.key_id) {
        return Err(with_cache_headers(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "个人 MCP API 密钥请求过于频繁，请稍后重试",
        ))
        .with_header("retry-after", retry_after.to_string()));
    }
    Ok(McpPrincipal {
        mode: McpMode::UserKey,
        scopes: mcpkey::split_scopes(grant.record.scopes.as_deref()),
        operations: mcpkey::stored_operations(grant.record.operations.as_deref()),
        key_id: Some(grant.record.key_id),
        read_only: grant.record.read_only,
        user: Some(grant.user),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_scheme_matches_fixture() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../contracts/auth/web.json")).unwrap();
        for case in fixture["authorization_scheme"].as_array().unwrap() {
            let header = case["header"].as_str().unwrap();
            let (scheme, param) = authorization_scheme_param(Some(header));
            assert_eq!(
                serde_json::json!([scheme, param]),
                case["result"],
                "header={header:?}"
            );
        }
    }

    #[test]
    fn cookie_parsing_follows_starlette() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "cookie",
            "a=1; MoviePilot=\"x\\\"y\"; MoviePilot=last; b"
                .parse()
                .unwrap(),
        );
        assert_eq!(
            request_cookie(&headers, "MoviePilot").as_deref(),
            Some("last")
        );
        assert_eq!(request_cookie(&headers, "a").as_deref(), Some("1"));
        assert_eq!(unquote_cookie("\"x\\\"y\""), "x\"y");
        assert_eq!(unquote_cookie("\"\\101b\""), "Ab");
        assert_eq!(request_cookie(&headers, "missing"), None);
    }
}
