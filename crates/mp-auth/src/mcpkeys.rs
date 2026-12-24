//! 个人 MCP API 密钥的创建、列出与吊销（Python `McpKeyAuthService` 的管理部分、`McpApiKeyOper` 与
//! `SqlAlchemyMcpKeyUnitOfWork`，工单 #95）。格式、摘要与认证见 [`crate::mcpkey`]。
//!
//! 完整密钥只出现在 [`CreatedMcpKey::secret`] 里，事务提交后返回一次；库里只存 SHA-256 摘要与展示前缀。创建与吊销都在
//! 事务里先锁住用户行，并发创建因此依次核对名额，不会超过上限。

use mp_db::PgPool;
use ring::rand::{SecureRandom, SystemRandom};
use sqlx::{PgConnection, Row};

use crate::mcpkey::{
    MCP_API_KEY_PREFIX, is_valid_owner, normalize_operations, normalize_scopes, secret_digest,
    split_scopes, stored_operations,
};
use crate::store::{USER_COLUMNS, UserRecord, user_from_row};

/// 每个用户同时持有的密钥上限。
pub const MCP_API_KEY_LIMIT: i64 = 20;
/// 最长有效天数。
pub const MCP_API_KEY_MAX_LIFETIME_DAYS: i64 = 3650;

const ACCOUNT_INVALID: &str = "个人 MCP API 密钥已失效，请检查账号状态或重新生成";
const KEY_MISSING: &str = "个人 MCP API 密钥不存在";
const USER_MISSING: &str = "目标用户不存在";

