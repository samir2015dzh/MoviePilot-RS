//! 成员的登记、审批、关联与实时权限（Python `ChannelAuthorizationService` 与 `ChannelAuthorizationOper`）。

use std::collections::BTreeSet;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use mp_auth::lax::constant_time_eq;
use mp_auth::store::{UserRecord, uuid4_hex};
use mp_auth::throttle::{LoginThrottle, LoginThrottleKey};
use mp_notify::config::{NOTIFICATIONS_KEY, NotificationConf, parse_notification_configs};
use mp_notify::runtime::NotifyEnv;
use mp_outbox::sha256_hex;
use mp_runtime::clock::Clock;
use mp_subscribe::repository::identity_key;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Map, Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};

use crate::rules::{
    DEFAULT_SCOPES, REVIEW_STATUSES, ROLES, SCOPES, binding_key, channel_name, is_public_operation,
    operation_scope,
};

/// 关联码的有效秒数。
pub const BINDING_SECONDS: f64 = 300.0;

/// 授权操作失败。
#[derive(Debug, thiserror::Error)]
pub enum AuthorizationError {
    /// 没有权限（Python `PermissionError`）。
    #[error("{0}")]
    Denied(String),
    /// 提交内容不合法或与现有数据冲突（Python `ValueError`）。
    #[error("{0}")]
    Invalid(String),
    /// 关联码尝试过于频繁，附需要等待的秒数。
    #[error("关联尝试过于频繁，请 {0} 秒后重试")]
    Throttled(u64),
    /// 数据库错误。
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

type Outcome<T> = Result<T, AuthorizationError>;

fn denied<T>(message: impl Into<String>) -> Outcome<T> {
    Err(AuthorizationError::Denied(message.into()))
}

fn invalid<T>(message: impl Into<String>) -> Outcome<T> {
    Err(AuthorizationError::Invalid(message.into()))
}

/// 渠道成员。
#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    /// 随机且不变的成员编号。
    pub id: String,
    /// 通知实例编号；实例改名后不变。
    pub notification_id: String,
    /// 渠道名称。
    pub channel: String,
    /// 平台提供的完整发送者编号。
    pub sender_id: String,
    /// 昵称，只供核对，不参与认证。
    pub display_name: String,
    /// `pending`、`approved`、`rejected` 或 `disabled`。
    pub status: String,
    /// `member` 或 `admin`。
    pub role: String,
    /// 普通成员的能力。
    pub scopes: Vec<String>,
    /// 业务归属账号。
    pub user_id: i64,
    /// 归属账号的不变身份：账号删除后编号被复用时不继承授权。
    pub user_identity: String,
    /// 已验证关联的网页账号。
    pub linked_user_id: Option<i64>,
    /// 关联账号的当前用户名；账号已删除或被替换时为空。
    pub linked_username: Option<String>,
    /// 首次登记的 Unix 秒。
    pub created_at: f64,
    /// 最近变动的 Unix 秒。
    pub updated_at: f64,
    /// 来源：`request`、`legacy` 或 `manual`。
    pub origin: String,
    /// 最近审批的管理员。
    pub reviewed_by: Option<i64>,
}

/// 管理员提交的审批结果。
#[derive(Debug, Clone)]
pub struct MemberChange {
    /// `approved`、`rejected` 或 `disabled`。
    pub status: String,
    /// `member` 或 `admin`。
    pub role: String,
    /// 普通成员的能力。
    pub scopes: Vec<String>,
}

/// 当前可执行操作的渠道主体。
#[derive(Debug, Clone, PartialEq)]
pub struct Principal {
    /// 成员编号。
    pub member_id: String,
    /// 业务归属账号；`is_superuser` 与 `permissions` 换成成员的有效权限，密码哈希与 OTP 密钥已去掉。
    pub user: UserRecord,
}

impl Principal {
    /// 是否拥有某项能力。
    #[must_use]
    pub fn has_scope(&self, scope: &str) -> bool {
        let permissions = self.user.permissions.as_ref();
        permissions.and_then(|all| all.get(scope)) == Some(&Value::Bool(true))
    }
}

/// 网页账号生成的一次性关联码。
#[derive(Clone)]
pub struct BindingCode {
    /// 原文，只返回一次。
    pub code: String,
    /// 到期的 Unix 秒。
    pub expires_at: f64,
}

