//! 认证服务：把令牌、密码、OTP、通行密钥、限流与数据库查询组合成接口层直接调用的操作。
//!
//! 对应 Python `AuthService`（`app/application/security/auth.py`）、`UserChain.user_authenticate`
//! （仅密码 + OTP）、`set_or_refresh_resource_token_cookie`、`verify_token` 的 API 密钥分支、
//! 首次初始化（`login.py` 与启动时的 `_backfill_superuser_setting`）和个人 MCP 密钥认证。

use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard};

use mp_config::{PyValue, Settings};
use mp_db::PgPool;
use serde_json::{Map, Value, json};

use crate::mcpkey::{self, McpKeyError, McpKeyRateLimiter};
use crate::password;
use crate::permissions;
use crate::store::{self, CreateUserError, McpKeyRecord, NewUser, UserRecord};
use crate::throttle::LoginThrottle;
use crate::token::{self, Purpose, TokenClaims, TokenConfig, TokenPayload};
use crate::webauthn::{ChallengeStore, RelyingParty};
use crate::{lax, otp};

/// 密码登录失败的统一提示（Python `PASSWORD_INVALID_CREDENTIALS_MESSAGE`）。
pub const PASSWORD_INVALID_CREDENTIALS_MESSAGE: &str = "用户名、密码或验证码错误";
/// 首次初始化创建的管理员邮箱。
pub const INITIAL_ADMIN_EMAIL: &str = "admin@movie-pilot.org";

/// 认证或鉴权失败。
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// 401，附 `WWW-Authenticate: Bearer`。
    #[error("{0}")]
    Unauthorized(String),
    /// 403。
    #[error("{0}")]
    Forbidden(String),
    /// 数据库错误（接口层按未知错误处理）。
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// 密码登录失败。
#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    /// 已开启 OTP 但未提供验证码。
    #[error("需要二次验证")]
    MfaRequired,
    /// 用户名、密码或验证码不正确（含用户不存在、已停用、非网页账号）。
    #[error("{PASSWORD_INVALID_CREDENTIALS_MESSAGE}")]
    Invalid,
    /// 排队等待核对密码的请求太多。
    #[error("登录请求过多，请稍后再试")]
    Busy,
    /// 数据库错误。
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// 首次初始化请求（已通过格式校验）。
#[derive(Debug, Clone)]
pub struct InitializationRequest {
    /// 管理员用户名（已去首尾空白）。
    pub username: String,
    /// 密码。
    pub password: String,
    /// API 密钥（已去首尾空白）。
    pub api_key: String,
}

/// 首次初始化失败，附 HTTP 状态码与提示。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct InitializationError {
    /// 状态码（400/409/422）。
    pub status: u16,
    /// 提示。
    pub message: String,
}

impl InitializationError {
    fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

/// 个人 MCP 密钥认证结果（Python `McpKeyGrant`）。
#[derive(Debug, Clone)]
pub struct McpKeyGrant {
    /// 密钥记录（`last_used_at` 已按本次刷新）。
    pub record: McpKeyRecord,
    /// 所属用户。
    pub user: UserRecord,
}

/// 站点认证等级的来源（Python `SitesHelper().auth_level`，由闭源站点资源包提供）。
pub type AuthLevelProvider = Arc<dyn Fn() -> i64 + Send + Sync>;

/// 认证服务。
pub struct AuthService {
    pool: PgPool,
    settings: Arc<RwLock<Settings>>,
    throttle: Arc<LoginThrottle>,
    challenges: ChallengeStore,
    mcp_limiter: McpKeyRateLimiter,
    superuser_binding: Mutex<Option<(String, i64)>>,
    auth_level: AuthLevelProvider,
    initialization: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for AuthService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthService").finish_non_exhaustive()
    }
}

/// 同时核对密码的上限。bcrypt 每次要占满一个核约 0.2 秒，不限制的话一批登录请求就能拖住整个服务。
static PASSWORD_CHECKS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// 正在核对与排队等待的总数上限，再多就直接拒绝。
static PASSWORD_QUEUE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);

