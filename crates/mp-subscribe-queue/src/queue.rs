//! 搜索队列：批次与任务的入队、认领、收口和取消。

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::Arc;

use jiff::Timestamp;
use mp_download::records::settlement::{Occurrence, RandomOccurrence};
use mp_runtime::clock::Clock;
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Row as _, Transaction};

use crate::activity::{self, Settled};
use crate::budget::SearchDeferred;
use crate::error::QueueResult;
use crate::model::{BATCH_COLUMNS, BatchSnapshot, TASK_COLUMNS, TaskOutcome, TaskSnapshot};
use crate::time;

/// 任务租约的默认时长（秒）。
pub const TASK_LEASE_SECONDS: i64 = 900;
/// 等待超过该秒数的任务优先于后来的高优先级任务，避免一直排不到。
const FAIRNESS_SECONDS: i64 = 15 * 60;
/// 全部队列变更共用的建议锁（`"MPSUBQ75"` 的字节）；任何取值都可以，只要不与其他用途重复。
pub const QUEUE_LOCK_KEY: i64 = 0x4D50_5355_4251_3735;

/// Python `uuid4().hex`。
pub(crate) fn new_hex() -> String {
    RandomOccurrence.next_hex()
}

/// 一次入队请求。
#[derive(Debug, Clone, Default)]
pub struct EnqueueRequest<'a> {
    /// 订阅，按给出的次序执行；重复的只算一次
    pub subscription_ids: &'a [i64],
    /// 触发入口
    pub source: &'a str,
    /// 优先级；`100` 及以上为用户发起，总是最先执行
    pub priority: i64,
    /// 个别订阅的最早可执行时间；没有给出的立即可执行
    pub available_at: HashMap<i64, String>,
    /// 新的搜索周期已到：合并到正在等站点的任务时改为重新完整搜索
    pub refresh_pending: bool,
}

/// 入队结果（Python `SearchEnqueueResult`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnqueueResult {
    /// 本次创建的批次；没有新任务时直接为完成
    pub batch: BatchSnapshot,
    /// 新建的任务数
    pub created_count: usize,
    /// 并入已有任务的订阅数
    pub coalesced_count: usize,
    /// 承接本次请求的批次：有新任务时本批在前，其余为合并到的批次
    pub active_batch_ids: Vec<String>,
}

/// 推迟任务的去向。
#[derive(Debug, Clone, Default)]
pub struct Deferral<'a> {
    /// 最早可执行时间
    pub available_at: &'a str,
    /// 用户可见的等待阶段
    pub phase: &'a str,
    /// 等待说明
    pub message: Option<&'a str>,
    /// 仍待查询的站点；`None` 保留原有范围
    pub pending_site_ids: Option<&'a [i64]>,
}

/// 订阅搜索的持久队列（Python `TransactionalSubscriptionSearchRepository` 的任务部分）。
#[derive(Clone)]
pub struct SearchQueue {
    pool: PgPool,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for SearchQueue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SearchQueue").finish_non_exhaustive()
    }
}

/// 持有队列锁的事务与取得锁之后的时刻。
struct Write {
    tx: Transaction<'static, Postgres>,
    now: Timestamp,
    text: String,
}

/// 由当前租约持有的运行任务。
struct Held {
    batch_id: String,
    cancelled: bool,
}

impl SearchQueue {
    /// 以连接池和时钟创建。
    #[must_use]
    pub fn new(pool: PgPool, clock: Arc<dyn Clock>) -> Self {
        Self { pool, clock }
    }

