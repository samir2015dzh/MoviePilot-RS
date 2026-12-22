//! 用户与个人配置的写入（Python `UserService`、`SqlAlchemyUserRepository` 与 `UserConfigOper` 的写操作）。
//!
//! 修改与删除在一个事务里先按主键顺序锁住全部启用的超级管理员，再锁目标用户，据此判断会不会失去最后一个可用的超级
//! 管理员；行锁持有到提交，并发的停用、降级与删除依次复核。改名、删除对个人配置、通行密钥与个人 MCP 密钥的影响由外键级联
//! 完成；订阅、下载与整理历史里的用户名保持原样（同 Python）。
//!
//! 凭据或权限变化时另外作废该账号还没有使用的渠道关联码（Python 会等它自然到期）。

use mp_db::PgPool;
use serde_json::Value;
use sqlx::{PgConnection, Row};

use crate::lax::py_truthy;
use crate::store::{USER_COLUMNS, UserRecord, user_from_row, uuid4_hex};

/// 写入用户失败。
#[derive(Debug, thiserror::Error)]
pub enum UserWriteError {
    /// 用户名已被其他账号使用。
    #[error("用户名已被使用")]
    NameConflict,
    /// 会失去最后一个启用的超级管理员。
    #[error("必须保留至少一个启用的超级管理员")]
    LastSuperuser,
    /// 目标是渠道成员的内部账号，只能在渠道授权里管理。
    #[error("渠道身份请在渠道授权中管理")]
    ChannelAccount,
    /// 数据库错误。
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

fn name_conflict(error: sqlx::Error) -> UserWriteError {
    let unique = error
        .as_database_error()
        .is_some_and(sqlx::error::DatabaseError::is_unique_violation);
    if unique {
        UserWriteError::NameConflict
    } else {
        error.into()
    }
}

fn json_text(value: Option<&Value>) -> Option<String> {
    value.map(ToString::to_string)
}

/// 新增网页账号；忽略 `id`、`account_type` 与 `notification_identity`，由数据库与本函数生成。
pub async fn create_user(pool: &PgPool, user: &UserRecord) -> Result<UserRecord, UserWriteError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, is_superuser, avatar, \
         is_otp, otp_secret, permissions, settings, notification_identity) \
         VALUES ($1, 'local', $2, $3, $4, $5, $6, $7, $8, $9::json, $10::json, $11) RETURNING {USER_COLUMNS}"
    )))
    .bind(&user.name)
    .bind(&user.email)
    .bind(&user.hashed_password)
    .bind(user.is_active)
    .bind(user.is_superuser)
    .bind(&user.avatar)
    .bind(user.is_otp)
    .bind(&user.otp_secret)
    .bind(json_text(user.permissions.as_ref()))
    .bind(json_text(user.settings.as_ref()))
    .bind(uuid4_hex())
    .fetch_one(pool)
    .await
    .map_err(name_conflict)?;
    Ok(user_from_row(&row)?)
}

/// 锁住启用的超级管理员与目标用户，返回目标与其他启用超级管理员的数量。
async fn lock(
    conn: &mut PgConnection,
    id: i32,
) -> Result<Option<(UserRecord, usize)>, sqlx::Error> {
    let administrators: Vec<i32> = sqlx::query_scalar(
        "SELECT id FROM \"user\" WHERE is_active IS TRUE AND is_superuser IS TRUE ORDER BY id FOR UPDATE",
    )
    .fetch_all(&mut *conn)
    .await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {USER_COLUMNS} FROM \"user\" WHERE id = $1 FOR UPDATE"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let others = administrators.iter().filter(|other| **other != id).count();
    Ok(Some((user_from_row(&row)?, others)))
}

/// 目标是最后一个启用的超级管理员且变更后不再是时拒绝；渠道内部账号一律拒绝。
fn permit(user: &UserRecord, remains: bool, others: usize) -> Result<(), UserWriteError> {
    if user.is_active && user.is_superuser && !remains && others == 0 {
        return Err(UserWriteError::LastSuperuser);
    }
    if !user.is_local() {
        return Err(UserWriteError::ChannelAccount);
    }
    Ok(())
}

