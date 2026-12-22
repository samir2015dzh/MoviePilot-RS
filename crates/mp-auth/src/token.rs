//! JWT 访问令牌：Python `app/application/security/token.py` 的 `create_access_token` /
//! `decode_access_token`，以及 `PyJWT` 2.x（HS256）的签发与校验细节。
//!
//! - 头部固定为 `{"alg":"HS256","typ":"JWT"}`；载荷字段顺序 `exp, iat, sub, username, super_user,
//!   level, purpose`，渠道声明随后。JSON 与 Python `json.dumps` 一样转义非 ASCII 字符，同一时刻
//!   签发的令牌与 Python 版逐字节一致。
//! - `exp`/`iat` 取 `floor(now + 有效期)` 与 `floor(now)`（`PyJWT` 把 `datetime` 转成整数秒）。
//! - 本版签发的令牌另带 `credential` 声明（[`credential_fingerprint`]），校验身份时与当前账号比对，改密码后旧令牌
//!   立即失效；Python 版没有这个声明。
//! - 认证令牌用 `SECRET_KEY`，资源令牌（`purpose = "resource"`）用 `RESOURCE_SECRET_KEY`，
//!   默认有效期分别为 `ACCESS_TOKEN_EXPIRE_MINUTES` 分钟与 `RESOURCE_ACCESS_TOKEN_EXPIRE_SECONDS` 秒。

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::hmac;
use serde::Serialize;
use serde_json::{Map, Value};
use std::fmt::Write as _;

use crate::lax::{self, LaxError};

/// JWT 签名算法（Python `ALGORITHM`）。
pub const ALGORITHM: &str = "HS256";

/// `PyJWT` 默认头部 `{"alg":"HS256","typ":"JWT"}` 的 base64url。
const HEADER_B64: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9";

/// 令牌用途。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Purpose {
    /// 登录认证令牌（`authentication`）。
    Authentication,
    /// 资源访问令牌（`resource`，写在与 `PROJECT_NAME` 同名的 Cookie 里）。
    Resource,
}

impl Purpose {
    /// 声明中的字符串值。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Authentication => "authentication",
            Self::Resource => "resource",
        }
    }
}

/// 令牌签发与校验使用的配置快照（Python `TokenRuntimeConfig`）。
#[derive(Clone)]
pub struct TokenConfig {
    /// 认证令牌密钥 `SECRET_KEY`。
    pub secret_key: String,
    /// 资源令牌密钥 `RESOURCE_SECRET_KEY`。
    pub resource_secret_key: String,
    /// `ACCESS_TOKEN_EXPIRE_MINUTES`。
    pub access_token_expire_minutes: i64,
    /// `RESOURCE_ACCESS_TOKEN_EXPIRE_SECONDS`。
    pub resource_access_token_expire_seconds: i64,
}

impl std::fmt::Debug for TokenConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenConfig")
            .field(
                "access_token_expire_minutes",
                &self.access_token_expire_minutes,
            )
            .field(
                "resource_access_token_expire_seconds",
                &self.resource_access_token_expire_seconds,
            )
            .finish_non_exhaustive()
    }
}

impl TokenConfig {
    /// 从部署配置读取。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            secret_key: settings.secret_key.clone(),
            resource_secret_key: settings.resource_secret_key.clone(),
            access_token_expire_minutes: settings.access_token_expire_minutes,
            resource_access_token_expire_seconds: settings.resource_access_token_expire_seconds,
        }
    }

    fn key(&self, purpose: Purpose) -> &str {
        match purpose {
            Purpose::Authentication => &self.secret_key,
            Purpose::Resource => &self.resource_secret_key,
        }
    }
}