impl std::fmt::Debug for BindingCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BindingCode")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

const MEMBER_SELECT: &str = "SELECT m.id, m.notification_id, m.channel, m.sender_id, m.display_name, \
     m.status, m.role, m.scopes::text AS scopes, m.user_id, m.user_identity, m.linked_user_id, \
     u.name AS linked_username, m.created_at, m.updated_at, m.origin, m.reviewed_by \
     FROM channelauthorization m \
     LEFT JOIN \"user\" u ON u.id = m.linked_user_id AND u.notification_identity = m.user_identity";

fn member(row: &PgRow) -> Result<Member, sqlx::Error> {
    let scopes: String = row.try_get("scopes")?;
    let optional = |name: &str| -> Result<Option<i64>, sqlx::Error> {
        Ok(row.try_get::<Option<i32>, _>(name)?.map(i64::from))
    };
    Ok(Member {
        id: row.try_get("id")?,
        notification_id: row.try_get("notification_id")?,
        channel: row.try_get("channel")?,
        sender_id: row.try_get("sender_id")?,
        display_name: row.try_get("display_name")?,
        status: row.try_get("status")?,
        role: row.try_get("role")?,
        scopes: serde_json::from_str(&scopes).map_err(|error| sqlx::Error::Decode(error.into()))?,
        user_id: i64::from(row.try_get::<i32, _>("user_id")?),
        user_identity: row.try_get("user_identity")?,
        linked_user_id: optional("linked_user_id")?,
        linked_username: row.try_get("linked_username")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        origin: row.try_get("origin")?,
        reviewed_by: optional("reviewed_by")?,
    })
}

async fn get(conn: &mut PgConnection, id: &str) -> Result<Option<Member>, sqlx::Error> {
    let sql = sqlx::AssertSqlSafe(format!("{MEMBER_SELECT} WHERE m.id = $1"));
    let row = sqlx::query(sql).bind(id).fetch_optional(conn).await?;
    row.as_ref().map(member).transpose()
}

/// 锁住成员行再读取，用于修改。
async fn get_locked(conn: &mut PgConnection, id: &str) -> Result<Option<Member>, sqlx::Error> {
    let sql = sqlx::AssertSqlSafe(format!("{MEMBER_SELECT} WHERE m.id = $1 FOR UPDATE OF m"));
    let row = sqlx::query(sql).bind(id).fetch_optional(conn).await?;
    row.as_ref().map(member).transpose()
}

async fn find(
    conn: &mut PgConnection,
    notification_id: &str,
    sender_id: &str,
) -> Result<Option<Member>, sqlx::Error> {
    let sql = sqlx::AssertSqlSafe(format!(
        "{MEMBER_SELECT} WHERE m.notification_id = $1 AND m.sender_id = $2"
    ));
    let row = sqlx::query(sql)
        .bind(notification_id)
        .bind(sender_id)
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(member).transpose()
}

/// 有效的通知渠道（`NotificationHelper.get_configs`）：名称与类型非空；重名时取最后一条，位置按首次出现。
#[must_use]
pub fn parse_channels(value: &Value, include_disabled: bool) -> Vec<NotificationConf> {
    let mut channels: Vec<NotificationConf> = Vec::new();
    for conf in parse_notification_configs(value, &NotifyEnv::default()) {
        let filled = |text: &Option<String>| text.as_deref().is_some_and(|text| !text.is_empty());
        if !filled(&conf.name) || !filled(&conf.kind) || !(conf.enabled || include_disabled) {
            continue;
        }
        match channels.iter_mut().find(|known| known.name == conf.name) {
            Some(known) => *known = conf,
            None => channels.push(conf),
        }
    }
    channels
}

/// 成员所在的渠道实例；实例已删除或类型已改变时为 `None`。
#[must_use]
pub fn find_channel<'a>(
    channels: &'a [NotificationConf],
    member: &Member,
) -> Option<&'a NotificationConf> {
    channels
        .iter()
        .find(|conf| conf.id == member.notification_id)
        .filter(|conf| channel_name(conf.kind.as_deref()) == Some(member.channel.as_str()))
}