    /// 开始一次队列变更。
    ///
    /// 建议锁让全部队列变更排队执行；读已提交隔离级别下后续语句看得到上一个变更的结果，批次汇总不会漏数，
    /// 也不会因加锁次序不同而死锁。变更都是毫秒级的短事务，排队的代价可以忽略。
    /// 时刻在取得锁之后读取，排队期间到期的租约和任务按实际时间判断。
    async fn begin(&self) -> QueueResult<Write> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(QUEUE_LOCK_KEY)
            .execute(&mut *tx)
            .await?;
        let now = self.clock.now();
        Ok(Write {
            tx,
            now,
            text: time::text(now),
        })
    }

    /// 创建批次并逐个订阅入队；同一订阅已有未结束的任务时并入该任务。
    ///
    /// 合并只会提高优先级、提前执行时间；手动搜索与到期的新周期还会取消“只补查剩余站点”的限制。
    pub async fn enqueue(&self, request: &EnqueueRequest<'_>) -> QueueResult<EnqueueResult> {
        let mut write = self.begin().await?;
        finish_expired_cancellations(&mut write.tx, &write.text).await?;
        let batch_id = new_hex();
        sqlx::query(
            "INSERT INTO subscriptionsearchbatch \
             (batch_id, source, state, priority, total_count, finished_count, failed_count, cancelled_count, \
              skipped_count, cancel_requested, created_at, updated_at) \
             VALUES ($1, $2, 'queued', $3, 0, 0, 0, 0, 0, 0, $4, $4)",
        )
        .bind(&batch_id)
        .bind(request.source)
        .bind(request.priority)
        .bind(&write.text)
        .execute(&mut *write.tx)
        .await?;
        let mut created = 0_usize;
        let mut coalesced = 0_usize;
        let mut active: Vec<String> = Vec::new();
        let mut seen = BTreeSet::new();
        let ids = request
            .subscription_ids
            .iter()
            .filter(|id| seen.insert(**id));
        for (position, subscription_id) in (0_i64..).zip(ids) {
            let task_id = new_hex();
            let (stored_task, stored_batch) = insert_task(
                &mut write,
                request,
                &batch_id,
                &task_id,
                position,
                *subscription_id,
            )
            .await?;
            if stored_task == task_id {
                created += 1;
            } else {
                coalesced += 1;
                if !active.contains(&stored_batch) {
                    active.push(stored_batch);
                }
            }
        }
        if created > 0 {
            active.insert(0, batch_id.clone());
        }
        let sql = format!(
            "UPDATE subscriptionsearchbatch SET total_count = $2, \
             state = CASE WHEN $2 = 0 THEN 'completed' ELSE state END, \
             finished_at = CASE WHEN $2 = 0 THEN $3 END \
             WHERE batch_id = $1 RETURNING {BATCH_COLUMNS}"
        );
        let row = sqlx::query(AssertSqlSafe(sql))
            .bind(&batch_id)
            .bind(i64::try_from(created).unwrap_or(i64::MAX))
            .bind(&write.text)
            .fetch_one(&mut *write.tx)
            .await?;
        let batch = BatchSnapshot::from_row(&row)?;
        activity::stage_enqueued(&mut write.tx, &active, write.now).await;
        write.tx.commit().await?;
        Ok(EnqueueResult {
            batch,
            created_count: created,
            coalesced_count: coalesced,
            active_batch_ids: active,
        })
    }

    /// 认领下一个可执行的任务：排队中且已到时间，或执行者的租约已过期。
    ///
    /// 用户发起的最先，其次是等待较久的，再按优先级。没有可执行的任务时为 `None`。
    pub async fn claim_next(
        &self,
        owner: &str,
        lease_seconds: i64,
    ) -> QueueResult<Option<TaskSnapshot>> {
        let mut write = self.begin().await?;
        finish_expired_cancellations(&mut write.tx, &write.text).await?;
        let sql = format!(
            "UPDATE subscriptionsearchtask t SET state = 'running', phase = 'matching', last_error = NULL, \
             current_site_id = NULL, lease_owner = $3, lease_token = $4, lease_expires_at = $5, \
             attempt_count = t.attempt_count + 1, started_at = COALESCE(t.started_at, $1), updated_at = $1 \
             WHERE t.id = (SELECT id FROM subscriptionsearchtask \
                 WHERE cancel_requested = 0 AND (available_at IS NULL OR available_at <= $1) \
                   AND (state = 'queued' \
                        OR (state = 'running' AND (lease_expires_at IS NULL OR lease_expires_at <= $1))) \
                 ORDER BY CASE WHEN priority >= 100 THEN 2 WHEN created_at <= $2 THEN 1 ELSE 0 END DESC, \
                          priority DESC, available_at, created_at, position, id \
                 LIMIT 1) \
             RETURNING {TASK_COLUMNS}"
        );
        let row = sqlx::query(AssertSqlSafe(sql))
            .bind(&write.text)
            .bind(time::after(write.now, -FAIRNESS_SECONDS))
            .bind(owner)
            .bind(new_hex())
            .bind(time::after(write.now, lease_seconds.max(1)))
            .fetch_optional(&mut *write.tx)
            .await?;
        let task = row.as_ref().map(TaskSnapshot::from_row).transpose()?;
        if let Some(task) = &task {
            sqlx::query(
                "UPDATE subscriptionsearchbatch SET state = 'running', \
                 started_at = COALESCE(started_at, $2), updated_at = $2 \
                 WHERE batch_id = $1 AND state IN ('queued', 'running')",
            )
            .bind(&task.batch_id)
            .bind(&write.text)
            .execute(&mut *write.tx)
            .await?;
        }
        write.tx.commit().await?;
        Ok(task)
    }

    /// 延长当前租约；租约已属于别人或任务已结束时为 `false`，调用方应停止执行。
    ///
    /// 已请求取消的任务仍可续租，使执行者有时间收口；取消请求由 [`Self::is_cancel_requested`] 得知。
    pub async fn renew_task(
        &self,
        task_id: &str,
        lease_token: &str,
        lease_seconds: i64,
    ) -> QueueResult<bool> {
        let mut write = self.begin().await?;
        // 不改更新时间：它决定列表里“最近一次搜索”的次序和展示时间，续租不是用户可见的进展。
        let renewed = sqlx::query(
            "UPDATE subscriptionsearchtask SET lease_expires_at = $3 \
             WHERE task_id = $1 AND state = 'running' AND lease_token = $2",
        )
        .bind(task_id)
        .bind(lease_token)
        .bind(time::after(write.now, lease_seconds.max(1)))
        .execute(&mut *write.tx)
        .await?
        .rows_affected()
            > 0;
        write.tx.commit().await?;
        Ok(renewed)
    }

    /// 更新用户可见的阶段与正在访问的站点；租约不匹配时不写入，返回 `false`。
    pub async fn update_task_phase(
        &self,
        task_id: &str,
        lease_token: &str,
        phase: &str,
        current_site_id: Option<i64>,
    ) -> QueueResult<bool> {
        let mut write = self.begin().await?;
        let batch_id: Option<String> = sqlx::query_scalar(
            "UPDATE subscriptionsearchtask SET phase = $3, current_site_id = $4, updated_at = $5 \
             WHERE task_id = $1 AND state = 'running' AND lease_token = $2 RETURNING batch_id",
        )
        .bind(task_id)
        .bind(lease_token)
        .bind(phase)
        .bind(current_site_id)
        .bind(&write.text)
        .fetch_optional(&mut *write.tx)
        .await?;
        if let Some(batch_id) = &batch_id {
            sqlx::query("UPDATE subscriptionsearchbatch SET updated_at = $2 WHERE batch_id = $1")
                .bind(batch_id)
                .bind(&write.text)
                .execute(&mut *write.tx)
                .await?;
        }
        write.tx.commit().await?;
        Ok(batch_id.is_some())
    }

    /// 以当前租约收口任务，删除它的检查点并重算批次；租约不匹配时返回 `false`。
    pub async fn finish_task(
        &self,
        task_id: &str,
        lease_token: &str,
        outcome: TaskOutcome,
        error: Option<&str>,
    ) -> QueueResult<bool> {
        let mut write = self.begin().await?;
        let Some(task) = held_task(&mut write.tx, task_id, lease_token).await? else {
            return Ok(false);
        };
        finish(&mut write, task_id, &task.batch_id, outcome, error).await?;
        activity::settle(&mut write.tx, Settled::Task(task_id), write.now).await;
        write.tx.commit().await?;
        Ok(true)
    }

    /// 交还任务：`cancelled` 或已请求取消时收口为已取消，否则（停机）退回队列，保留检查点与待搜站点。
    pub async fn release_task(
        &self,
        task_id: &str,
        lease_token: &str,
        cancelled: bool,
    ) -> QueueResult<bool> {
        let mut write = self.begin().await?;
        let Some(task) = held_task(&mut write.tx, task_id, lease_token).await? else {
            return Ok(false);
        };
        if cancelled || task.cancelled {
            finish(
                &mut write,
                task_id,
                &task.batch_id,
                TaskOutcome::Cancelled,
                None,
            )
            .await?;
        } else {
            sqlx::query(
                "UPDATE subscriptionsearchtask SET state = 'queued', phase = 'queued', \
                 current_site_id = NULL, lease_owner = NULL, lease_token = NULL, lease_expires_at = NULL, \
                 updated_at = $2 WHERE task_id = $1",
            )
            .bind(task_id)
            .bind(&write.text)
            .execute(&mut *write.tx)
            .await?;
            refresh_batch(&mut write.tx, &task.batch_id, &write.text, None).await?;
        }
        activity::settle(&mut write.tx, Settled::Task(task_id), write.now).await;
        write.tx.commit().await?;
        Ok(true)
    }

    /// 交还任务并在指定时间后继续；已请求取消时收口为已取消。
    pub async fn defer_task(
        &self,
        task_id: &str,
        lease_token: &str,
        deferral: &Deferral<'_>,
    ) -> QueueResult<bool> {
        let mut write = self.begin().await?;
        let Some(task) = held_task(&mut write.tx, task_id, lease_token).await? else {
            return Ok(false);
        };
        if task.cancelled {
            finish(
                &mut write,
                task_id,
                &task.batch_id,
                TaskOutcome::Cancelled,
                None,
            )
            .await?;
        } else {
            let pending = deferral
                .pending_site_ids
                .map(|ids| mp_core::pyjson::dumps_default(&ids.iter().copied().collect()));
            sqlx::query(
                "UPDATE subscriptionsearchtask SET state = 'queued', phase = $3, current_site_id = NULL, \
                 lease_owner = NULL, lease_token = NULL, lease_expires_at = NULL, available_at = $4, \
                 updated_at = $2, finished_at = NULL, last_error = $5, \
                 pending_site_ids = COALESCE($6::json, pending_site_ids) WHERE task_id = $1",
            )
            .bind(task_id)
            .bind(&write.text)
            .bind(deferral.phase)
            .bind(deferral.available_at)
            .bind(deferral.message)
            .bind(pending)
            .execute(&mut *write.tx)
            .await?;
            refresh_batch(&mut write.tx, &task.batch_id, &write.text, None).await?;
        }
        write.tx.commit().await?;
        Ok(true)
    }

    /// 站点暂时不可用：保存待搜站点，到时继续（Python `handle_subscription_search_deferred`）。
    pub async fn defer_for_sites(
        &self,
        task_id: &str,
        lease_token: &str,
        deferred: &SearchDeferred,
    ) -> QueueResult<bool> {
        self.defer_task(
            task_id,
            lease_token,
            &Deferral {
                available_at: &deferred.retry_at,
                phase: "waiting_site_budget",
                message: Some(&deferred.message),
                pending_site_ids: Some(&deferred.site_ids),
            },
        )
        .await
    }

    /// 任务或其批次是否已请求取消；任务不存在时为 `false`。
    pub async fn is_cancel_requested(&self, task_id: &str) -> QueueResult<bool> {
        let flag: Option<bool> = sqlx::query_scalar(
            "SELECT t.cancel_requested <> 0 OR COALESCE(b.cancel_requested, 0) <> 0 \
             FROM subscriptionsearchtask t \
             LEFT JOIN subscriptionsearchbatch b ON b.batch_id = t.batch_id WHERE t.task_id = $1",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(flag.unwrap_or(false))
    }

    /// 取消批次：排队中的任务立即收口，运行中的由执行者在下一个安全点收口。
    ///
    /// 批次不存在或已结束时为 `false`。照搬 Python：全部任务都已跳过（`skipped`）的批次不算已结束，仍可
    /// 取消；第一次只记下取消标记，状态不变，再次取消才变为已取消。
    pub async fn request_cancel(&self, batch_id: &str) -> QueueResult<bool> {
        let mut write = self.begin().await?;
        let state: Option<String> =
            sqlx::query_scalar("SELECT state FROM subscriptionsearchbatch WHERE batch_id = $1")
                .bind(batch_id)
                .fetch_optional(&mut *write.tx)
                .await?;
        if state.is_none_or(|state| matches!(state.as_str(), "completed" | "failed" | "cancelled"))
        {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE subscriptionsearchtask SET \
             state = CASE state WHEN 'queued' THEN 'cancelled' ELSE state END, \
             phase = CASE state WHEN 'queued' THEN 'cancelled' ELSE 'cancelling' END, \
             current_site_id = CASE state WHEN 'queued' THEN NULL ELSE current_site_id END, \
             active_key = CASE state WHEN 'queued' THEN NULL ELSE active_key END, \
             finished_at = CASE state WHEN 'queued' THEN $2 ELSE finished_at END, \
             cancel_requested = 1, updated_at = $2 \
             WHERE batch_id = $1 AND state IN ('queued', 'running')",
        )
        .bind(batch_id)
        .bind(&write.text)
        .execute(&mut *write.tx)
        .await?;
        sqlx::query(
            "DELETE FROM searchsession WHERE task_id IN (SELECT task_id FROM subscriptionsearchtask \
             WHERE batch_id = $1 AND state = 'cancelled')",
        )
        .bind(batch_id)
        .execute(&mut *write.tx)
        .await?;
        // 先汇总、后置标记：Python 汇总时用的是会话里缓存的旧批次，看不到刚写入的取消标记，仍有任务在执行的
        // 批次因此保持 `running`，到下一次汇总才变成 `cancelling`。接口会返回这个状态，照原样保留。
        refresh_batch(&mut write.tx, batch_id, &write.text, None).await?;
        sqlx::query("UPDATE subscriptionsearchbatch SET cancel_requested = 1 WHERE batch_id = $1")
            .bind(batch_id)
            .execute(&mut *write.tx)
            .await?;
        activity::settle(&mut write.tx, Settled::Batch(batch_id), write.now).await;
        write.tx.commit().await?;
        Ok(true)
    }

    /// 读取一个批次。
    pub async fn get_batch(&self, batch_id: &str) -> QueueResult<Option<BatchSnapshot>> {
        let sql =
            format!("SELECT {BATCH_COLUMNS} FROM subscriptionsearchbatch WHERE batch_id = $1");
        let row = sqlx::query(AssertSqlSafe(sql))
            .bind(batch_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(BatchSnapshot::from_row).transpose()?)
    }

    /// 读取一个任务。
    pub async fn get_task(&self, task_id: &str) -> QueueResult<Option<TaskSnapshot>> {
        let sql =
            format!("SELECT {TASK_COLUMNS} FROM subscriptionsearchtask t WHERE t.task_id = $1");
        let row = sqlx::query(AssertSqlSafe(sql))
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(TaskSnapshot::from_row).transpose()
    }
}