/// 签发参数（Python `create_access_token` 的参数）。
#[derive(Debug, Clone)]
pub struct TokenClaims {
    /// 用户 ID（写入时转成字符串）。
    pub userid: String,
    /// 用户名。
    pub username: String,
    /// 是否超级用户。
    pub super_user: Option<bool>,
    /// 权限等级。
    pub level: Option<i64>,
    /// 用途。
    pub purpose: Purpose,
    /// 自定义有效期（秒）；`None` 按用途取默认值。
    pub expires_delta: Option<i64>,
    /// 宿主 Agent 会话渠道（与 `agent_channel_user` 同时提供且为认证令牌时写入）。
    pub agent_channel: Option<String>,
    /// 宿主 Agent 会话渠道用户。
    pub agent_channel_user: Option<String>,
    /// 统一渠道授权身份；提供时必须同时给出下面三项。
    pub agent_authorization_id: Option<String>,
    /// 受控操作。
    pub agent_operation: Option<String>,
    /// 固定 HTTP 方法。
    pub agent_method: Option<String>,
    /// 固定路径。
    pub agent_path: Option<String>,
    /// 账号凭据指纹；为空时不写入（与 Python 版逐字节一致）。
    pub credential: Option<String>,
}

impl TokenClaims {
    /// 普通网页登录的认证令牌参数。
    #[must_use]
    pub fn new(userid: i64, username: &str, super_user: bool, level: i64) -> Self {
        Self {
            userid: userid.to_string(),
            username: username.to_owned(),
            super_user: Some(super_user),
            level: Some(level),
            purpose: Purpose::Authentication,
            expires_delta: None,
            agent_channel: None,
            agent_channel_user: None,
            agent_authorization_id: None,
            agent_operation: None,
            agent_method: None,
            agent_path: None,
            credential: None,
        }
    }
}

/// 账号凭据指纹：改密码、删除后重建同编号账号都会变化，不泄露密码哈希。
#[must_use]
pub fn credential_fingerprint(
    secret_key: &str,
    user_id: i64,
    identity: &str,
    hashed_password: Option<&str>,
) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret_key.as_bytes());
    let text = serde_json::json!(["credential", user_id, identity, hashed_password]).to_string();
    URL_SAFE_NO_PAD.encode(&hmac::sign(&key, text.as_bytes()).as_ref()[..16])
}

/// 签发失败（参数非法，对应 Python 的 `ValueError`）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CreateTokenError {
    /// 自定义有效期不是正数。
    #[error("过期时间必须为正数")]
    NonPositiveExpiry,
    /// 渠道授权声明不完整或用于资源令牌。
    #[error("渠道凭据必须限定到一次受控 API 操作")]
    IncompleteAgentAuthorization,
}

fn non_empty(value: Option<&String>) -> Option<&str> {
    value.map(String::as_str).filter(|s| !s.is_empty())
}

