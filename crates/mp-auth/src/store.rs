//! 认证用到的数据库读写（`user`、`passkey`、`mcpapikey` 三张表），语义对应 Python 的
//! `UserOper`/`SqlAlchemyUserRepository`、`PassKeyOper`、`McpApiKeyOper`。
//!
//! JSON 列按文本读写（`::text` / `::json`），避免 json 与 jsonb 的类型差异。
//! `passkey` 的时间列是无时区时间，与 Python `datetime.now()` 一样写本地时间。

use mp_db::PgPool;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::Value;
use sqlx::Row;
use sqlx::postgres::PgRow;

/// 数据库错误。
pub type DbResult<T> = Result<T, sqlx::Error>;

/// 用户记录（Python `UserSnapshot` + 认证字段）。
#[derive(Clone, Default, PartialEq)]
pub struct UserRecord {
    /// 主键。
    pub id: i64,
    /// 用户名。
    pub name: String,
    /// 账号类型（网页用户为 `local`）。
    pub account_type: String,
    /// 邮箱。
    pub email: Option<String>,
    /// bcrypt 哈希。
    pub hashed_password: Option<String>,
    /// 是否启用（`NULL` 视为否）。
    pub is_active: bool,
    /// 是否超级管理员（`NULL` 视为否）。
    pub is_superuser: bool,
    /// 头像。
    pub avatar: Option<String>,
    /// 是否开启 OTP。
    pub is_otp: bool,
    /// OTP 密钥。
    pub otp_secret: Option<String>,
    /// 网页权限（JSON，`NULL` 为 `None`）。
    pub permissions: Option<Value>,
    /// 个人设置（JSON）。
    pub settings: Option<Value>,
    /// 通知身份（个人 MCP 密钥的归属标识）。
    pub notification_identity: String,
}

impl std::fmt::Debug for UserRecord {
    /// 不输出密码哈希、OTP 密钥、头像与个人设置。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserRecord")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("account_type", &self.account_type)
            .field("is_active", &self.is_active)
            .field("is_superuser", &self.is_superuser)
            .field("is_otp", &self.is_otp)
            .finish_non_exhaustive()
    }
}

impl UserRecord {
    /// 是否网页本地账号。
    #[must_use]
    pub fn is_local(&self) -> bool {
        self.account_type == "local"
    }
}

macro_rules! user_columns {
    () => {
        user_columns!("avatar")
    };
    ($avatar:literal) => {
        concat!(
            "id, name, account_type, email, hashed_password, is_active, is_superuser, ",
            $avatar,
            ", is_otp, otp_secret, permissions::text AS permissions, settings::text AS settings, \
     notification_identity"
        )
    };
}

/// `user` 表读取的列，供本 crate 其他模块拼查询。
pub(crate) const USER_COLUMNS: &str = user_columns!();

fn json_column(row: &PgRow, name: &str) -> DbResult<Option<Value>> {
    let text: Option<String> = row.try_get(name)?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()))
}

pub(crate) fn user_from_row(row: &PgRow) -> DbResult<UserRecord> {
    Ok(UserRecord {
        id: i64::from(row.try_get::<i32, _>("id")?),
        name: row.try_get("name")?,
        account_type: row.try_get("account_type")?,
        email: row.try_get("email")?,
        hashed_password: row.try_get("hashed_password")?,
        is_active: row
            .try_get::<Option<bool>, _>("is_active")?
            .unwrap_or(false),
        is_superuser: row
            .try_get::<Option<bool>, _>("is_superuser")?
            .unwrap_or(false),
        avatar: row.try_get("avatar")?,
        is_otp: row.try_get::<Option<bool>, _>("is_otp")?.unwrap_or(false),
        otp_secret: row.try_get("otp_secret")?,
        permissions: json_column(row, "permissions")?,
        settings: json_column(row, "settings")?,
        notification_identity: row.try_get("notification_identity")?,
    })
}

fn to_i32(value: i64) -> Option<i32> {
    i32::try_from(value).ok()
}