fn parse_config(text: Option<&str>) -> Value {
    text.and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

/// 按渠道名称与实例名称取启用的实例。
fn locate(value: &Value, channel: &str, source: &str) -> Outcome<NotificationConf> {
    let found = parse_channels(value, false).into_iter().find(|conf| {
        channel_name(conf.kind.as_deref()) == Some(channel) && conf.name.as_deref() == Some(source)
    });
    found.map_or_else(|| denied("通知渠道不存在或已停用"), Ok)
}

/// 渠道授权服务。
pub struct ChannelAuthorization {
    pool: PgPool,
    clock: Arc<dyn Clock>,
    throttle: LoginThrottle,
    binding: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for ChannelAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelAuthorization")
            .finish_non_exhaustive()
    }
}

impl ChannelAuthorization {
    /// 关联码的限次状态随服务实例保存，整个进程应共用一个。
    #[must_use]
    pub fn new(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self {
            pool,
            clock,
            throttle: LoginThrottle::default(),
            binding: tokio::sync::Mutex::new(()),
        }
    }

    /// 替换关联码的限次器（测试注入可控时钟）。
    #[must_use]
    pub fn with_throttle(mut self, throttle: LoginThrottle) -> Self {
        self.throttle = throttle;
        self
    }

    fn now(&self) -> f64 {
        #[allow(clippy::cast_precision_loss)] // 微秒数远小于 2^53
        let micros = self.clock.now().as_microsecond() as f64;
        micros / 1_000_000.0
    }

    async fn config(conn: &mut PgConnection) -> Result<Value, sqlx::Error> {
        let text: Option<Option<String>> =
            sqlx::query_scalar("SELECT value::text FROM systemconfig WHERE key = $1")
                .bind(NOTIFICATIONS_KEY)
                .fetch_optional(conn)
                .await?;
        Ok(parse_config(text.flatten().as_deref()))
    }

    /// 当前的通知渠道。
    pub async fn channels(
        &self,
        include_disabled: bool,
    ) -> Result<Vec<NotificationConf>, sqlx::Error> {
        let value = Self::config(&mut *self.pool.acquire().await?).await?;
        Ok(parse_channels(&value, include_disabled))
    }

    /// 全部成员，新登记的在前。
    pub async fn members(&self) -> Result<Vec<Member>, sqlx::Error> {
        let sql = sqlx::AssertSqlSafe(format!("{MEMBER_SELECT} ORDER BY m.created_at DESC"));
        let rows = sqlx::query(sql).fetch_all(&self.pool).await?;
        rows.iter().map(member).collect()
    }

    /// 查询启用渠道里的发送者，不按昵称或群编号匹配。
    ///
    /// # Errors
    ///
    /// 渠道不存在或已停用，或数据库错误。
    pub async fn find(
        &self,
        channel: &str,
        source: &str,
        sender_id: &str,
    ) -> Outcome<Option<Member>> {
        let mut conn = self.pool.acquire().await?;
        let instance = locate(&Self::config(&mut conn).await?, channel, source)?;
        Ok(find(&mut conn, &instance.id, sender_id).await?)
    }

    /// 会话记忆的归属键：按实例与发送者隔离。
    ///
    /// # Errors
    ///
    /// 渠道不存在或已停用，或数据库错误。
    pub async fn memory_owner(
        &self,
        channel: &str,
        source: &str,
        sender_id: &str,
    ) -> Outcome<String> {
        let mut conn = self.pool.acquire().await?;
        let instance = locate(&Self::config(&mut conn).await?, channel, source)?;
        Ok(format!("channel:{}:{sender_id}", instance.id))
    }