/// 在阻塞线程核对密码；`hashed` 为空时用假哈希走完同样的计算，结果恒为假。排队的太多时为 `None`。
async fn check_password(password: &str, hashed: Option<String>) -> Option<bool> {
    static ABSENT: OnceLock<String> = OnceLock::new();
    let _place = PASSWORD_QUEUE.try_acquire().ok()?;
    let password = password.to_owned();
    let _permit = PASSWORD_CHECKS.acquire().await;
    let checked = tokio::task::spawn_blocking(move || {
        if let Some(hashed) = hashed {
            return password::verify_password(&password, &hashed);
        }
        let absent = ABSENT.get_or_init(|| password::get_password_hash("-").unwrap_or_default());
        let _ = password::verify_password(&password, absent);
        false
    })
    .await;
    Some(checked.unwrap_or(false))
}

impl AuthService {
    /// 构造服务；站点认证等级默认为 1（未接入站点资源包，见 crate 文档）。
    pub fn new(pool: PgPool, settings: Arc<RwLock<Settings>>) -> Self {
        Self {
            pool,
            settings,
            throttle: Arc::default(),
            challenges: ChallengeStore::default(),
            mcp_limiter: McpKeyRateLimiter::default(),
            superuser_binding: Mutex::new(None),
            auth_level: Arc::new(|| 1),
            initialization: tokio::sync::Mutex::new(()),
        }
    }

    /// 替换站点认证等级来源。
    #[must_use]
    pub fn with_auth_level(mut self, provider: AuthLevelProvider) -> Self {
        self.auth_level = provider;
        self
    }

    /// 数据库连接池。
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// 当前配置（只读）。
    pub fn settings(&self) -> RwLockReadGuard<'_, Settings> {
        self.settings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 共享的配置句柄。
    #[must_use]
    pub fn settings_handle(&self) -> &Arc<RwLock<Settings>> {
        &self.settings
    }

    /// 登录限流器。
    #[must_use]
    pub fn throttle(&self) -> &Arc<LoginThrottle> {
        &self.throttle
    }

    /// 通行密钥挑战缓存。
    #[must_use]
    pub fn challenges(&self) -> &ChallengeStore {
        &self.challenges
    }

    /// 个人 MCP 密钥限流器。
    #[must_use]
    pub fn mcp_limiter(&self) -> &McpKeyRateLimiter {
        &self.mcp_limiter
    }

    /// 站点认证等级。
    #[must_use]
    pub fn auth_level(&self) -> i64 {
        (self.auth_level)()
    }

    /// 令牌配置快照。
    #[must_use]
    pub fn token_config(&self) -> TokenConfig {
        TokenConfig::from_settings(&self.settings())
    }

    /// 依赖方配置；`APP_DOMAIN` 无法解析时返回 Python `ValueError` 的文案。
    pub fn relying_party(&self) -> Result<RelyingParty, String> {
        RelyingParty::from_settings(&self.settings())
    }

    /// 资源令牌 Cookie 名（`PROJECT_NAME`）。
    #[must_use]
    pub fn cookie_name(&self) -> String {
        self.settings().project_name.clone()
    }

    /// `API_TOKEN` 校验（Python `_verify_key`）：未配置或不相等都失败。
    #[must_use]
    pub fn api_token_matches(&self, key: Option<&str>) -> bool {
        let settings = self.settings();
        match (key.filter(|k| !k.is_empty()), settings.api_token.as_deref()) {
            (Some(key), Some(expected)) => key == expected,
            _ => false,
        }
    }

    // -----------------------------------------------------------------------
    // 令牌身份
    // -----------------------------------------------------------------------

    /// 解码认证令牌并校验身份（Python `verify_token` 的 JWT 分支，不含 Cookie 刷新）。
    pub async fn verify_jwt(&self, token: &str) -> Result<TokenPayload, AuthError> {
        Ok(self.authenticate_jwt(token).await?.0)
    }

    /// 同 [`verify_jwt`](Self::verify_jwt)，另带核对身份时读到的账号记录（不含头像），免得再查一遍。
    pub async fn authenticate_jwt(
        &self,
        token: &str,
    ) -> Result<(TokenPayload, UserRecord), AuthError> {
        let payload = token::decode_access_token(
            &self.token_config(),
            Some(token),
            Purpose::Authentication,
            token::unix_now(),
        )
        .map_err(|e| AuthError::Unauthorized(e.to_string()))?;
        let user = self.token_user(&payload).await?;
        Ok((payload, user))
    }