/// 按主键取用户。
pub async fn user_by_id(pool: &PgPool, id: i64) -> DbResult<Option<UserRecord>> {
    let Some(id) = to_i32(id) else {
        return Ok(None);
    };
    let row = sqlx::query(concat!(
        "SELECT ",
        user_columns!(),
        " FROM \"user\" WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(user_from_row).transpose()
}

/// 按主键取用户，不取头像（记录的 `avatar` 恒为空）。每个请求都要核对身份，头像可能有 1 MB。
pub async fn session_user(pool: &PgPool, id: i64) -> DbResult<Option<UserRecord>> {
    let Some(id) = to_i32(id) else {
        return Ok(None);
    };
    let row = sqlx::query(concat!(
        "SELECT ",
        user_columns!("NULL::text AS avatar"),
        " FROM \"user\" WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(user_from_row).transpose()
}

/// 用户头像。
pub async fn user_avatar(pool: &PgPool, id: i64) -> DbResult<Option<String>> {
    let avatar: Option<Option<String>> =
        sqlx::query_scalar("SELECT avatar::text FROM \"user\" WHERE id = $1")
            .bind(to_i32(id))
            .fetch_optional(pool)
            .await?;
    Ok(avatar.flatten())
}

/// 按用户名取用户（不限账号类型）。
pub async fn user_by_name(pool: &PgPool, name: &str) -> DbResult<Option<UserRecord>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        user_columns!(),
        " FROM \"user\" WHERE name = $1 ORDER BY id LIMIT 1"
    ))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(user_from_row).transpose()
}

/// 主键最小的启用超级管理员。
pub async fn active_superuser(pool: &PgPool) -> DbResult<Option<UserRecord>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        user_columns!(),
        " FROM \"user\" WHERE is_active IS TRUE AND is_superuser IS TRUE ORDER BY id LIMIT 1"
    ))
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(user_from_row).transpose()
}

/// 是否已有任何用户（首次初始化判断）。
pub async fn has_users(pool: &PgPool) -> DbResult<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM \"user\")")
        .fetch_one(pool)
        .await
}

/// 新建用户的字段。
#[derive(Debug, Clone)]
pub struct NewUser<'a> {
    /// 用户名。
    pub name: &'a str,
    /// 邮箱。
    pub email: &'a str,
    /// bcrypt 哈希。
    pub hashed_password: &'a str,
    /// 是否超级管理员。
    pub is_superuser: bool,
}