/// 插入一个任务，活动键冲突时并入已有任务；返回承接请求的任务与批次。
async fn insert_task(
    write: &mut Write,
    request: &EnqueueRequest<'_>,
    batch_id: &str,
    task_id: &str,
    position: i64,
    subscription_id: i64,
) -> QueueResult<(String, String)> {
    let available_at = request
        .available_at
        .get(&subscription_id)
        .map_or(write.text.as_str(), String::as_str);
    let phase = if request.source == "new" && available_at > write.text.as_str() {
        "scheduled"
    } else {
        "queued"
    };
    let row = sqlx::query(
        "INSERT INTO subscriptionsearchtask AS t \
         (task_id, batch_id, subscription_id, active_key, source, priority, position, state, phase, \
          attempt_count, cancel_requested, available_at, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'queued', $8, 0, 0, $9, $10, $10) \
         ON CONFLICT (active_key) DO UPDATE SET \
         source = CASE WHEN t.priority < EXCLUDED.priority THEN EXCLUDED.source ELSE t.source END, \
         priority = GREATEST(t.priority, EXCLUDED.priority), \
         phase = CASE WHEN t.state = 'queued' AND (t.priority < EXCLUDED.priority \
             OR ($12 AND t.pending_site_ids IS NOT NULL)) THEN 'queued' ELSE t.phase END, \
         last_error = CASE WHEN t.state = 'queued' AND (t.priority < EXCLUDED.priority \
             OR ($12 AND t.pending_site_ids IS NOT NULL)) THEN NULL ELSE t.last_error END, \
         pending_site_ids = CASE WHEN t.state = 'queued' AND ($11 OR $12) \
             THEN NULL ELSE t.pending_site_ids END, \
         available_at = CASE WHEN t.available_at IS NULL OR t.available_at > EXCLUDED.available_at \
             THEN EXCLUDED.available_at ELSE t.available_at END, \
         updated_at = EXCLUDED.updated_at \
         RETURNING t.task_id, t.batch_id",
    )
    .bind(task_id)
    .bind(batch_id)
    .bind(subscription_id)
    .bind(format!("subscription:{subscription_id}"))
    .bind(request.source)
    .bind(request.priority)
    .bind(position)
    .bind(phase)
    .bind(available_at)
    .bind(&write.text)
    .bind(matches!(request.source, "manual" | "targeted"))
    .bind(request.refresh_pending)
    .fetch_one(&mut *write.tx)
    .await?;
    Ok((row.try_get("task_id")?, row.try_get("batch_id")?))
}

