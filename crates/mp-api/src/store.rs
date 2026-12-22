//! 只读接口用到的数据库读取：系统配置（`systemconfig`）、用户配置（`userconfig`）、用户列表与订阅
//! 的规则组引用。
//!
//! Python 版在启动时把 `systemconfig` 整表缓存进内存，之后读缓存；Rust 版每次请求直接读库，读到的
//! 总是库里的最新值（Python 进程外改库后，Python 版要重启才看得到）。

use mp_auth::store::UserRecord;
use serde_json::Value;
use sqlx::{PgPool, Row};

use crate::json::parse_column;

/// 读取一项系统配置（不存在或为 `NULL` 时为 `null`）。
pub async fn system_config(pool: &PgPool, key: &str) -> Result<Value, sqlx::Error> {
    let text: Option<Option<String>> = sqlx::query_scalar(
        "SELECT value::text FROM systemconfig WHERE key = $1 ORDER BY id LIMIT 1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(parse_column(text.flatten().as_deref()))
}

/// 读取一项用户配置（Python `UserConfigOper.get(username, key)`）。
pub async fn user_config(pool: &PgPool, username: &str, key: &str) -> Result<Value, sqlx::Error> {
    let text: Option<Option<String>> = sqlx::query_scalar(
        "SELECT value::text FROM userconfig WHERE username = $1 AND key = $2 ORDER BY id LIMIT 1",
    )
    .bind(username)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(parse_column(text.flatten().as_deref()))
}

/// 网页本地账号总数（Python `UserService.count`）。
pub async fn count_users(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM \"user\" WHERE account_type = 'local'")
        .fetch_one(pool)
        .await
}

/// 网页本地账号列表，按主键排序；`window` 为 `(page, count)` 时按数据库窗口读取。
pub async fn list_users(
    pool: &PgPool,
    window: Option<(i64, i64)>,
) -> Result<Vec<UserRecord>, sqlx::Error> {
    let (offset, limit) = window.map_or((0, None), |(page, count)| {
        ((page - 1).saturating_mul(count), Some(count))
    });
    let ids: Vec<i32> = sqlx::query_scalar(
        "SELECT id FROM \"user\" WHERE account_type = 'local' ORDER BY id OFFSET $1 LIMIT $2",
    )
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let mut users = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(user) = mp_auth::store::user_by_id(pool, i64::from(id)).await? {
            users.push(user);
        }
    }
    Ok(users)
}

/// 订阅对规则组的引用（Python `collect_rule_group_usages` 读取的字段）。
#[derive(Debug, Clone)]
pub struct SubscriptionGroups {
    /// 订阅 ID。
    pub id: i64,
    /// 名称。
    pub name: String,
    /// 季号。
    pub season: Option<i32>,
    /// 媒体类型。
    pub kind: Option<String>,
    /// 订阅用户。
    pub username: Option<String>,
    /// 是否洗版。
    pub best_version: bool,
    /// 过滤规则组（JSON）。
    pub filter_groups: Value,
}

/// 全部订阅的规则组引用，按主键排序。
pub async fn subscription_groups(pool: &PgPool) -> Result<Vec<SubscriptionGroups>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, name, season, type, username, best_version, filter_groups::text AS filter_groups \
         FROM subscribe ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(SubscriptionGroups {
                id: i64::from(row.try_get::<i32, _>("id")?),
                name: row.try_get("name")?,
                season: row.try_get("season")?,
                kind: row.try_get("type")?,
                username: row.try_get("username")?,
                best_version: row
                    .try_get::<Option<i32>, _>("best_version")?
                    .is_some_and(|v| v != 0),
                filter_groups: parse_column(
                    row.try_get::<Option<String>, _>("filter_groups")?
                        .as_deref(),
                ),
            })
        })
        .collect()
}

/// 系统配置的写事务：每个键先取事务级 advisory lock（行还不存在时，并发的首次写入也按先后排队），再锁定配置行。
///
/// 一个事务写多个键时按固定顺序调用 [`Self::lock`]，避免互相等待。
pub struct ConfigTx {
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
}

/// 事务内锁定的一行系统配置。
#[derive(Debug, Clone, PartialEq)]
pub struct LockedConfig {
    /// 该键是否已有记录。
    pub exists: bool,
    /// 当前值（没有记录或为 `NULL` 时为 `null`）。
    pub value: Value,
}

impl ConfigTx {
    /// 开始事务。
    pub async fn begin(pool: &PgPool) -> Result<Self, sqlx::Error> {
        Ok(Self {
            tx: pool.begin().await?,
        })
    }

    /// 锁定一个键并读取当前值，到事务结束才释放。
    pub async fn lock(&mut self, key: &str) -> Result<LockedConfig, sqlx::Error> {
        self.queue(key).await?;
        self.lock_row(key).await
    }

    /// 只排队取得一个键的 advisory lock，不锁行。
    pub async fn queue(&mut self, key: &str) -> Result<(), sqlx::Error> {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('systemconfig:' || $1, 0))")
            .bind(key)
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// 只锁定已有的行（`FOR UPDATE`），供与不取 advisory lock 的写入方按行配合。
    pub async fn lock_row(&mut self, key: &str) -> Result<LockedConfig, sqlx::Error> {
        let row: Option<Option<String>> = sqlx::query_scalar(
            "SELECT value::text FROM systemconfig WHERE key = $1 ORDER BY id LIMIT 1 FOR UPDATE",
        )
        .bind(key)
        .fetch_optional(&mut *self.tx)
        .await?;
        Ok(LockedConfig {
            exists: row.is_some(),
            value: parse_column(row.flatten().as_deref()),
        })
    }

    /// 写入一个已锁定的键；没有记录时插入。
    pub async fn set(&mut self, key: &str, value: &Value) -> Result<(), sqlx::Error> {
        let text = value.to_string();
        // `key` 有唯一索引；其他写入方不取 advisory lock 时，抢先插入的行由冲突子句改写。
        sqlx::query(
            "INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json)) \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        )
        .bind(key)
        .bind(&text)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    /// 事务所在的连接，供同一事务里改写其他表。
    pub fn connection(&mut self) -> &mut sqlx::PgConnection {
        &mut self.tx
    }

    /// 提交。没有提交就丢弃时回滚。
    pub async fn commit(self) -> Result<(), sqlx::Error> {
        self.tx.commit().await
    }
}

/// 删除一项系统配置；没有记录时不做改动。
pub async fn delete_system_config(pool: &PgPool, key: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM systemconfig WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

/// 原子改写一项系统配置（Python `SystemConfigOper.update_atomically`）：事务内锁定配置行，
/// `mutate` 由当前值（不存在为 `null`）算出新值后写回；没有该行时插入。`mutate` 失败时不写入。
pub async fn update_system_config<E>(
    pool: &PgPool,
    key: &str,
    mutate: impl FnOnce(&Value) -> Result<Value, E>,
) -> Result<Result<Value, E>, sqlx::Error> {
    let mut tx = ConfigTx::begin(pool).await?;
    let current = tx.lock(key).await?;
    let value = match mutate(&current.value) {
        Ok(value) => value,
        Err(error) => return Ok(Err(error)),
    };
    tx.set(key, &value).await?;
    tx.commit().await?;
    Ok(Ok(value))
}