/// 创建用户失败。
#[derive(Debug, thiserror::Error)]
pub enum CreateUserError {
    /// 用户名已存在（唯一索引冲突）。
    #[error("用户名已被使用")]
    NameConflict,
    /// 其他数据库错误。
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// Python `uuid4().hex`。
///
/// # Panics
///
/// 系统随机数源不可用时。
#[must_use]
pub fn uuid4_hex() -> String {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("系统随机数不可用");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    crate::lax::hex(&bytes)
}

/// 创建启用的本地用户（权限、设置为空对象，头像为空串，未开启 OTP）。
pub async fn create_user(pool: &PgPool, user: &NewUser<'_>) -> Result<UserRecord, CreateUserError> {
    let result = sqlx::query(concat!(
        "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, is_superuser, \
         avatar, is_otp, otp_secret, permissions, settings, notification_identity) \
         VALUES ($1, 'local', $2, $3, TRUE, $4, '', FALSE, NULL, '{}'::json, '{}'::json, $5) \
         RETURNING ",
        user_columns!()
    ))
    .bind(user.name)
    .bind(user.email)
    .bind(user.hashed_password)
    .bind(user.is_superuser)
    .bind(uuid4_hex())
    .fetch_one(pool)
    .await;
    match result {
        Ok(row) => Ok(user_from_row(&row)?),
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("23505") => {
            Err(CreateUserError::NameConflict)
        }
        Err(e) => Err(e.into()),
    }
}

/// 按用户名更新 OTP 状态（Python `update_otp_by_name`）。
pub async fn update_otp_by_name(
    pool: &PgPool,
    name: &str,
    otp: bool,
    secret: &str,
) -> DbResult<()> {
    sqlx::query("UPDATE \"user\" SET is_otp = $2, otp_secret = $3 WHERE name = $1")
        .bind(name)
        .bind(otp)
        .bind(secret)
        .execute(pool)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// passkey
// ---------------------------------------------------------------------------

/// 通行密钥记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasskeyRecord {
    /// 主键。
    pub id: i64,
    /// 所属用户。
    pub user_id: i64,
    /// 凭证 ID。
    pub credential_id: String,
    /// COSE 公钥（base64url）。
    pub public_key: String,
    /// 签名计数（`NULL` 视为 0）。
    pub sign_count: i64,
    /// 名称。
    pub name: Option<String>,
    /// 认证器型号。
    pub aaguid: Option<String>,
    /// 创建时间（本地时间）。
    pub created_at: Option<String>,
    /// 最后使用时间（本地时间）。
    pub last_used_at: Option<String>,
    /// 传输方式（逗号分隔）。
    pub transports: Option<String>,
}

macro_rules! passkey_columns {
    () => {
        "id, user_id, credential_id, public_key, sign_count, name, aaguid, \
     to_char(created_at, 'YYYY-MM-DD\"T\"HH24:MI:SS.US') AS created_at, \
     to_char(last_used_at, 'YYYY-MM-DD\"T\"HH24:MI:SS.US') AS last_used_at, transports"
    };
}

fn passkey_from_row(row: &PgRow) -> DbResult<PasskeyRecord> {
    Ok(PasskeyRecord {
        id: i64::from(row.try_get::<i32, _>("id")?),
        user_id: i64::from(row.try_get::<i32, _>("user_id")?),
        credential_id: row.try_get("credential_id")?,
        public_key: row.try_get("public_key")?,
        sign_count: i64::from(row.try_get::<Option<i32>, _>("sign_count")?.unwrap_or(0)),
        name: row.try_get("name")?,
        aaguid: row.try_get("aaguid")?,
        created_at: row
            .try_get::<Option<String>, _>("created_at")?
            .map(|t| isoformat(&t)),
        last_used_at: row
            .try_get::<Option<String>, _>("last_used_at")?
            .map(|t| isoformat(&t)),
        transports: row.try_get("transports")?,
    })
}

/// Python `datetime.isoformat()`（无时区）：`to_char(..., 'YYYY-MM-DD"T"HH24:MI:SS.US')` 的结果在微秒为 0
/// 时去掉小数部分。
#[must_use]
pub fn isoformat(value: &str) -> String {
    value.strip_suffix(".000000").unwrap_or(value).to_owned()
}

/// 本地当前时间（Python `datetime.now()`，遵循 `TZ` 与 `/etc/localtime`），微秒精度文本。
fn local_now() -> String {
    jiff::ZonedDateTime::now()
        .strftime("%Y-%m-%d %H:%M:%S%.6f")
        .to_string()
}

/// 用户的启用凭证，按主键排序；官方版 App 的原生凭证（`rp_id` 不为空）不能用于网页登录，这里和下面几个查询都不取。
/// `window` 为 `(page, count)` 时分页。
pub async fn passkeys_by_user(
    pool: &PgPool,
    user_id: i64,
    window: Option<(i64, i64)>,
) -> DbResult<Vec<PasskeyRecord>> {
    let Some(user_id) = to_i32(user_id) else {
        return Ok(Vec::new());
    };
    // 不分页时 OFFSET 0 LIMIT ALL（NULL）。
    let (offset, limit) = match window {
        Some((page, count)) => ((page - 1).saturating_mul(count).max(0), Some(count.max(0))),
        None => (0, None),
    };
    let rows = sqlx::query(concat!(
        "SELECT ",
        passkey_columns!(),
        " FROM passkey WHERE user_id = $1 AND is_active IS TRUE AND rp_id IS NULL ORDER BY id OFFSET $2 LIMIT $3"
    ))
    .bind(user_id)
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.iter().map(passkey_from_row).collect()
}

/// 用户的启用凭证数量。
pub async fn count_passkeys_by_user(pool: &PgPool, user_id: i64) -> DbResult<i64> {
    let Some(user_id) = to_i32(user_id) else {
        return Ok(0);
    };
    sqlx::query_scalar(
        "SELECT count(*) FROM passkey WHERE user_id = $1 AND is_active IS TRUE AND rp_id IS NULL",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
}

/// 表里是否有任何凭证（Python `bool(PassKeyOper().list())`，不区分启用状态）。
pub async fn any_passkey(pool: &PgPool) -> DbResult<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM passkey WHERE rp_id IS NULL)")
        .fetch_one(pool)
        .await
}

/// 按凭证 ID 取启用的凭证。
pub async fn passkey_by_credential_id(
    pool: &PgPool,
    credential_id: &str,
) -> DbResult<Option<PasskeyRecord>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        passkey_columns!(),
        " FROM passkey WHERE credential_id = $1 AND is_active IS TRUE AND rp_id IS NULL ORDER BY id LIMIT 1"
    ))
    .bind(credential_id)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(passkey_from_row).transpose()
}

/// 新凭证字段。
#[derive(Debug, Clone)]
pub struct NewPasskey<'a> {
    /// 所属用户。
    pub user_id: i64,
    /// 凭证 ID。
    pub credential_id: &'a str,
    /// 公钥。
    pub public_key: &'a str,
    /// 初始签名计数。
    pub sign_count: i64,
    /// 名称。
    pub name: &'a str,
    /// 认证器型号。
    pub aaguid: Option<&'a str>,
    /// 传输方式。
    pub transports: Option<&'a str>,
}