    /// 私聊回执的投递目标：渠道、当前实例名称与发送者编号；渠道停用、删除或改了类型时为 `None`。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn delivery(
        &self,
        member_id: &str,
    ) -> Result<Option<(String, String, String)>, sqlx::Error> {
        let mut conn = self.pool.acquire().await?;
        let Some(member) = get(&mut conn, member_id).await? else {
            return Ok(None);
        };
        let channels = parse_channels(&Self::config(&mut conn).await?, false);
        let source =
            find_channel(&channels, &member).map(|conf| conf.name.clone().unwrap_or_default());
        Ok(source.map(|source| (member.channel, source, member.sender_id)))
    }

    /// 登记申请；已有记录原样返回，不增加记录，也不解除拒绝或停用。
    ///
    /// # Errors
    ///
    /// 没有发送者编号，渠道不存在或已停用，或数据库错误。
    pub async fn request(
        &self,
        channel: &str,
        source: &str,
        sender_id: &str,
        display_name: &str,
    ) -> Outcome<Member> {
        if sender_id.is_empty() {
            return invalid("缺少渠道发送者 ID");
        }
        let mut tx = self.pool.begin().await?;
        // 配置行的锁覆盖查重与新增，并发申请不会留下重复成员或多余账号。
        let text: Option<Option<String>> =
            sqlx::query_scalar("SELECT value::text FROM systemconfig WHERE key = $1 FOR UPDATE")
                .bind(NOTIFICATIONS_KEY)
                .fetch_optional(&mut *tx)
                .await?;
        let conf = locate(&parse_config(text.flatten().as_deref()), channel, source)?;
        if let Some(existing) = find(&mut tx, &conf.id, sender_id).await? {
            return Ok(existing);
        }
        let id = uuid4_hex();
        let identity = uuid4_hex();
        let settings: Map<String, Value> = binding_key(channel)
            .map(|key| (key.to_owned(), json!(sender_id)))
            .into_iter()
            .collect();
        let user_id: i32 = sqlx::query_scalar(
            "INSERT INTO \"user\" (name, account_type, is_active, is_superuser, is_otp, permissions, settings, \
             notification_identity) VALUES ($1, 'channel', TRUE, FALSE, FALSE, '{}', $2::json, $3) RETURNING id",
        )
        .bind(format!("channel_{id}"))
        .bind(Value::Object(settings).to_string())
        .bind(&identity)
        .fetch_one(&mut *tx)
        .await?;
        let display_name = if display_name.is_empty() {
            sender_id
        } else {
            display_name
        };
        sqlx::query(
            "INSERT INTO channelauthorization (id, notification_id, channel, sender_id, display_name, status, role, \
             scopes, user_id, user_identity, created_at, updated_at, origin, aliases) \
             VALUES ($1, $2, $3, $4, $5, 'pending', 'member', $6::json, $7, $8, $9, $9, 'request', '[]')",
        )
        .bind(&id)
        .bind(&conf.id)
        .bind(channel)
        .bind(sender_id)
        .bind(display_name)
        .bind(json!(DEFAULT_SCOPES).to_string())
        .bind(user_id)
        .bind(&identity)
        .bind(self.now())
        .execute(&mut *tx)
        .await?;
        let created = get(&mut tx, &id).await?.ok_or(sqlx::Error::RowNotFound)?;
        tx.commit().await?;
        Ok(created)
    }

    /// 保存审批结果；调用方须已确认操作人是网页登录的系统管理员。
    ///
    /// # Errors
    ///
    /// 状态、角色或能力不在清单里，成员不存在，或数据库错误。
    pub async fn update(
        &self,
        member_id: &str,
        change: &MemberChange,
        reviewer_id: i64,
    ) -> Outcome<Member> {
        if !REVIEW_STATUSES.contains(&change.status.as_str())
            || !ROLES.contains(&change.role.as_str())
        {
            return invalid("授权状态或角色不正确");
        }
        let scopes: BTreeSet<&str> = change.scopes.iter().map(String::as_str).collect();
        let mut tx = self.pool.begin().await?;
        // 官方版另有的能力（如 `agent_chat`）在 Rust 版里不起作用；已经保存在这个成员上的允许原样留着。
        let saved: Option<Value> =
            sqlx::query_scalar("SELECT scopes FROM channelauthorization WHERE id = $1 FOR UPDATE")
                .bind(member_id)
                .fetch_optional(&mut *tx)
                .await?;
        let foreign: BTreeSet<&str> = saved
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|scope| !SCOPES.contains(scope))
            .collect();
        if scopes
            .iter()
            .any(|scope| !SCOPES.contains(scope) && !foreign.contains(scope))
        {
            return invalid("包含未知的授权能力");
        }
        let scopes: BTreeSet<&str> = scopes.union(&foreign).copied().collect();
        let updated = sqlx::query(
            "UPDATE channelauthorization SET status = $2, role = $3, scopes = $4::json, updated_at = $5, \
             reviewed_by = $6 WHERE id = $1",
        )
        .bind(member_id)
        .bind(&change.status)
        .bind(&change.role)
        .bind(json!(scopes).to_string())
        .bind(self.now())
        .bind(i32::try_from(reviewer_id).ok())
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            return invalid("渠道成员不存在");
        }
        let member = get(&mut tx, member_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;
        tx.commit().await?;
        Ok(member)
    }

    /// 成员当前的主体：重新核对渠道、成员与账号，`capability` 为另外要求的能力。
    ///
    /// # Errors
    ///
    /// 成员没有批准、渠道停用、账号停用或能力不足时为 [`AuthorizationError::Denied`]；或数据库错误。
    pub async fn principal(&self, member_id: &str, capability: Option<&str>) -> Outcome<Principal> {
        let mut conn = self.pool.acquire().await?;
        let Some(member) = get(&mut conn, member_id)
            .await?
            .filter(|member| member.status == "approved")
        else {
            return denied("渠道成员尚未授权或已停用，请联系管理员");
        };
        let channels = parse_channels(&Self::config(&mut conn).await?, false);
        if find_channel(&channels, &member).is_none() {
            return denied("通知渠道不存在、已停用或类型已改变");
        }
        drop(conn);
        let owner = mp_auth::store::user_by_id(&self.pool, member.user_id)
            .await?
            .filter(|user| user.is_active && user.notification_identity == member.user_identity);
        let linked = match member.linked_user_id {
            Some(id) => Some(mp_auth::store::user_by_id(&self.pool, id).await?),
            None => None,
        };
        let (Some(mut user), Some(linked)) = (
            owner,
            match linked {
                None => Some(None),
                Some(user) => user.filter(|user| user.is_active).map(Some),
            },
        ) else {
            return denied("渠道成员关联的账号不存在或已停用");
        };
        let admin = member.role == "admin" && linked.as_ref().is_none_or(|user| user.is_superuser);
        let mut scopes: Vec<&str> = if admin {
            SCOPES.to_vec()
        } else {
            SCOPES
                .into_iter()
                .filter(|scope| member.scopes.iter().any(|owned| owned == scope))
                .collect()
        };
        // 关联了普通网页账号的成员不能超出该账号的权限。
        if let Some(linked) = linked.filter(|user| !user.is_superuser) {
            scopes.retain(|scope| {
                let category = match *scope {
                    "schedule" => "subscribe",
                    "download" => "manage",
                    other => other,
                };
                let permissions = linked.permissions.as_ref();
                permissions.and_then(|all| all.get(category)) == Some(&Value::Bool(true))
            });
        }
        if let Some(capability) = capability.filter(|name| !name.is_empty())
            && !admin
            && !scopes.contains(&capability)
        {
            return denied(format!("当前渠道成员未获授权使用此能力：{capability}"));
        }
        let mut permissions: Map<String, Value> = SCOPES
            .iter()
            .map(|scope| ((*scope).to_owned(), json!(scopes.contains(scope))))
            .collect();
        permissions.insert("manage".to_owned(), json!(false));
        user.is_superuser = admin;
        user.permissions = Some(Value::Object(permissions));
        user.hashed_password = None;
        user.otp_secret = None;
        Ok(Principal {
            member_id: member.id,
            user,
        })
    }

    /// 判断成员能否执行某个操作：管理员不限，普通成员只能执行清单内且能力具备的操作。
    ///
    /// # Errors
    ///
    /// 同 [`Self::principal`]，另有操作未授权。
    pub async fn authorize_operation(
        &self,
        member_id: &str,
        operation_id: &str,
    ) -> Outcome<Principal> {
        let principal = self.principal(member_id, None).await?;
        let allowed = principal.user.is_superuser
            || is_public_operation(operation_id)
            || operation_scope(operation_id).is_some_and(|scope| principal.has_scope(scope));
        if allowed {
            Ok(principal)
        } else {
            denied("当前渠道成员没有此操作的授权，请联系管理员调整权限")
        }
    }

    /// 按消息来源取当前主体。
    ///
    /// # Errors
    ///
    /// 发送者没有登记，或同 [`Self::principal`]。
    pub async fn resolve(
        &self,
        channel: &str,
        source: &str,
        sender_id: &str,
        capability: Option<&str>,
    ) -> Outcome<Principal> {
        match self.find(channel, source, sender_id).await? {
            Some(member) => self.principal(&member.id, capability).await,
            None => denied(
                "此操作需要授权，请发送“申请使用”，由管理员批准后重试；已有账号可先完成账号绑定",
            ),
        }
    }

    /// 发送者是否该实例内有效的管理员。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn is_admin(
        &self,
        channel: &str,
        source: &str,
        sender_id: &str,
    ) -> Result<bool, sqlx::Error> {
        match self.resolve(channel, source, sender_id, None).await {
            Ok(principal) => Ok(principal.user.is_superuser),
            Err(AuthorizationError::Db(error)) => Err(error),
            Err(_) => Ok(false),
        }
    }

    /// 为已登录的网页账号生成五分钟有效的关联码，同时作废它之前的码；库里只存摘要。
    ///
    /// # Errors
    ///
    /// 账号不存在、已停用或不是网页账号，或数据库错误。
    ///
    /// # Panics
    ///
    /// 系统随机数源不可用。
    pub async fn create_binding(&self, user_id: i64) -> Outcome<BindingCode> {
        let mut bytes = [0u8; 18];
        SystemRandom::new()
            .fill(&mut bytes)
            .expect("系统随机数不可用");
        let code = URL_SAFE_NO_PAD.encode(bytes);
        let expires_at = self.now() + BINDING_SECONDS;
        let mut tx = self.pool.begin().await?;
        // 锁住账号行：同一账号并发生成时，后完成的一个生效。
        let identity: Option<String> = sqlx::query_scalar(
            "SELECT notification_identity FROM \"user\" \
             WHERE id = $1 AND is_active IS TRUE AND account_type = 'local' FOR UPDATE",
        )
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(identity) = identity else {
            return denied("请先登录有效的 MoviePilot 网页账号");
        };
        sqlx::query("DELETE FROM channelbinding WHERE user_id = $1")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO channelbinding (id, user_id, user_identity, expires_at) VALUES ($1, $2::int8::int4, $3, $4)",
        )
        .bind(sha256_hex(code.as_bytes()))
        .bind(user_id)
        .bind(identity)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(BindingCode { code, expires_at })
    }

    /// 发送者用关联码关联网页账号：没有登记的先登记，不自动批准，也不解除停用。
    ///
    /// 关联码须来自本人私聊；调用方不要把它写进日志或消息历史。
    ///
    /// # Errors
    ///
    /// 渠道不可用、尝试过于频繁、关联码无效、账号失效、已关联其他账号或业务归属冲突；失败时不改变数据，也不消耗有效的
    /// 关联码。
    pub async fn bind(
        &self,
        channel: &str,
        source: &str,
        sender_id: &str,
        display_name: &str,
        code: &str,
    ) -> Outcome<Member> {
        let member = self
            .request(channel, source, sender_id, display_name)
            .await?;
        // 逐个处理，并发提交不能绕过限次。
        let _guard = self.binding.lock().await;
        let key: LoginThrottleKey = (member.notification_id, member.sender_id);
        let wait = self.throttle.retry_after(&key);
        if wait > 0 {
            return Err(AuthorizationError::Throttled(wait));
        }
        let mut tx = self.pool.begin().await?;
        let Some(claim) = claim(&mut tx, &sha256_hex(code.as_bytes()), self.now()).await? else {
            self.throttle.record_failure(&key);
            return invalid("关联码无效、已使用或已过期，请在 MoviePilot 中重新生成");
        };
        let linked = self.link(&mut tx, &member.id, claim).await?;
        tx.commit().await?;
        self.throttle.record_success(&key);
        Ok(linked)
    }

    /// 把成员的业务归属并入 `claim` 的网页账号。
    async fn link(
        &self,
        conn: &mut PgConnection,
        member_id: &str,
        claim: Option<Claim>,
    ) -> Outcome<Member> {
        let member = get_locked(conn, member_id).await?;
        let (Some(member), Some(user)) = (member, claim) else {
            return invalid("关联账号已失效，请重新登录后生成关联码");
        };
        if member
            .linked_user_id
            .is_some_and(|id| id != i64::from(user.id))
        {
            return invalid("此渠道身份已关联其它账号，请先联系管理员核对");
        }
        let previous: Option<(String, String)> = sqlx::query_as(
            "SELECT name, account_type FROM \"user\" WHERE id = $1 AND notification_identity = $2",
        )
        .bind(member.user_id)
        .bind(&member.user_identity)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((name, account_type)) = previous else {
            return invalid("原业务归属已失效，无法关联");
        };
        if account_type == "channel" {
            transfer_ownership(conn, &name, &user.name, &user.identity)
                .await
                .map_err(|error| {
                    let conflict = error.as_database_error().is_some_and(|error| {
                        error.is_unique_violation() || error.is_check_violation()
                    });
                    if conflict {
                        AuthorizationError::Invalid(
                            "账号关联存在业务归属冲突，原数据未修改，请联系管理员核对后重试"
                                .to_owned(),
                        )
                    } else {
                        error.into()
                    }
                })?;
        }
        sqlx::query(
            "UPDATE channelauthorization SET user_id = $2, user_identity = $3, linked_user_id = $2, updated_at = $4 \
             WHERE id = $1",
        )
        .bind(member_id)
        .bind(user.id)
        .bind(&user.identity)
        .bind(self.now())
        .execute(&mut *conn)
        .await?;
        Ok(get(conn, member_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?)
    }
}

