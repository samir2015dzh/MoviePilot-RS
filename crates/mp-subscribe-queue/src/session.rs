//! 分页检查点的读写：所有权由任务租约决定，版本号排除迟到的执行者。

use std::fmt;
use std::sync::Arc;

use jiff::Timestamp;
use mp_runtime::clock::Clock;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row as _};

use crate::error::QueueResult;
use crate::time;

/// 检查点超过该时长没有更新时清理；正常情况下任务结束即删除。
pub const CHECKPOINT_RETENTION_SECONDS: i64 = 14 * 24 * 3600;

/// 一个检查点（Python `SearchSessionSnapshot`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSnapshot {
    /// 所属任务
    pub task_id: String,
    /// 版本号；写入时必须与库中一致
    pub version: i64,
    /// 载荷文本，编解码见 [`crate::checkpoint`]
    pub payload: String,
}

fn snapshot(row: &PgRow) -> Result<SessionSnapshot, sqlx::Error> {
    Ok(SessionSnapshot {
        task_id: row.try_get("task_id")?,
        version: row.try_get::<i32, _>("version")?.into(),
        payload: row.try_get("payload")?,
    })
}

/// 检查点仓储（Python `TransactionalSearchSessionRepository`）。
#[derive(Clone)]
pub struct SessionStore {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for SessionStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionStore").finish_non_exhaustive()
    }
}

impl SessionStore {
    /// 以连接池和时钟创建。
    #[must_use]
    pub fn new(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self { pool, clock }
    }

    /// 锁住任务行并核对租约仍有效；同时返回取得锁之后的时刻。
    ///
    /// 共享锁保持到事务结束：检查之后租约不会换人，旧执行者的写入不可能落在新执行者读取检查点之后。
    async fn lease_held(
        &self,
        conn: &mut PgConnection,
        task_id: &str,
        lease: Option<&str>,
    ) -> QueueResult<(bool, Timestamp)> {
        let row = sqlx::query(
            "SELECT lease_token, lease_expires_at, cancel_requested FROM subscriptionsearchtask \
             WHERE task_id = $1 FOR SHARE",
        )
        .bind(task_id)
        .fetch_optional(&mut *conn)
        .await?;
        let now = self.clock.now();
        let Some(row) = row else {
            return Ok((false, now));
        };
        let token: Option<String> = row.try_get("lease_token")?;
        let expires: Option<String> = row.try_get("lease_expires_at")?;
        let cancelled = row.try_get::<i32, _>("cancel_requested")? != 0;
        let held = lease.is_some()
            && token.as_deref() == lease
            && expires.is_some_and(|expires| expires > time::text(now))
            && !cancelled;
        Ok((held, now))
    }

    /// 读取任务的检查点。
    pub async fn get(&self, task_id: &str) -> QueueResult<Option<SessionSnapshot>> {
        let row =
            sqlx::query("SELECT task_id, version, payload FROM searchsession WHERE task_id = $1")
                .bind(task_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.as_ref().map(snapshot).transpose()?)
    }

    /// 写入初始检查点；没有持有有效租约时为 `None`。
    ///
    /// 已有同任务的检查点时递增版本并改写内容，失去租约的旧执行者手里的快照随之失效。
    /// 顺带清理其他任务超过保留期的检查点。
    pub async fn create(
        &self,
        task_id: &str,
        payload: &str,
        lease: Option<&str>,
    ) -> QueueResult<Option<SessionSnapshot>> {
        let mut tx = self.pool.begin().await?;
        let (held, now) = self.lease_held(&mut tx, task_id, lease).await?;
        let stale = time::after(now, -CHECKPOINT_RETENTION_SECONDS);
        let mut created = None;
        if held {
            // 自己的旧检查点已过保留期时视为不存在，版本从零开始。
            sqlx::query("DELETE FROM searchsession WHERE task_id = $1 AND updated_at < $2")
                .bind(task_id)
                .bind(&stale)
                .execute(&mut *tx)
                .await?;
            let row = sqlx::query(
                "INSERT INTO searchsession AS s (task_id, version, payload, updated_at) \
                 VALUES ($1, 0, $2, $3) ON CONFLICT (task_id) DO UPDATE SET \
                 payload = EXCLUDED.payload, version = s.version + 1, updated_at = EXCLUDED.updated_at \
                 RETURNING s.task_id, s.version, s.payload",
            )
            .bind(task_id)
            .bind(payload)
            .bind(time::text(now))
            .fetch_one(&mut *tx)
            .await?;
            created = Some(snapshot(&row)?);
        }
        // 放在最后并跳过被锁的行：两个任务互相清理对方的检查点时不会相互等待。
        sqlx::query(
            "DELETE FROM searchsession WHERE id IN (SELECT id FROM searchsession WHERE updated_at < $1 \
             FOR UPDATE SKIP LOCKED)",
        )
        .bind(&stale)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(created)
    }

    /// 以新载荷推进检查点；租约失效或版本已变时为 `None`，不写入。
    pub async fn save(
        &self,
        current: &SessionSnapshot,
        payload: &str,
        lease: Option<&str>,
    ) -> QueueResult<Option<SessionSnapshot>> {
        let mut tx = self.pool.begin().await?;
        let (held, now) = self.lease_held(&mut tx, &current.task_id, lease).await?;
        if !held {
            return Ok(None);
        }
        let row = sqlx::query(
            "UPDATE searchsession SET payload = $3, version = version + 1, updated_at = $4 \
             WHERE task_id = $1 AND version = $2 RETURNING task_id, version, payload",
        )
        .bind(&current.task_id)
        .bind(current.version)
        .bind(payload)
        .bind(time::text(now))
        .fetch_optional(&mut *tx)
        .await?;
        let saved = row.as_ref().map(snapshot).transpose()?;
        tx.commit().await?;
        Ok(saved)
    }

    /// 本轮搜索结束后删除检查点；租约失效或版本已变时保留，返回 `false`。
    pub async fn delete(
        &self,
        current: &SessionSnapshot,
        lease: Option<&str>,
    ) -> QueueResult<bool> {
        let mut tx = self.pool.begin().await?;
        if !self.lease_held(&mut tx, &current.task_id, lease).await?.0 {
            return Ok(false);
        }
        let deleted = sqlx::query("DELETE FROM searchsession WHERE task_id = $1 AND version = $2")
            .bind(&current.task_id)
            .bind(current.version)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            > 0;
        tx.commit().await?;
        Ok(deleted)
    }
}