/// 保存新凭证（启用，创建时间为本地当前时间）。
pub async fn create_passkey(pool: &PgPool, passkey: &NewPasskey<'_>) -> DbResult<()> {
    sqlx::query(
        "INSERT INTO passkey (user_id, credential_id, public_key, sign_count, name, aaguid, \
         created_at, last_used_at, is_active, transports) \
         VALUES ($1, $2, $3, $4, $5, $6, $7::timestamp, NULL, TRUE, $8)",
    )
    .bind(passkey.user_id)
    .bind(passkey.credential_id)
    .bind(passkey.public_key)
    .bind(passkey.sign_count)
    .bind(passkey.name)
    .bind(passkey.aaguid)
    .bind(local_now())
    .bind(passkey.transports)
    .execute(pool)
    .await?;
    Ok(())
}

/// 仅当签名计数未被并发修改时记录本次认证（Python `compare_and_update_sign_count`）。
pub async fn compare_and_update_sign_count(
    pool: &PgPool,
    passkey_id: i64,
    expected: i64,
    sign_count: i64,
) -> DbResult<bool> {
    if sign_count < expected || (expected > 0 && sign_count == expected) {
        return Ok(false);
    }
    let Some(new_count) = to_i32(sign_count) else {
        return Ok(false);
    };
    // expected 为 0 时历史数据可能是 NULL（Python 版同样视为 0）。
    let result = sqlx::query(
        "UPDATE passkey SET last_used_at = $1::timestamp, sign_count = $2 \
         WHERE id = $3 AND is_active IS TRUE \
         AND (sign_count = $4 OR ($4 = 0 AND sign_count IS NULL))",
    )
    .bind(local_now())
    .bind(new_count)
    .bind(passkey_id)
    .bind(expected)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// 删除属于该用户的凭证。
pub async fn delete_passkey(pool: &PgPool, passkey_id: i64, user_id: i64) -> DbResult<bool> {
    let result = sqlx::query("DELETE FROM passkey WHERE id = $1 AND user_id = $2")
        .bind(passkey_id)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

// ---------------------------------------------------------------------------
// mcpapikey
// ---------------------------------------------------------------------------

/// 个人 MCP 密钥记录（只含校验需要的字段）。
#[derive(Debug, Clone, PartialEq)]
pub struct McpKeyRecord {
    /// 密钥 UUID。
    pub key_id: String,
    /// 所属用户。
    pub user_id: i64,
    /// 归属标识。
    pub owner: String,
    /// 摘要。
    pub secret_digest: String,
    /// 是否只读。
    pub read_only: bool,
    /// 作用域（逗号分隔原文）。
    pub scopes: Option<String>,
    /// 过期时间（Unix 秒）。
    pub expires_at: Option<f64>,
    /// 最后使用时间（Unix 秒）。
    pub last_used_at: Option<f64>,
    /// 操作白名单（原文）。
    pub operations: Option<String>,
}

/// 按密钥 ID 取记录。
pub async fn mcp_key(pool: &PgPool, key_id: &str) -> DbResult<Option<McpKeyRecord>> {
    let row = sqlx::query(
        "SELECT key_id, user_id, owner, secret_digest, read_only, scopes, expires_at, \
         last_used_at, operations FROM mcpapikey WHERE key_id = $1 ORDER BY id LIMIT 1",
    )
    .bind(key_id)
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        Ok(McpKeyRecord {
            key_id: row.try_get("key_id")?,
            user_id: i64::from(row.try_get::<i32, _>("user_id")?),
            owner: row.try_get("owner")?,
            secret_digest: row.try_get("secret_digest")?,
            read_only: row.try_get("read_only")?,
            scopes: row.try_get("scopes")?,
            expires_at: row.try_get("expires_at")?,
            last_used_at: row.try_get("last_used_at")?,
            operations: row.try_get("operations")?,
        })
    })
    .transpose()
}

/// 刷新最后使用时间。
pub async fn touch_mcp_key(pool: &PgPool, key_id: &str, owner: &str, used_at: f64) -> DbResult<()> {
    sqlx::query("UPDATE mcpapikey SET last_used_at = $1 WHERE key_id = $2 AND owner = $3")
        .bind(used_at)
        .bind(key_id)
        .bind(owner)
        .execute(pool)
        .await?;
    Ok(())
}