    /// 解码资源令牌并校验身份（Python `verify_resource_token`）。
    pub async fn verify_resource_token(
        &self,
        token: Option<&str>,
    ) -> Result<TokenPayload, AuthError> {
        let payload = token::decode_access_token(
            &self.token_config(),
            token,
            Purpose::Resource,
            token::unix_now(),
        )
        .map_err(|e| AuthError::Unauthorized(e.to_string()))?;
        self.validate_token_identity(&payload).await?;
        Ok(payload)
    }

    /// 令牌身份校验（Python `AuthService.validate_token_identity`）。
    ///
    /// 账号停用、删除、改名、升降权或改密码后，此前签发的认证令牌与资源令牌都不再通过。凭据指纹是本版增加的检查，没有
    /// 指纹的令牌（Python 版签发）一并拒绝，迁移后重新登录一次即可。
    ///
    /// 渠道授权令牌（`agent_authorization_id`）一律拒绝：Python 版也不再签发，渠道成员的权限见 `mp-authorization`。
    pub async fn validate_token_identity(&self, payload: &TokenPayload) -> Result<(), AuthError> {
        self.token_user(payload).await.map(drop)
    }

    async fn token_user(&self, payload: &TokenPayload) -> Result<UserRecord, AuthError> {
        if payload
            .agent_authorization_id
            .as_deref()
            .is_some_and(|id| !id.is_empty())
        {
            return Err(AuthError::Unauthorized("渠道授权服务不可用".to_owned()));
        }
        let denied = || AuthError::Unauthorized("用户不存在或已禁用".to_owned());
        let Some(sub) = payload.sub else {
            return Err(denied());
        };
        let user = store::session_user(&self.pool, sub)
            .await?
            .ok_or_else(denied)?;
        if !user.is_active {
            return Err(denied());
        }
        if !user.is_local() {
            return Err(AuthError::Unauthorized(
                "渠道身份不能使用网页登录凭据".to_owned(),
            ));
        }
        if payload.username.as_deref() != Some(user.name.as_str())
            || payload.super_user != Some(user.is_superuser)
        {
            return Err(AuthError::Unauthorized(
                "令牌身份或权限上下文不匹配".to_owned(),
            ));
        }
        let credential = payload.credential.as_deref().unwrap_or_default();
        if !lax::constant_time_eq(credential.as_bytes(), self.credential(&user).as_bytes()) {
            return Err(AuthError::Unauthorized(
                "登录凭据已变更，请重新登录".to_owned(),
            ));
        }
        Ok(user)
    }

    /// 当前账号的凭据指纹。
    #[must_use]
    pub fn credential(&self, user: &UserRecord) -> String {
        token::credential_fingerprint(
            &self.settings().secret_key,
            user.id,
            &user.notification_identity,
            user.hashed_password.as_deref(),
        )
    }

    /// 网页账号的令牌签发参数（认证令牌；资源令牌改 `purpose` 即可）。
    #[must_use]
    pub fn token_claims(&self, user: &UserRecord, level: i64) -> TokenClaims {
        TokenClaims {
            credential: Some(self.credential(user)),
            ..TokenClaims::new(user.id, &user.name, user.is_superuser, level)
        }
    }

    /// API 密钥对应的超级管理员身份（Python `build_superuser_token_payload`）。
    ///
    /// 配置了 `SUPERUSER` 时取该用户，否则取主键最小的启用超级管理员；首次解析结果按用户名缓存主键。
    pub async fn superuser_payload(&self) -> Result<TokenPayload, AuthError> {
        let configured = self.settings().superuser.trim().to_owned();
        let binding = self
            .superuser_binding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let user = match binding {
            Some((name, id)) if name == configured => store::user_by_id(&self.pool, id).await?,
            _ => {
                let user = if configured.is_empty() {
                    store::active_superuser(&self.pool).await?
                } else {
                    store::user_by_name(&self.pool, &configured).await?
                };
                if let Some(user) = &user {
                    *self
                        .superuser_binding
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some((configured.clone(), user.id));
                }
                user
            }
        };
        match user {
            Some(user) if user.is_active && user.is_superuser => Ok(TokenPayload {
                sub: Some(user.id),
                username: Some(user.name),
                super_user: Some(true),
                level: Some(self.auth_level()),
                purpose: Some("authentication".to_owned()),
                ..TokenPayload::default()
            }),
            _ if configured.is_empty() => Err(AuthError::Unauthorized(
                "未配置 SUPERUSER，且数据库中没有可用超级管理员".to_owned(),
            )),
            _ => Err(AuthError::Unauthorized(
                "SUPERUSER 对应用户不存在、未启用或非超级管理员".to_owned(),
            )),
        }
    }