/// 关联码证明的网页账号。
struct Claim {
    id: i32,
    name: String,
    identity: String,
}

/// 取走一个有效的关联码：外层 `None` 表示没有这个码，内层 `None` 表示生成它的账号已失效。
async fn claim(
    conn: &mut PgConnection,
    digest: &str,
    now: f64,
) -> Result<Option<Option<Claim>>, sqlx::Error> {
    // 先锁账号再取码，与改密码、停用、删除账号时的加锁次序一致。
    let user: Option<(i32, String, String)> = sqlx::query_as(
        "SELECT id, name, notification_identity FROM \"user\" \
         WHERE id = (SELECT user_id FROM channelbinding WHERE id = $1) \
         AND is_active IS TRUE AND account_type = 'local' FOR SHARE",
    )
    .bind(digest)
    .fetch_optional(&mut *conn)
    .await?;
    let taken: Option<(String, i32, String)> = sqlx::query_as(
        "DELETE FROM channelbinding WHERE id = $1 AND expires_at > $2 RETURNING id, user_id, user_identity",
    )
    .bind(digest)
    .bind(now)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((_, user_id, identity)) =
        taken.filter(|(stored, _, _)| constant_time_eq(stored.as_bytes(), digest.as_bytes()))
    else {
        return Ok(None);
    };
    Ok(Some(
        user.map(|(id, name, identity)| Claim { id, name, identity })
            .filter(|claim| claim.id == user_id && claim.identity == identity),
    ))
}

