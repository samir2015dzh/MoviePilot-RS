//! `transferaiqueue` 表的持久化（Python `app/db/adapters/transfer/aiqueue.py`）。
//!
//! 连接版函数（[`enqueue`]、[`claim`]、[`replay`]、[`settle`]、[`get`]、[`get_by_history`]）接收
//! `&mut PgConnection`，与其他仓储一样由调用方决定事务边界：写操作内部用 `conn.begin()` 包一层，
//! 调用方已在事务中时是保存点，提交只释放保存点，整体随调用方事务提交或回滚。[`AiQueueRepository`]
//! 的同名方法保留 Python 适配器“每个方法独立短事务”的用法。
//!
//! 状态变化需要外发的 webhook（Outbox 意图）属于 AI 队列服务（#48），这里不暂存 Outbox 意图；
//! Python 在入队、认领（转人工复核）与回写的同一事务里 `_stage`，调用方用连接版函数并在同一
//! 事务里暂存（`mp_outbox::store::stage`）即可得到相同的原子性。

use mp_core::pyjson::{self, DumpOptions};
use sqlx::postgres::PgRow;
use sqlx::{Connection, PgConnection, PgPool, Row};

use serde_json::{Map, Value};

use crate::error::{HistoryError, HistoryResult};

/// 待处理。
pub const STATUS_PENDING: &str = "pending";
/// 已认领。
pub const STATUS_CLAIMED: &str = "claimed";
/// 已解决。
pub const STATUS_RESOLVED: &str = "resolved";
/// 已拒绝。
pub const STATUS_DECLINED: &str = "declined";
/// 转人工复核。
pub const STATUS_MANUAL_REVIEW: &str = "manual_review";

const REACTIVATABLE: [&str; 2] = [STATUS_RESOLVED, STATUS_DECLINED];

macro_rules! select_queue {
    ($tail:literal) => {
        concat!(
            "SELECT id, history_id, task_id, settlement_revision, status, origin, attempts, \
             claim_owner, claim_token, claim_expires_at, last_action, last_message, idempotency_key, \
             resolution, created_at, updated_at FROM transferaiqueue ",
            $tail
        )
    };
}

/// 一行队列记录（含租约令牌，对外投影见 [`AiQueueItem`]）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub struct AiQueueRow {
    pub id: i32,
    pub history_id: i32,
    pub task_id: Option<String>,
    pub settlement_revision: Option<i32>,
    pub status: String,
    pub origin: String,
    pub attempts: i32,
    pub claim_owner: Option<String>,
    pub claim_token: Option<String>,
    pub claim_expires_at: Option<String>,
    pub last_action: Option<String>,
    pub last_message: Option<String>,
    pub idempotency_key: Option<String>,
    pub resolution: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl AiQueueRow {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            history_id: row.try_get("history_id")?,
            task_id: row.try_get("task_id")?,
            settlement_revision: row.try_get("settlement_revision")?,
            status: row.try_get("status")?,
            origin: row.try_get("origin")?,
            attempts: row.try_get("attempts")?,
            claim_owner: row.try_get("claim_owner")?,
            claim_token: row.try_get("claim_token")?,
            claim_expires_at: row.try_get("claim_expires_at")?,
            last_action: row.try_get("last_action")?,
            last_message: row.try_get("last_message")?,
            idempotency_key: row.try_get("idempotency_key")?,
            resolution: row.try_get("resolution")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }

    /// 不含租约令牌的只读投影（`_item`）。
    #[must_use]
    pub fn item(&self) -> AiQueueItem {
        AiQueueItem {
            id: self.id,
            history_id: self.history_id,
            task_id: self.task_id.clone(),
            settlement_revision: self.settlement_revision,
            status: self.status.clone(),
            origin: self.origin.clone(),
            attempts: self.attempts,
            claim_owner: self.claim_owner.clone(),
            claim_expires_at: self.claim_expires_at.clone(),
            last_action: self.last_action.clone(),
            last_message: self.last_message.clone(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}

/// 队列条目的只读投影（`TransferAiQueueItem`）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct AiQueueItem {
    pub id: i32,
    pub history_id: i32,
    pub task_id: Option<String>,
    pub settlement_revision: Option<i32>,
    pub status: String,
    pub origin: String,
    pub attempts: i32,
    pub claim_owner: Option<String>,
    pub claim_expires_at: Option<String>,
    pub last_action: Option<String>,
    pub last_message: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

async fn get_row(conn: &mut PgConnection, id: i32) -> HistoryResult<Option<AiQueueRow>> {
    let row = sqlx::query(select_queue!("WHERE id = $1"))
        .bind(id)
        .fetch_optional(conn)
        .await?;
    Ok(row.as_ref().map(AiQueueRow::from_row).transpose()?)
}

async fn get_row_by_history(
    conn: &mut PgConnection,
    history_id: i32,
) -> HistoryResult<Option<AiQueueRow>> {
    let row = sqlx::query(select_queue!("WHERE history_id = $1 LIMIT 1"))
        .bind(history_id)
        .fetch_optional(conn)
        .await?;
    Ok(row.as_ref().map(AiQueueRow::from_row).transpose()?)
}

/// 认领结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClaimOutcome {
    /// 取得租约的条目与令牌。
    pub claimed: Vec<(AiQueueItem, String)>,
    /// 处理次数达到上限、转人工复核的条目。
    pub escalated: Vec<AiQueueItem>,
}

/// 回写的状态变更（`TransferAiQueueSettlement` 的持久部分）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settlement {
    /// 新状态。
    pub status: String,
    /// 处理次数增量。
    pub attempts_increment: i32,
    /// 处理动作。
    pub action: String,
    /// 处理说明。
    pub message: Option<String>,
}