    /// 资源令牌 Cookie（Python `set_or_refresh_resource_token_cookie`）：现有 Cookie 仍有效、
    /// 剩余有效期不少于三分之一且身份一致时返回 `None`，否则返回新的 `Set-Cookie` 值。
    #[must_use]
    pub fn resource_cookie(
        &self,
        existing: Option<&str>,
        payload: &TokenPayload,
        secure: bool,
    ) -> Option<String> {
        let config = self.token_config();
        let now = token::unix_now();
        if let Some(existing) = existing.filter(|c| !c.is_empty())
            && reusable_resource_token(&config, existing, payload, now)
        {
            return None;
        }
        let claims = TokenClaims {
            userid: payload
                .sub
                .map_or_else(|| "None".to_owned(), |s| s.to_string()),
            username: payload.username.clone().unwrap_or_default(),
            super_user: payload.super_user,
            level: payload.level,
            purpose: Purpose::Resource,
            expires_delta: Some(config.resource_access_token_expire_seconds),
            credential: payload.credential.clone(),
            ..TokenClaims::new(0, "", false, 0)
        };
        let token = token::create_access_token(&config, &claims, now).ok()?;
        Some(resource_cookie_header(&self.cookie_name(), &token, secure))
    }

    // -----------------------------------------------------------------------
    // 登录
    // -----------------------------------------------------------------------

    /// 密码登录（Python `UserChain.user_authenticate` 的密码分支；不支持辅助认证）。
    pub async fn authenticate_password(
        &self,
        username: &str,
        password: &str,
        mfa_code: Option<&str>,
    ) -> Result<UserRecord, LoginError> {
        if username.is_empty() {
            return Err(LoginError::Invalid);
        }
        let user = store::user_by_name(&self.pool, username)
            .await?
            .filter(|user| user.is_local() && user.is_active);
        // 没有这个账号也照样核对一次，免得从响应快慢看出用户名是否存在。
        let hashed = user.as_ref().map(|user| {
            user.hashed_password
                .clone()
                .unwrap_or_else(|| "None".to_owned())
        });
        let matched = check_password(password, hashed).await;
        let matched = matched.ok_or(LoginError::Busy)?;
        let user = user.filter(|_| matched).ok_or(LoginError::Invalid)?;
        if user.is_otp {
            let Some(code) = mfa_code.filter(|c| !c.is_empty()) else {
                return Err(LoginError::MfaRequired);
            };
            if !otp::check(user.otp_secret.as_deref().unwrap_or("None"), code) {
                return Err(LoginError::Invalid);
            }
        }
        Ok(user)
    }

    /// 登录响应 `Token`（字段顺序与 Python 一致），返回 JSON 与本次使用的认证等级。
    pub fn token_response(&self, user: &UserRecord) -> Result<(Value, i64), AuthError> {
        if !user.is_local() {
            return Err(AuthError::Unauthorized("渠道身份不可网页登录".to_owned()));
        }
        let level = self.auth_level();
        let claims = self.token_claims(user, level);
        let access_token =
            token::create_access_token(&self.token_config(), &claims, token::unix_now())
                .map_err(|e| AuthError::Unauthorized(e.to_string()))?;
        let body = json!({
            "access_token": access_token,
            "token_type": "bearer",
            "super_user": user.is_superuser,
            "user_id": user.id,
            "user_name": user.name,
            "avatar": user.avatar,
            "level": level,
            "permissions": Value::Object(permissions::project_token_permissions(user.permissions.as_ref())),
        });
        Ok((body, level))
    }

    /// 登录用户对应的令牌载荷（用于签发资源 Cookie）。
    #[must_use]
    pub fn login_payload(&self, user: &UserRecord, level: i64) -> TokenPayload {
        TokenPayload {
            sub: Some(user.id),
            username: Some(user.name.clone()),
            super_user: Some(user.is_superuser),
            level: Some(level),
            purpose: Some("authentication".to_owned()),
            credential: Some(self.credential(user)),
            ..TokenPayload::default()
        }
    }