/// 订阅、订阅历史与下载历史改到新用户名下，订阅的唯一身份随之重算。
async fn transfer_ownership(
    conn: &mut PgConnection,
    previous: &str,
    current: &str,
    identity: &str,
) -> Result<(), sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, type, media_source, media_id, season, episode_group, music_type FROM subscribe \
         WHERE username = $1 ORDER BY id FOR UPDATE",
    )
    .bind(previous)
    .fetch_all(&mut *conn)
    .await?;
    for row in rows {
        let mut values = Map::new();
        values.insert("username".to_owned(), json!(current));
        values.insert("owner_identity".to_owned(), json!(identity));
        for name in [
            "type",
            "media_source",
            "media_id",
            "episode_group",
            "music_type",
        ] {
            values.insert(
                name.to_owned(),
                json!(row.try_get::<Option<String>, _>(name)?),
            );
        }
        values.insert(
            "season".to_owned(),
            json!(row.try_get::<Option<i32>, _>("season")?),
        );
        sqlx::query("UPDATE subscribe SET username = $2, identity_key = $3, owner_identity = $4 WHERE id = $1",
        )
            .bind(row.try_get::<i32, _>("id")?)
            .bind(current)
            .bind(identity_key(&values))
            .bind(identity)
            .execute(&mut *conn)
            .await?;
    }
    for sql in [
        "UPDATE subscribehistory SET username = $2, owner_identity = $3 WHERE username = $1",
        "UPDATE downloadhistory SET username = $2, owner_identity = $3 WHERE username = $1",
    ] {
        sqlx::query(sql)
            .bind(previous)
            .bind(current)
            .bind(identity)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}