/// 收口已请求取消、执行者又没有在租约内回来的任务；释放订阅的活动键，使它能重新入队。
async fn finish_expired_cancellations(conn: &mut PgConnection, now: &str) -> QueueResult<()> {
    let rows = sqlx::query(
        "UPDATE subscriptionsearchtask SET state = 'cancelled', phase = 'cancelled', active_key = NULL, \
         lease_owner = NULL, lease_token = NULL, lease_expires_at = NULL, current_site_id = NULL, \
         updated_at = $1, finished_at = $1 \
         WHERE state = 'running' AND cancel_requested = 1 \
           AND (lease_expires_at IS NULL OR lease_expires_at <= $1) RETURNING task_id, batch_id",
    )
    .bind(now)
    .fetch_all(&mut *conn)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let tasks: Vec<String> = rows
        .iter()
        .map(|row| row.try_get("task_id"))
        .collect::<Result<_, _>>()?;
    sqlx::query("DELETE FROM searchsession WHERE task_id = ANY($1)")
        .bind(tasks)
        .execute(&mut *conn)
        .await?;
    let batches: BTreeSet<String> = rows
        .iter()
        .map(|row| row.try_get("batch_id"))
        .collect::<Result<_, _>>()?;
    for batch_id in &batches {
        refresh_batch(conn, batch_id, now, None).await?;
    }
    Ok(())
}