    /// 校验当前用户密码（Python `UserService.verify_password`）。
    pub async fn verify_user_password(
        &self,
        user_id: i64,
        password: &str,
    ) -> Result<bool, sqlx::Error> {
        let Some(user) = store::user_by_id(&self.pool, user_id).await? else {
            return Ok(false);
        };
        let hashed = user.hashed_password.filter(|hash| !hash.is_empty());
        match hashed {
            Some(hashed) if user.is_active => {
                let matched = check_password(password, Some(hashed)).await;
                Ok(matched.unwrap_or(false))
            }
            _ => Ok(false),
        }
    }

    // -----------------------------------------------------------------------
    // 首次初始化
    // -----------------------------------------------------------------------

    /// 是否已完成初始化（库里已有用户）与部署固定的超级管理员用户名。
    pub async fn initialization_status(&self) -> Result<(bool, Option<String>), sqlx::Error> {
        let initialized = store::has_users(&self.pool).await?;
        let configured = if initialized {
            None
        } else {
            Some(self.settings().superuser.trim().to_owned()).filter(|s| !s.is_empty())
        };
        Ok((initialized, configured))
    }

    fn update_setting(&self, key: &str, value: &PyValue) -> Result<(), String> {
        let mut settings = self
            .settings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = settings.update_setting(key, value);
        if result.success == Some(false) {
            return Err(if result.message.is_empty() {
                format!("配置项 {key} 更新失败")
            } else {
                result.message
            });
        }
        Ok(())
    }

    /// 完成首次初始化（Python `initialize_instance`）：写 `SUPERUSER`（未固定时）与 `API_TOKEN`
    /// 到 `app.env`，创建超级管理员；失败时回滚已写入的配置。
    pub async fn initialize(
        &self,
        request: &InitializationRequest,
    ) -> Result<(), InitializationError> {
        let _guard = self.initialization.lock().await;
        let internal = |e: &dyn std::fmt::Display| InitializationError::new(400, e.to_string());
        if store::has_users(&self.pool)
            .await
            .map_err(|e| internal(&e))?
        {
            return Err(InitializationError::new(409, "系统已经完成初始化"));
        }
        let (previous_superuser, previous_api_token) = {
            let settings = self.settings();
            (settings.superuser.clone(), settings.api_token.clone())
        };
        let configured = previous_superuser.trim().to_owned();
        if !configured.is_empty() && request.username != configured {
            return Err(InitializationError::new(
                400,
                "SUPERUSER 已由配置文件或环境变量固定，初始化用户名不能修改",
            ));
        }
        let username = if configured.is_empty() {
            request.username.clone()
        } else {
            configured.clone()
        };
        let mut updates: Vec<(&str, PyValue)> = Vec::new();
        if configured.is_empty() {
            updates.push(("SUPERUSER", PyValue::Str(username.clone())));
        }
        updates.push(("API_TOKEN", PyValue::Str(request.api_key.clone())));
        let mut written: Vec<&str> = Vec::new();
        let result: Result<(), InitializationError> = async {
            for (key, value) in updates {
                self.update_setting(key, &value)
                    .map_err(|m| InitializationError::new(400, m))?;
                written.push(key);
            }
            let hashed = password::get_password_hash(&request.password)
                .map_err(|e| InitializationError::new(422, e.to_string()))?;
            store::create_user(
                &self.pool,
                &NewUser {
                    name: &username,
                    email: INITIAL_ADMIN_EMAIL,
                    hashed_password: &hashed,
                    is_superuser: true,
                },
            )
            .await
            .map_err(|e| match e {
                CreateUserError::NameConflict => InitializationError::new(409, "用户名已被使用"),
                CreateUserError::Db(e) => internal(&e),
            })?;
            Ok(())
        }
        .await;
        if let Err(error) = &result {
            // Python 版用户名冲突时不回滚配置（UserNameConflictError 单独处理），其余失败回滚。
            if error.message != "用户名已被使用" {
                for key in written.iter().rev() {
                    let previous = if *key == "SUPERUSER" {
                        PyValue::Str(previous_superuser.clone())
                    } else {
                        previous_api_token
                            .clone()
                            .map_or(PyValue::None, PyValue::Str)
                    };
                    let _ = self.update_setting(key, &previous);
                }
            }
        }
        result
    }