/// 管理密钥失败。
#[derive(Debug, thiserror::Error)]
pub enum McpKeyManageError {
    /// 请求内容不符合要求（400）。
    #[error("{0}")]
    Invalid(String),
    /// 账号已停用或身份变化（401）。
    #[error("{ACCOUNT_INVALID}")]
    AccountInvalid,
    /// 用户或密钥不存在（404）。
    #[error("{0}")]
    NotFound(&'static str),
    /// 达到数量上限（409）。
    #[error("个人 MCP API 密钥数量已达上限（最多 {MCP_API_KEY_LIMIT} 把），请先吊销不再使用的密钥")]
    LimitReached,
    /// 数据库错误。
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// 新密钥的约束。
#[derive(Debug, Clone, Default)]
pub struct NewMcpKey {
    /// 备注名称，去首尾空白后 1 至 64 个字符。
    pub name: String,
    /// 有效天数，`None` 为不过期。
    pub expires_in_days: Option<i64>,
    /// 是否只读。
    pub read_only: bool,
    /// 权限分类子集，`None` 或空表示不裁剪。
    pub scopes: Option<Vec<String>>,
    /// 操作白名单，`None` 或空表示不裁剪。
    pub operations: Option<Vec<String>>,
}

/// 一把密钥的元数据，不含明文与摘要。
#[derive(Debug, Clone, PartialEq)]
pub struct McpKeyInfo {
    /// 密钥 UUID。
    pub key_id: String,
    /// 备注名称。
    pub name: String,
    /// 展示前缀。
    pub key_prefix: String,
    /// 是否只读。
    pub read_only: bool,
    /// 权限分类子集。
    pub scopes: Option<Vec<String>>,
    /// 操作白名单。
    pub operations: Option<Vec<String>>,
    /// 创建时间（Unix 秒）。
    pub created_at: f64,
    /// 到期时间（Unix 秒）。
    pub expires_at: Option<f64>,
    /// 最近使用时间（Unix 秒）。
    pub last_used_at: Option<f64>,
}

impl McpKeyInfo {
    /// 在 `now` 时是否已过期。
    #[must_use]
    pub fn is_expired(&self, now: f64) -> bool {
        self.expires_at.is_some_and(|at| at <= now)
    }
}

/// 刚创建的密钥。
#[derive(Clone)]
pub struct CreatedMcpKey {
    /// 元数据。
    pub info: McpKeyInfo,
    /// 完整密钥，只在这里出现一次。
    pub secret: String,
}

impl std::fmt::Debug for CreatedMcpKey {
    /// 不输出密钥。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreatedMcpKey")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("系统随机数不可用");
    bytes
}

fn uuid4() -> String {
    let hex = crate::store::uuid4_hex();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// 取用户，`lock` 时锁住用户行直到事务结束。
async fn user(
    conn: &mut PgConnection,
    id: i64,
    lock: bool,
) -> Result<Option<UserRecord>, sqlx::Error> {
    let Ok(id) = i32::try_from(id) else {
        return Ok(None);
    };
    let suffix = if lock { " FOR UPDATE" } else { "" };
    let sql = format!("SELECT {USER_COLUMNS} FROM \"user\" WHERE id = $1{suffix}");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(user_from_row).transpose()
}

/// 账号须存在、启用且身份没有变化。
fn active(found: Option<UserRecord>, owner: &str) -> Result<UserRecord, McpKeyManageError> {
    found
        .filter(|user| {
            user.is_active && is_valid_owner(owner) && user.notification_identity == owner
        })
        .ok_or(McpKeyManageError::AccountInvalid)
}

/// 管理员操作的目标账号，停用的也可以。
fn target(found: Option<UserRecord>) -> Result<UserRecord, McpKeyManageError> {
    found
        .filter(|user| is_valid_owner(&user.notification_identity))
        .ok_or(McpKeyManageError::NotFound(USER_MISSING))
}

async fn keys_of(
    conn: &mut PgConnection,
    user: &UserRecord,
) -> Result<Vec<McpKeyInfo>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT key_id, name, key_prefix, read_only, scopes, operations, created_at, expires_at, last_used_at \
         FROM mcpapikey WHERE user_id = $1 AND owner = $2 ORDER BY created_at DESC, id DESC",
    )
    .bind(user.id)
    .bind(&user.notification_identity)
    .fetch_all(conn)
    .await?;
    rows.iter()
        .map(|row| {
            let scopes: Option<String> = row.try_get("scopes")?;
            let operations: Option<String> = row.try_get("operations")?;
            Ok(McpKeyInfo {
                key_id: row.try_get("key_id")?,
                name: row.try_get("name")?,
                key_prefix: row.try_get("key_prefix")?,
                read_only: row.try_get("read_only")?,
                scopes: owned(normalize_scopes(split_scopes(scopes.as_deref()).as_deref())),
                operations: stored_operations(operations.as_deref()),
                created_at: row.try_get("created_at")?,
                expires_at: row.try_get("expires_at")?,
                last_used_at: row.try_get("last_used_at")?,
            })
        })
        .collect()
}

fn owned(scopes: Option<Vec<&'static str>>) -> Option<Vec<String>> {
    scopes.map(|scopes| scopes.into_iter().map(str::to_owned).collect())
}

/// 本人的全部密钥，按创建时间倒序。
pub async fn list(
    pool: &PgPool,
    user_id: i64,
    owner: &str,
) -> Result<Vec<McpKeyInfo>, McpKeyManageError> {
    let mut conn = pool.acquire().await?;
    let user = active(user(&mut conn, user_id, false).await?, owner)?;
    Ok(keys_of(&mut conn, &user).await?)
}

/// 管理员查看指定用户的全部密钥。
pub async fn list_for_admin(
    pool: &PgPool,
    user_id: i64,
) -> Result<Vec<McpKeyInfo>, McpKeyManageError> {
    let mut conn = pool.acquire().await?;
    let user = target(user(&mut conn, user_id, false).await?)?;
    Ok(keys_of(&mut conn, &user).await?)
}

/// 为启用的账号签发一把密钥；同时清理该用户已过期与旧身份留下的记录。
pub async fn create(
    pool: &PgPool,
    user_id: i64,
    owner: &str,
    new: &NewMcpKey,
    now: f64,
) -> Result<CreatedMcpKey, McpKeyManageError> {
    let invalid = |message: String| McpKeyManageError::Invalid(message);
    let name = mp_config::py_strip(&new.name);
    if name.is_empty() || name.chars().count() > 64 {
        return Err(invalid("密钥名称长度须在 1 至 64 个字符之间".to_owned()));
    }
    let days = new.expires_in_days;
    if days.is_some_and(|days| !(1..=MCP_API_KEY_MAX_LIFETIME_DAYS).contains(&days)) {
        return Err(invalid(format!(
            "有效天数须在 1 至 {MCP_API_KEY_MAX_LIFETIME_DAYS} 天之间"
        )));
    }
    let operations = normalize_operations(new.operations.as_deref()).map_err(invalid)?;
    let scopes = normalize_scopes(new.scopes.as_deref());
    if scopes.as_ref().is_some_and(Vec::is_empty) {
        return Err(invalid("权限范围不正确".to_owned()));
    }
    let id = uuid4();
    let secret = format!(
        "{MCP_API_KEY_PREFIX}{id}.{}",
        crate::b64::encode(&random::<32>())
    );
    let info = McpKeyInfo {
        name: name.to_owned(),
        key_prefix: format!("{MCP_API_KEY_PREFIX}{}...", &id[..8]),
        read_only: new.read_only,
        scopes: owned(scopes),
        operations,
        created_at: now,
        // 天数不超过 3650，乘积可以精确表示。
        expires_at: days
            .and_then(|days| i32::try_from(days * 86_400).ok())
            .map(|seconds| now + f64::from(seconds)),
        last_used_at: None,
        key_id: id,
    };
    let mut tx = pool.begin().await?;
    active(user(&mut tx, user_id, true).await?, owner)?;
    sqlx::query("DELETE FROM mcpapikey WHERE user_id = $1 AND (owner <> $2 OR expires_at <= $3)")
        .bind(user_id)
        .bind(owner)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mcpapikey WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?;
    if count >= MCP_API_KEY_LIMIT {
        return Err(McpKeyManageError::LimitReached);
    }
    let joined = |items: &Option<Vec<String>>| items.as_ref().map(|items| items.join(","));
    sqlx::query(
        "INSERT INTO mcpapikey (key_id, user_id, owner, name, key_prefix, secret_digest, read_only, scopes, \
         operations, created_at, expires_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(&info.key_id)
    .bind(i32::try_from(user_id).unwrap_or_default())
    .bind(owner)
    .bind(&info.name)
    .bind(&info.key_prefix)
    .bind(secret_digest(&secret))
    .bind(info.read_only)
    .bind(joined(&info.scopes))
    .bind(joined(&info.operations))
    .bind(info.created_at)
    .bind(info.expires_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(CreatedMcpKey { info, secret })
}

async fn delete(
    conn: &mut PgConnection,
    key_id: &str,
    owner: &str,
) -> Result<(), McpKeyManageError> {
    let deleted = sqlx::query("DELETE FROM mcpapikey WHERE key_id = $1 AND owner = $2")
        .bind(key_id)
        .bind(owner)
        .execute(conn)
        .await?
        .rows_affected();
    if deleted == 1 {
        Ok(())
    } else {
        Err(McpKeyManageError::NotFound(KEY_MISSING))
    }
}

/// 吊销本人的一把密钥；不存在与属于他人的回答相同。
pub async fn revoke(
    pool: &PgPool,
    user_id: i64,
    owner: &str,
    key_id: &str,
) -> Result<(), McpKeyManageError> {
    let mut tx = pool.begin().await?;
    active(user(&mut tx, user_id, true).await?, owner)?;
    delete(&mut tx, key_id, owner).await?;
    tx.commit().await?;
    Ok(())
}

/// 管理员吊销指定用户的一把密钥。
pub async fn revoke_for_admin(
    pool: &PgPool,
    user_id: i64,
    key_id: &str,
) -> Result<(), McpKeyManageError> {
    let mut tx = pool.begin().await?;
    let user = target(user(&mut tx, user_id, true).await?)?;
    delete(&mut tx, key_id, &user.notification_identity).await?;
    tx.commit().await?;
    Ok(())
}