/// 签发 HS256 令牌；`now` 为 Unix 秒（可带小数）。
pub fn create_access_token(
    config: &TokenConfig,
    claims: &TokenClaims,
    now: f64,
) -> Result<String, CreateTokenError> {
    let delta = match claims.expires_delta {
        Some(seconds) if seconds <= 0 => return Err(CreateTokenError::NonPositiveExpiry),
        Some(seconds) => seconds,
        None => match claims.purpose {
            Purpose::Resource => config.resource_access_token_expire_seconds,
            Purpose::Authentication => config.access_token_expire_minutes.saturating_mul(60),
        },
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    let (exp, iat) = ((now + delta as f64).floor() as i64, now.floor() as i64);

    let mut payload = String::with_capacity(256);
    let _ = write!(payload, "{{\"exp\":{exp},\"iat\":{iat},\"sub\":");
    lax::push_json_str(&mut payload, &claims.userid);
    payload.push_str(",\"username\":");
    lax::push_json_str(&mut payload, &claims.username);
    payload.push_str(",\"super_user\":");
    payload.push_str(match claims.super_user {
        Some(true) => "true",
        Some(false) => "false",
        None => "null",
    });
    payload.push_str(",\"level\":");
    match claims.level {
        Some(level) => payload.push_str(&level.to_string()),
        None => payload.push_str("null"),
    }
    payload.push_str(",\"purpose\":");
    lax::push_json_str(&mut payload, claims.purpose.as_str());
    let authentication = claims.purpose == Purpose::Authentication;
    if authentication
        && let (Some(channel), Some(user)) = (
            non_empty(claims.agent_channel.as_ref()),
            non_empty(claims.agent_channel_user.as_ref()),
        )
    {
        push_field(&mut payload, "agent_channel", channel);
        push_field(&mut payload, "agent_channel_user", user);
    }
    if let Some(authorization_id) = non_empty(claims.agent_authorization_id.as_ref()) {
        let (Some(operation), Some(method), Some(path)) = (
            non_empty(claims.agent_operation.as_ref()),
            non_empty(claims.agent_method.as_ref()),
            non_empty(claims.agent_path.as_ref()),
        ) else {
            return Err(CreateTokenError::IncompleteAgentAuthorization);
        };
        if !authentication {
            return Err(CreateTokenError::IncompleteAgentAuthorization);
        }
        push_field(&mut payload, "agent_authorization_id", authorization_id);
        push_field(&mut payload, "agent_operation", operation);
        push_field(&mut payload, "agent_method", method);
        push_field(&mut payload, "agent_path", path);
    }
    if let Some(credential) = &claims.credential {
        push_field(&mut payload, "credential", credential);
    }
    payload.push('}');

    let signing_input = format!("{HEADER_B64}.{}", URL_SAFE_NO_PAD.encode(payload));
    let key = hmac::Key::new(hmac::HMAC_SHA256, config.key(claims.purpose).as_bytes());
    let signature = hmac::sign(&key, signing_input.as_bytes());
    Ok(format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(signature.as_ref())
    ))
}

fn push_field(out: &mut String, name: &str, value: &str) {
    out.push(',');
    lax::push_json_str(out, name);
    out.push(':');
    lax::push_json_str(out, value);
}

/// 令牌载荷（Python `app.schemas.token.TokenPayload`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TokenPayload {
    /// 用户 ID。
    pub sub: Option<i64>,
    /// 用户名。
    pub username: Option<String>,
    /// 是否超级用户。
    pub super_user: Option<bool>,
    /// 权限等级。
    pub level: Option<i64>,
    /// 用途。
    pub purpose: Option<String>,
    /// 宿主 Agent 渠道。
    pub agent_channel: Option<String>,
    /// 宿主 Agent 渠道用户。
    pub agent_channel_user: Option<String>,
    /// 统一渠道授权身份。
    pub agent_authorization_id: Option<String>,
    /// 受控业务操作。
    pub agent_operation: Option<String>,
    /// 固定 HTTP 方法。
    pub agent_method: Option<String>,
    /// 固定路径。
    pub agent_path: Option<String>,
    /// 账号凭据指纹（Python 版的载荷没有这一项）。
    #[serde(skip)]
    pub credential: Option<String>,
}

impl TokenPayload {
    /// 按 pydantic 宽松规则从声明构造。
    pub fn from_claims(claims: &Map<String, Value>) -> Result<Self, LaxError> {
        Ok(Self {
            sub: lax::optional_int(claims.get("sub"))?,
            username: lax::optional_str(claims.get("username"))?,
            super_user: lax::optional_bool(claims.get("super_user"))?,
            level: lax::optional_int(claims.get("level"))?,
            purpose: lax::optional_str(claims.get("purpose"))?,
            agent_channel: lax::optional_str(claims.get("agent_channel"))?,
            agent_channel_user: lax::optional_str(claims.get("agent_channel_user"))?,
            agent_authorization_id: lax::optional_str(claims.get("agent_authorization_id"))?,
            agent_operation: lax::optional_str(claims.get("agent_operation"))?,
            agent_method: lax::optional_str(claims.get("agent_method"))?,
            agent_path: lax::optional_str(claims.get("agent_path"))?,
            credential: lax::optional_str(claims.get("credential"))?,
        })
    }
}