/// 仍由该令牌持有的运行任务；令牌已换人或任务已结束时为 `None`。
async fn held_task(
    conn: &mut PgConnection,
    task_id: &str,
    lease_token: &str,
) -> QueueResult<Option<Held>> {
    let row = sqlx::query(
        "SELECT t.batch_id, t.cancel_requested <> 0 OR COALESCE(b.cancel_requested, 0) <> 0 AS cancelled \
         FROM subscriptionsearchtask t LEFT JOIN subscriptionsearchbatch b ON b.batch_id = t.batch_id \
         WHERE t.task_id = $1 AND t.state = 'running' AND t.lease_token = $2",
    )
    .bind(task_id)
    .bind(lease_token)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| {
        Ok(Held {
            batch_id: row.try_get("batch_id")?,
            cancelled: row.try_get("cancelled")?,
        })
    })
    .transpose()
}

/// 写入终态。检查点一并删除：同一订阅之后的搜索是新任务，不会再续用。
async fn finish(
    write: &mut Write,
    task_id: &str,
    batch_id: &str,
    outcome: TaskOutcome,
    error: Option<&str>,
) -> QueueResult<()> {
    sqlx::query(
        "UPDATE subscriptionsearchtask SET state = $2, phase = $2, current_site_id = NULL, active_key = NULL, \
         lease_owner = NULL, lease_token = NULL, lease_expires_at = NULL, updated_at = $3, finished_at = $3, \
         last_error = $4 WHERE task_id = $1",
    )
    .bind(task_id)
    .bind(outcome.as_str())
    .bind(&write.text)
    .bind(error)
    .execute(&mut *write.tx)
    .await?;
    sqlx::query("DELETE FROM searchsession WHERE task_id = $1")
        .bind(task_id)
        .execute(&mut *write.tx)
        .await?;
    refresh_batch(&mut write.tx, batch_id, &write.text, error).await
}

