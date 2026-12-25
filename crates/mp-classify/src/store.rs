//! 分类策略状态包的持久化（Python `app/db/adapters/classification.py` 的
//! `SystemConfigClassificationPolicyStore`）。
//!
//! 状态包整体存于系统配置 `MediaClassificationPolicy`；发布在一个事务内按固定顺序锁定策略行与
//! `Directories` 行（`FOR UPDATE`），核对 revision、用锁定的目录配置复验稳定引用后整体替换。

use serde_json::Value;
use sqlx::{PgPool, Postgres, Row, Transaction};

use crate::legacy::discard_removed_source_fallbacks;
use crate::model::{PolicyState, ValidationResult, to_value};
use crate::music::{restore_music, without_music};
use crate::reference::validate_directory_references;

/// 策略状态包的系统配置键。
pub const POLICY_KEY: &str = "MediaClassificationPolicy";
/// 目录配置的系统配置键。
pub const DIRECTORIES_KEY: &str = "Directories";
/// 状态包结构无效时的错误文案。
pub const CORRUPT_MESSAGE: &str = "MediaClassificationPolicy 配置结构无效";

/// 持久化错误。
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// 已存状态包结构无效（`ClassificationPolicyStateCorruptError`）。
    #[error("{CORRUPT_MESSAGE}")]
    Corrupt,
    /// revision 冲突。
    #[error("分类策略 revision 冲突：期望 {expected}，当前 {current}")]
    Conflict {
        /// 调用方期望的 revision。
        expected: i64,
        /// 数据库中的 revision。
        current: i64,
    },
    /// 目录稳定引用复验失败。
    #[error("分类策略破坏了目录稳定引用")]
    Reference(ValidationResult),
    /// 数据库错误。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

fn parse_text(text: Option<&str>) -> Value {
    text.and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

/// `_decode`：`null` 视为不存在；官方版策略的音乐部分略去；结构无效为 [`StoreError::Corrupt`]。
pub fn decode(value: &Value) -> Result<Option<PolicyState>, StoreError> {
    if value.is_null() {
        return Ok(None);
    }
    PolicyState::parse(&without_music(&discard_removed_source_fallbacks(value)))
        .map(Some)
        .map_err(|_| StoreError::Corrupt)
}

/// 读取策略配置行：不存在为 `None`，存在时为其值（SQL `NULL` 与 JSON `null` 都是 `null`）。
pub async fn raw_policy(pool: &PgPool) -> Result<Option<Value>, sqlx::Error> {
    let row: Option<Option<String>> = sqlx::query_scalar(
        "SELECT value::text FROM systemconfig WHERE key = $1 ORDER BY id LIMIT 1",
    )
    .bind(POLICY_KEY)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|text| parse_text(text.as_deref())))
}

/// `load`：从数据库读取并解析状态包。
pub async fn load(pool: &PgPool) -> Result<Option<PolicyState>, StoreError> {
    match raw_policy(pool).await? {
        Some(value) => decode(&value),
        None => Ok(None),
    }
}

/// 读取当前目录配置（不存在为 `null`）。
pub async fn directories(pool: &PgPool) -> Result<Value, sqlx::Error> {
    let row: Option<Option<String>> = sqlx::query_scalar(
        "SELECT value::text FROM systemconfig WHERE key = $1 ORDER BY id LIMIT 1",
    )
    .bind(DIRECTORIES_KEY)
    .fetch_optional(pool)
    .await?;
    Ok(parse_text(row.flatten().as_deref()))
}

async fn lock_row(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
) -> Result<Option<(i32, Value)>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, value::text AS value FROM systemconfig WHERE key = $1 ORDER BY id LIMIT 1 FOR UPDATE",
    )
    .bind(key)
    .fetch_optional(&mut **tx)
    .await?;
    row.map(|row| {
        let id: i32 = row.try_get("id")?;
        let text: Option<String> = row.try_get("value")?;
        Ok((id, parse_text(text.as_deref())))
    })
    .transpose()
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| code == "23505")
}

/// `compare_and_set`：事务内锁定策略与目录行，核对 revision、复验目录引用后整体替换状态包。
///
/// # Panics
///
/// `state.active.revision` 不等于 `expected_revision + 1` 时 panic（调用方实现错误）。
pub async fn compare_and_set(
    pool: &PgPool,
    expected_revision: i64,
    state: &PolicyState,
) -> Result<(), StoreError> {
    assert_eq!(
        state.active.revision,
        expected_revision + 1,
        "待发布分类策略 revision 必须等于 expected_revision + 1"
    );
    let mut tx = pool.begin().await?;
    let policy_row = lock_row(&mut tx, POLICY_KEY).await?;
    let directories_row = lock_row(&mut tx, DIRECTORIES_KEY).await?;
    let current = match &policy_row {
        Some((_, value)) => decode(value)?,
        None => None,
    };
    let current_revision = current.map_or(0, |state| state.active.revision);
    if current_revision != expected_revision {
        return Err(StoreError::Conflict {
            expected: expected_revision,
            current: current_revision,
        });
    }
    let mut value = to_value(state);
    if let Some((_, saved)) = &policy_row {
        value = restore_music(&value, saved);
    }
    let serialized = value.to_string();
    let directories = directories_row.map_or(Value::Null, |(_, value)| value);
    let validation = validate_directory_references(&state.active, &directories);
    if !validation.valid {
        return Err(StoreError::Reference(validation));
    }
    let written = match policy_row {
        Some((id, _)) => {
            sqlx::query("UPDATE systemconfig SET value = CAST($2 AS json) WHERE id = $1")
                .bind(id)
                .bind(&serialized)
                .execute(&mut *tx)
                .await
        }
        None => {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
                .bind(POLICY_KEY)
                .bind(&serialized)
                .execute(&mut *tx)
                .await
        }
    };
    match written {
        Ok(_) => {}
        Err(error) if is_unique_violation(&error) => {
            drop(tx);
            let current = load(pool).await?;
            return Err(StoreError::Conflict {
                expected: expected_revision,
                current: current.map_or(0, |state| state.active.revision),
            });
        }
        Err(error) => return Err(error.into()),
    }
    match tx.commit().await {
        Ok(()) => Ok(()),
        Err(error) if is_unique_violation(&error) => {
            let current = load(pool).await?;
            Err(StoreError::Conflict {
                expected: expected_revision,
                current: current.map_or(0, |state| state.active.revision),
            })
        }
        Err(error) => Err(error.into()),
    }
}