    /// 启动时补全 `SUPERUSER`（Python `_backfill_superuser_setting`）：未配置时用库里的启用超级管理员。
    pub async fn backfill_superuser(&self) -> Result<(), sqlx::Error> {
        if !self.settings().superuser.trim().is_empty() {
            return Ok(());
        }
        let Some(user) = store::active_superuser(&self.pool).await? else {
            return Ok(());
        };
        match self.update_setting("SUPERUSER", &PyValue::Str(user.name.clone())) {
            Ok(()) => tracing::info!("已根据数据库超级管理员自动补全 SUPERUSER：{}", user.name),
            Err(message) => tracing::warn!(
                "检测到数据库超级管理员 {}，但自动补全 SUPERUSER 失败：{message}",
                user.name
            ),
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 个人 MCP 密钥
    // -----------------------------------------------------------------------

    /// 认证个人 MCP 密钥（Python `McpKeyAuthService.authenticate`），返回密钥与用户。
    pub async fn authenticate_mcp_key(&self, token: &str) -> Result<McpKeyGrant, McpKeyAuthError> {
        let key_id = mcpkey::parse_key_id(token).ok_or(McpKeyError::Format)?;
        let now = token::unix_now();
        let digest = mcpkey::secret_digest(token);
        let mut record = store::mcp_key(&self.pool, &key_id)
            .await?
            .filter(|r| lax::constant_time_eq(digest.as_bytes(), r.secret_digest.as_bytes()))
            .ok_or(McpKeyError::Invalid)?;
        if record.expires_at.is_some_and(|at| at <= now) {
            return Err(McpKeyError::Expired.into());
        }
        let user = store::user_by_id(&self.pool, record.user_id)
            .await?
            .filter(|u| {
                u.is_active
                    && mcpkey::is_valid_owner(&record.owner)
                    && u.notification_identity == record.owner
            })
            .ok_or(McpKeyError::Inactive)?;
        if record
            .last_used_at
            .is_none_or(|at| now - at >= mcpkey::MCP_API_KEY_LAST_USED_TOUCH_INTERVAL)
        {
            store::touch_mcp_key(&self.pool, &record.key_id, &record.owner, now).await?;
            record.last_used_at = Some(now);
        }
        Ok(McpKeyGrant { record, user })
    }
}

/// 个人 MCP 密钥认证失败。
#[derive(Debug, thiserror::Error)]
pub enum McpKeyAuthError {
    /// 密钥无效（401）。
    #[error(transparent)]
    Key(#[from] McpKeyError),
    /// 数据库错误。
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// `Set-Cookie` 值（Starlette `set_cookie(httponly=True, samesite="lax", secure=...)`）。
#[must_use]
pub fn resource_cookie_header(name: &str, token: &str, secure: bool) -> String {
    let mut header = format!("{name}={token}; HttpOnly; Path=/; SameSite=lax");
    if secure {
        header.push_str("; Secure");
    }
    header
}

/// 现有资源 Cookie 是否可继续使用。
fn reusable_resource_token(
    config: &TokenConfig,
    existing: &str,
    payload: &TokenPayload,
    now: f64,
) -> bool {
    let Some(claims) = token::verified_claims(existing, &config.resource_secret_key, now) else {
        return false;
    };
    match claims.get("exp") {
        Some(Value::Number(exp)) => {
            let exp = exp.as_f64().unwrap_or(0.0);
            #[allow(clippy::cast_precision_loss)]
            let threshold = config.resource_access_token_expire_seconds as f64 / 3.0;
            if exp != 0.0 && exp - now < threshold {
                return false;
            }
        }
        // Python 对非数字 exp 调 fromtimestamp 会抛异常，同样重新签发。
        Some(value) if lax::py_truthy(value) => return false,
        _ => {}
    }
    let expected: Map<String, Value> = [
        (
            "sub",
            Value::String(
                payload
                    .sub
                    .map_or_else(|| "None".to_owned(), |s| s.to_string()),
            ),
        ),
        ("username", json!(payload.username)),
        ("super_user", json!(payload.super_user)),
        ("level", json!(payload.level)),
        ("purpose", json!("resource")),
        ("credential", json!(payload.credential)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    expected
        .iter()
        .all(|(claim, value)| claims.get(claim).unwrap_or(&Value::Null) == value)
}