/// 按所属任务的状态重算批次计数与聚合状态。有失败即为失败，其次取消、跳过，否则完成。
async fn refresh_batch(
    conn: &mut PgConnection,
    batch_id: &str,
    now: &str,
    error: Option<&str>,
) -> QueueResult<()> {
    sqlx::query(
        "UPDATE subscriptionsearchbatch b SET \
         finished_count = c.completed, failed_count = c.failed, cancelled_count = c.cancelled, \
         skipped_count = c.skipped, updated_at = $2, \
         state = CASE \
             WHEN c.completed + c.failed + c.cancelled + c.skipped >= b.total_count THEN CASE \
                 WHEN c.failed > 0 THEN 'failed' \
                 WHEN c.cancelled > 0 OR b.cancel_requested <> 0 THEN 'cancelled' \
                 WHEN c.skipped > 0 THEN 'skipped' ELSE 'completed' END \
             WHEN b.cancel_requested <> 0 THEN 'cancelling' \
             WHEN c.running > 0 THEN 'running' ELSE 'queued' END, \
         finished_at = CASE WHEN c.completed + c.failed + c.cancelled + c.skipped >= b.total_count THEN $2 END, \
         last_error = COALESCE(NULLIF($3, ''), b.last_error) \
         FROM (SELECT COUNT(*) FILTER (WHERE state = 'completed') AS completed, \
                      COUNT(*) FILTER (WHERE state = 'failed') AS failed, \
                      COUNT(*) FILTER (WHERE state = 'cancelled') AS cancelled, \
                      COUNT(*) FILTER (WHERE state = 'skipped') AS skipped, \
                      COUNT(*) FILTER (WHERE state = 'running') AS running \
               FROM subscriptionsearchtask WHERE batch_id = $1) c \
         WHERE b.batch_id = $1",
    )
    .bind(batch_id)
    .bind(now)
    .bind(error)
    .execute(&mut *conn)
    .await?;
    Ok(())
}