async fn revoke_binding_codes(conn: &mut PgConnection, id: i32) -> Result<(), sqlx::Error> {
    // 预备语句按文本缓存，与 `mp-authorization` 里相同语句的参数类型保持一致。
    sqlx::query("DELETE FROM channelbinding WHERE user_id = $1")
        .bind(i64::from(id))
        .execute(conn)
        .await?;
    Ok(())
}

/// 原子修改一个网页账号：`change` 在行锁内改写当前记录，主键、账号类型、通知身份与 OTP 密钥的改动不生效。
///
/// 用户不存在时返回 `None`。
pub async fn update_user(
    pool: &PgPool,
    user_id: i64,
    change: impl FnOnce(&mut UserRecord),
) -> Result<Option<UserRecord>, UserWriteError> {
    let Ok(id) = i32::try_from(user_id) else {
        return Ok(None);
    };
    let mut tx = pool.begin().await?;
    let Some((current, others)) = lock(&mut tx, id).await? else {
        return Ok(None);
    };
    let mut next = current.clone();
    change(&mut next);
    permit(&current, next.is_active && next.is_superuser, others)?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE \"user\" SET name = $2, email = $3, hashed_password = $4, is_active = $5, is_superuser = $6, \
         avatar = $7, is_otp = $8, permissions = $9::json, settings = $10::json WHERE id = $1 RETURNING {USER_COLUMNS}"
    )))
    .bind(id)
    .bind(&next.name)
    .bind(&next.email)
    .bind(&next.hashed_password)
    .bind(next.is_active)
    .bind(next.is_superuser)
    .bind(&next.avatar)
    .bind(next.is_otp)
    .bind(json_text(next.permissions.as_ref()))
    .bind(json_text(next.settings.as_ref()))
    .fetch_one(&mut *tx)
    .await
    .map_err(name_conflict)?;
    let access = |user: &UserRecord| {
        (
            user.hashed_password.clone(),
            user.is_active,
            user.is_superuser,
        )
    };
    if access(&current) != access(&next) {
        revoke_binding_codes(&mut tx, id).await?;
    }
    let updated = user_from_row(&row)?;
    tx.commit().await?;
    Ok(Some(updated))
}

/// 原子删除一个网页账号；用户不存在时返回 `false`。
pub async fn delete_user(pool: &PgPool, user_id: i64) -> Result<bool, UserWriteError> {
    let Ok(id) = i32::try_from(user_id) else {
        return Ok(false);
    };
    let mut tx = pool.begin().await?;
    let Some((current, others)) = lock(&mut tx, id).await? else {
        return Ok(false);
    };
    permit(&current, false, others)?;
    revoke_binding_codes(&mut tx, id).await?;
    sqlx::query("DELETE FROM \"user\" WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// 写入本人的一项个人配置：已有的键遇到假值时删除，新键不论真假都保存（同 Python）。
///
/// 归属按主键取当前用户名，写入期间用户不会被改名或删除；用户已不存在时返回 `false`。
pub async fn set_user_config(
    pool: &PgPool,
    user_id: i64,
    key: &str,
    value: &Value,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let name: Option<String> =
        sqlx::query_scalar("SELECT name FROM \"user\" WHERE id = $1 FOR KEY SHARE")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(name) = name else { return Ok(false) };
    let deleted = !py_truthy(value)
        && sqlx::query("DELETE FROM userconfig WHERE username = $1 AND key = $2 RETURNING id")
            .bind(&name)
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?
            .map(|row| row.try_get::<i32, _>("id"))
            .transpose()?
            .is_some();
    if !deleted {
        sqlx::query(
            "INSERT INTO userconfig (username, key, value) VALUES ($1, $2, $3::json) \
             ON CONFLICT (username, key) DO UPDATE SET value = EXCLUDED.value",
        )
        .bind(&name)
        .bind(key)
        .bind(value.to_string())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}