/// 令牌校验失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    /// 未提供令牌（Python：`"{purpose} token not found"`）。
    #[error("{0} token not found")]
    NotFound(&'static str),
    /// 签名、格式、时间声明或用途不符（Python：`"token校验不通过"`）。
    #[error("token校验不通过")]
    Invalid,
    /// 声明类型不符合 `TokenPayload`。
    ///
    /// Python 版此时把 pydantic 的完整校验信息作为 401 的 detail 返回；Rust 版统一为
    /// `token校验不通过`（[`TokenError::Invalid`] 的文案），错误类型留在这里供测试对照。
    #[error("token校验不通过")]
    Payload(&'static str),
}

/// 解码令牌的头部与声明，并校验签名与 `PyJWT` 默认的时间、`aud`/`sub`/`jti` 声明。
fn decode_claims(token: &str, key: &str, now: f64) -> Option<Map<String, Value>> {
    let mut parts = token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(signature_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let header: Value = serde_json::from_slice(&crate::b64::jwt_decode(header_b64)?).ok()?;
    let header = header.as_object()?;
    if header.get("alg").and_then(Value::as_str) != Some(ALGORITHM) {
        return None;
    }
    let payload_bytes = crate::b64::jwt_decode(payload_b64)?;
    let signature = crate::b64::jwt_decode(signature_b64)?;
    let signing_input = &token[..header_b64.len() + 1 + payload_b64.len()];
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, key.as_bytes());
    hmac::verify(&hmac_key, signing_input.as_bytes(), &signature).ok()?;

    let payload: Value = serde_json::from_slice(&payload_bytes).ok()?;
    let Value::Object(claims) = payload else {
        return None;
    };
    // PyJWT 顺序：iat、nbf、exp、aud、sub、jti；任一失败都是 InvalidTokenError。
    #[allow(clippy::cast_precision_loss)]
    let as_f64 = |v: i64| v as f64;
    if let Some(iat) = claims.get("iat")
        && as_f64(lax::py_int(iat)?) > now
    {
        return None;
    }
    if let Some(nbf) = claims.get("nbf")
        && as_f64(lax::py_int(nbf)?) > now
    {
        return None;
    }
    if let Some(exp) = claims.get("exp")
        && as_f64(lax::py_int(exp)?) <= now
    {
        return None;
    }
    if claims.get("aud").is_some_and(lax::py_truthy) {
        return None;
    }
    for name in ["sub", "jti"] {
        if claims.get(name).is_some_and(|v| !v.is_string()) {
            return None;
        }
    }
    Some(claims)
}

/// 校验令牌签名与用途并返回载荷（Python `decode_access_token`）；`now` 为 Unix 秒。
pub fn decode_access_token(
    config: &TokenConfig,
    token: Option<&str>,
    purpose: Purpose,
    now: f64,
) -> Result<TokenPayload, TokenError> {
    let Some(token) = token.filter(|t| !t.is_empty()) else {
        return Err(TokenError::NotFound(purpose.as_str()));
    };
    let claims = decode_claims(token, config.key(purpose), now).ok_or(TokenError::Invalid)?;
    let payload = TokenPayload::from_claims(&claims).map_err(|e| TokenError::Payload(e.0))?;
    if payload.purpose.as_deref() != Some(purpose.as_str()) {
        return Err(TokenError::Invalid);
    }
    Ok(payload)
}

/// 校验签名、算法与时间声明后返回原始声明（Python 直接调用 `jwt.decode` 的场景，如资源 Cookie 复用判断）。
#[must_use]
pub fn verified_claims(token: &str, key: &str, now: f64) -> Option<Map<String, Value>> {
    decode_claims(token, key, now)
}

/// 不带填充的 base64url 编码。
#[must_use]
pub fn b64url(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

/// 当前 Unix 时间（秒，带小数）。
#[must_use]
pub fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}