/// `dump_resolution`：`json.dumps(resolution, ensure_ascii=False, sort_keys=True, default=str)`。
#[must_use]
pub fn dump_resolution(resolution: &Map<String, Value>) -> String {
    pyjson::dumps(
        &Value::Object(resolution.clone()),
        &DumpOptions {
            ensure_ascii: false,
            sort_keys: true,
            ..DumpOptions::PYTHON_DEFAULT
        },
    )
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .is_some_and(|db| db.code().as_deref() == Some("23505"))
}

/// 按主键读取（在调用方连接或事务中）。
pub async fn get(conn: &mut PgConnection, item_id: i32) -> HistoryResult<Option<AiQueueItem>> {
    Ok(get_row(conn, item_id).await?.map(|row| row.item()))
}

/// 按失败历史读取（在调用方连接或事务中）。
pub async fn get_by_history(
    conn: &mut PgConnection,
    history_id: i32,
) -> HistoryResult<Option<AiQueueItem>> {
    Ok(get_row_by_history(conn, history_id)
        .await?
        .map(|row| row.item()))
}

/// `enqueue`：新建，或在历史再次失败（结算版本变化且已解决/已拒绝）、用户手动重新加入时
/// 重新激活；并发入队同一历史时唯一约束冲突后重读，最多两次。返回条目与是否新建或重新激活。
///
/// 在调用方连接上执行：每次尝试包在 `conn.begin()` 里，`conn` 已在事务中时是保存点（唯一约束
/// 冲突只回滚到保存点，调用方事务仍可继续），否则是独立事务。调用方可在同一事务里随后暂存
/// webhook 的 Outbox 意图（Python 在 `session.commit()` 前 `_stage`）。
pub async fn enqueue(
    conn: &mut PgConnection,
    history_id: i32,
    task_id: Option<&str>,
    settlement_revision: Option<i32>,
    origin: &str,
    now: &str,
) -> HistoryResult<(AiQueueItem, bool)> {
    for _ in 0..2 {
        let mut tx = conn.begin().await?;
        let existing = get_row_by_history(&mut tx, history_id).await?;
        let result = match existing {
            None => {
                let inserted = sqlx::query(
                    "INSERT INTO transferaiqueue (history_id, task_id, settlement_revision, status, \
                     origin, attempts, created_at, updated_at) \
                     VALUES ($1, $2, $3, 'pending', $4, 0, $5, $5) RETURNING id",
                )
                .bind(history_id)
                .bind(task_id)
                .bind(settlement_revision)
                .bind(origin)
                .bind(now)
                .fetch_one(&mut *tx)
                .await;
                match inserted {
                    Ok(row) => {
                        let id: i32 = row.try_get("id")?;
                        Ok((id, true))
                    }
                    Err(error) => Err(error),
                }
            }
            Some(row)
                if row.status != STATUS_PENDING
                    && row.status != STATUS_CLAIMED
                    && (origin == "manual"
                        || (row.settlement_revision != settlement_revision
                            && REACTIVATABLE.contains(&row.status.as_str()))) =>
            {
                let attempts = if origin == "manual" { 0 } else { row.attempts };
                sqlx::query(
                    "UPDATE transferaiqueue SET attempts = $2, status = 'pending', origin = $3, \
                     task_id = $4, settlement_revision = $5, claim_owner = NULL, claim_token = NULL, \
                     claim_expires_at = NULL, idempotency_key = NULL, resolution = NULL, \
                     updated_at = $6 WHERE id = $1",
                )
                .bind(row.id)
                .bind(attempts)
                .bind(origin)
                .bind(task_id)
                .bind(settlement_revision)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map(|_| (row.id, true))
            }
            Some(row) => Ok((row.id, false)),
        };
        match result {
            Ok((id, activated)) => {
                let row = get_row(&mut tx, id)
                    .await?
                    .ok_or_else(|| HistoryError::conflict("AI 队列入队冲突，请稍后重试"))?;
                tx.commit().await?;
                return Ok((row.item(), activated));
            }
            Err(error) if is_unique_violation(&error) => {
                tx.rollback().await?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(HistoryError::conflict("AI 队列入队冲突，请稍后重试"))
}

/// `claim`：认领待处理或租约已过期的条目；过期租约计一次处理次数，达到上限转人工复核。
///
/// `token` 生成新租约令牌（生产为 `secrets.token_urlsafe(24)`）。在调用方连接上执行，包在
/// `conn.begin()` 里（已在事务中时为保存点）；调用方可在同一事务里为转人工复核的条目暂存
/// webhook 的 Outbox 意图。返回错误时本函数的写入已回滚到保存点。
#[allow(clippy::too_many_arguments)]
pub async fn claim(
    conn: &mut PgConnection,
    item_id: Option<i32>,
    limit: i64,
    owner: Option<&str>,
    now_text: &str,
    expires_text: &str,
    max_attempts: i32,
    token: &mut (dyn FnMut() -> String + Send),
) -> HistoryResult<ClaimOutcome> {
    let mut tx = conn.begin().await?;
    let candidates = if let Some(item_id) = item_id {
        let row = get_row(&mut tx, item_id)
            .await?
            .ok_or_else(|| HistoryError::NotFound(format!("AI 队列条目 #{item_id} 不存在")))?;
        if row.status == STATUS_CLAIMED
            && row.claim_expires_at.as_deref().unwrap_or_default() >= now_text
        {
            return Err(HistoryError::conflict(format!(
                "AI 队列条目 #{item_id} 已被认领"
            )));
        }
        if row.status != STATUS_PENDING && row.status != STATUS_CLAIMED {
            return Err(HistoryError::conflict(format!(
                "AI 队列条目 #{item_id} 当前状态为 {}，不可认领",
                row.status
            )));
        }
        vec![row]
    } else {
        let rows = sqlx::query(select_queue!(
            "WHERE status = 'pending' OR (status = 'claimed' AND claim_expires_at < $1) \
             ORDER BY id ASC LIMIT $2"
        ))
        .bind(now_text)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        rows.iter()
            .map(AiQueueRow::from_row)
            .collect::<Result<Vec<_>, sqlx::Error>>()?
    };
    let owner = owner
        .map(|owner| owner.chars().take(64).collect::<String>())
        .filter(|owner| !owner.is_empty());
    let mut outcome = ClaimOutcome::default();
    for row in candidates {
        let expired = row.status == STATUS_CLAIMED;
        let attempts = row.attempts + i32::from(expired);
        let escalate = attempts >= max_attempts;
        let new_token = (!escalate).then(&mut *token);
        let (last_action, last_message) = match (expired, escalate) {
            (_, true) => (
                expired.then_some("expired").or(row.last_action.as_deref()),
                Some("处理次数已达上限，转人工复核"),
            ),
            (true, false) => (Some("expired"), Some("租约到期未回写结果")),
            (false, false) => (row.last_action.as_deref(), row.last_message.as_deref()),
        };
        let changed = sqlx::query(
            "UPDATE transferaiqueue SET attempts = $4, updated_at = $5, last_action = $6, \
             last_message = $7, status = $8, claim_owner = $9, claim_token = $10, \
             claim_expires_at = $11 WHERE id = $1 AND status = $2 AND updated_at = $3",
        )
        .bind(row.id)
        .bind(&row.status)
        .bind(&row.updated_at)
        .bind(attempts)
        .bind(now_text)
        .bind(last_action)
        .bind(last_message)
        .bind(if escalate {
            STATUS_MANUAL_REVIEW
        } else {
            STATUS_CLAIMED
        })
        .bind(if escalate { None } else { owner.as_deref() })
        .bind(new_token.as_deref())
        .bind((!escalate).then_some(expires_text))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 0 {
            if let Some(item_id) = item_id {
                return Err(HistoryError::conflict(format!(
                    "AI 队列条目 #{item_id} 已被认领"
                )));
            }
            continue;
        }
        let refreshed = get_row(&mut tx, row.id)
            .await?
            .ok_or_else(|| HistoryError::conflict("AI 队列条目已被删除"))?;
        match new_token {
            Some(token) => outcome.claimed.push((refreshed.item(), token)),
            None => outcome.escalated.push(refreshed.item()),
        }
    }
    tx.commit().await?;
    Ok(outcome)
}

/// `replay`：同一幂等键已保存的回写结果（在调用方连接或事务中读取）。
pub async fn replay(
    conn: &mut PgConnection,
    item_id: i32,
    idempotency_key: &str,
) -> HistoryResult<Option<Map<String, Value>>> {
    let Some(row) = get_row(conn, item_id).await? else {
        return Ok(None);
    };
    let Some(resolution) = row.resolution.filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    if row.idempotency_key.as_deref() != Some(idempotency_key) {
        return Ok(None);
    }
    Ok(match serde_json::from_str::<Value>(&resolution) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    })
}

/// `settle`：校验租约令牌后写入新状态与幂等快照；`resolution` 由更新后的条目生成回写结果。
///
/// 在调用方连接上执行，包在 `conn.begin()` 里（已在事务中时为保存点）；调用方在同一事务里
/// 暂存结算 webhook 的 Outbox 意图（Python `resolve_settlement_webhook` 与本次写入同事务提交）。
pub async fn settle(
    conn: &mut PgConnection,
    item_id: i32,
    claim_token: &str,
    idempotency_key: &str,
    settlement: &Settlement,
    resolution: impl FnOnce(&AiQueueItem) -> Map<String, Value>,
    now: &str,
) -> HistoryResult<Map<String, Value>> {
    let mut tx = conn.begin().await?;
    let row = get_row(&mut tx, item_id)
        .await?
        .ok_or_else(|| HistoryError::NotFound(format!("AI 队列条目 #{item_id} 不存在")))?;
    let token_matches = constant_time_eq(
        row.claim_token.as_deref().unwrap_or_default().as_bytes(),
        claim_token.as_bytes(),
    );
    if row.status != STATUS_CLAIMED || !token_matches {
        return Err(HistoryError::conflict(
            "租约令牌无效或租约已被他人接管，请重新认领",
        ));
    }
    let mut updated = row.clone();
    updated.status.clone_from(&settlement.status);
    updated.attempts = row.attempts + settlement.attempts_increment;
    updated.last_action = Some(settlement.action.clone());
    updated.last_message.clone_from(&settlement.message);
    updated.claim_owner = None;
    updated.claim_token = None;
    updated.claim_expires_at = None;
    now.clone_into(&mut updated.updated_at);
    let result = resolution(&updated.item());
    sqlx::query(
        "UPDATE transferaiqueue SET status = $2, attempts = $3, last_action = $4, last_message = $5, \
         claim_owner = NULL, claim_token = NULL, claim_expires_at = NULL, updated_at = $6, \
         idempotency_key = $7, resolution = $8 WHERE id = $1",
    )
    .bind(item_id)
    .bind(&updated.status)
    .bind(updated.attempts)
    .bind(&updated.last_action)
    .bind(&updated.last_message)
    .bind(now)
    .bind(idempotency_key)
    .bind(dump_resolution(&result))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result)
}

/// AI 队列仓储（`TransactionalTransferAiQueueRepository`）：每个方法从连接池取连接、用独立短事务
/// 调用同名的连接版函数（[`enqueue`]、[`claim`]、[`replay`]、[`settle`] 等）。
#[derive(Debug, Clone)]
pub struct AiQueueRepository {
    pool: PgPool,
}

impl AiQueueRepository {
    /// 包装连接池。
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// 按主键读取。
    pub async fn get(&self, item_id: i32) -> HistoryResult<Option<AiQueueItem>> {
        let mut conn = self.pool.acquire().await?;
        get(&mut conn, item_id).await
    }

    /// 按失败历史读取。
    pub async fn get_by_history(&self, history_id: i32) -> HistoryResult<Option<AiQueueItem>> {
        let mut conn = self.pool.acquire().await?;
        get_by_history(&mut conn, history_id).await
    }

    /// 按主键升序列出指定状态（为空不过滤）的条目。
    pub async fn list_items(
        &self,
        statuses: &[String],
        since: Option<i32>,
        limit: i64,
    ) -> HistoryResult<Vec<AiQueueItem>> {
        let mut conn = self.pool.acquire().await?;
        let rows = sqlx::query(select_queue!(
            "WHERE (cardinality($1::varchar[]) = 0 OR status = ANY($1)) \
             AND ($2::integer IS NULL OR id > $2) ORDER BY id ASC LIMIT $3"
        ))
        .bind(statuses)
        .bind(since)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?;
        Ok(rows
            .iter()
            .map(|row| AiQueueRow::from_row(row).map(|r| r.item()))
            .collect::<Result<_, sqlx::Error>>()?)
    }

    /// 见 [`enqueue`]（独立短事务）。
    pub async fn enqueue(
        &self,
        history_id: i32,
        task_id: Option<&str>,
        settlement_revision: Option<i32>,
        origin: &str,
        now: &str,
    ) -> HistoryResult<(AiQueueItem, bool)> {
        let mut conn = self.pool.acquire().await?;
        enqueue(
            &mut conn,
            history_id,
            task_id,
            settlement_revision,
            origin,
            now,
        )
        .await
    }

    /// 见 [`claim`]（独立短事务）。
    #[allow(clippy::too_many_arguments)]
    pub async fn claim(
        &self,
        item_id: Option<i32>,
        limit: i64,
        owner: Option<&str>,
        now_text: &str,
        expires_text: &str,
        max_attempts: i32,
        token: &mut (dyn FnMut() -> String + Send),
    ) -> HistoryResult<ClaimOutcome> {
        let mut conn = self.pool.acquire().await?;
        claim(
            &mut conn,
            item_id,
            limit,
            owner,
            now_text,
            expires_text,
            max_attempts,
            token,
        )
        .await
    }

    /// 见 [`replay`]。
    pub async fn replay(
        &self,
        item_id: i32,
        idempotency_key: &str,
    ) -> HistoryResult<Option<Map<String, Value>>> {
        let mut conn = self.pool.acquire().await?;
        replay(&mut conn, item_id, idempotency_key).await
    }

    /// 见 [`settle`]（独立短事务）。
    pub async fn settle(
        &self,
        item_id: i32,
        claim_token: &str,
        idempotency_key: &str,
        settlement: &Settlement,
        resolution: impl FnOnce(&AiQueueItem) -> Map<String, Value>,
        now: &str,
    ) -> HistoryResult<Map<String, Value>> {
        let mut conn = self.pool.acquire().await?;
        settle(
            &mut conn,
            item_id,
            claim_token,
            idempotency_key,
            settlement,
            resolution,
            now,
        )
        .await
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    for (index, byte) in left.iter().enumerate() {
        diff |= usize::from(byte ^ right.get(index).copied().unwrap_or(0));
    }
    diff == 0
}
