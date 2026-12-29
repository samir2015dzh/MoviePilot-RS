//! `transferpending` 表的持久任务、租约与终态原语（Python `app/db/models/transferpending.py`）。
//!
//! 每个变更都是单条带条件的 SQL（CAS），以受影响行数判断竞争结果；租约时间是固定宽度的 UTC
//! 文本，按字符串比较。所有函数只在调用方给出的连接里执行，不提交。

use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};

use crate::error::HistoryResult;
use crate::py::{json_text, parse_json_text};

macro_rules! select_pending {
    ($tail:literal) => {
        concat!(
            "SELECT id, task_id, storage, src_path, created_at, state, updated_at, last_error, \
             input_version, planning_input::text AS planning_input, input_fingerprint, \
             checkpoint_version, checkpoint_payload::text AS checkpoint_payload, planned_at, \
             lease_owner, lease_token, lease_expires_at, heartbeat_at, attempt_count, execution_state, \
             execution_version, execution_payload::text AS execution_payload, execution_fingerprint, \
             retry_generation, retry_count, retry_due_at, retry_requested_by, retry_reason, \
             manual_identity_authorization::text AS manual_identity_authorization, settlement_revision, \
             terminal_history_id, manual_review_revision, reviewed_at, reviewed_by, review_reason, \
             review_decision FROM transferpending ",
            $tail
        )
    };
}

/// 一行持久整理任务。`json` 列保留原始文本（损坏的 JSON 也能读出身份与状态）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub struct PendingRow {
    pub id: i32,
    pub task_id: String,
    pub storage: String,
    pub src_path: String,
    pub created_at: Option<String>,
    pub state: String,
    pub updated_at: String,
    pub last_error: Option<String>,
    pub input_version: i32,
    pub planning_input: String,
    pub input_fingerprint: String,
    pub checkpoint_version: Option<i32>,
    pub checkpoint_payload: Option<String>,
    pub planned_at: Option<String>,
    pub lease_owner: Option<String>,
    pub lease_token: Option<String>,
    pub lease_expires_at: Option<String>,
    pub heartbeat_at: Option<String>,
    pub attempt_count: i32,
    pub execution_state: String,
    pub execution_version: Option<i32>,
    pub execution_payload: Option<String>,
    pub execution_fingerprint: Option<String>,
    pub retry_generation: i32,
    pub retry_count: i32,
    pub retry_due_at: Option<String>,
    pub retry_requested_by: Option<String>,
    pub retry_reason: Option<String>,
    pub manual_identity_authorization: Option<String>,
    pub settlement_revision: i32,
    pub terminal_history_id: Option<i32>,
    pub manual_review_revision: i32,
    pub reviewed_at: Option<String>,
    pub reviewed_by: Option<String>,
    pub review_reason: Option<String>,
    pub review_decision: Option<String>,
}

impl PendingRow {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            task_id: row.try_get("task_id")?,
            storage: row.try_get("storage")?,
            src_path: row.try_get("src_path")?,
            created_at: row.try_get("created_at")?,
            state: row.try_get("state")?,
            updated_at: row.try_get("updated_at")?,
            last_error: row.try_get("last_error")?,
            input_version: row.try_get("input_version")?,
            planning_input: row.try_get("planning_input")?,
            input_fingerprint: row.try_get("input_fingerprint")?,
            checkpoint_version: row.try_get("checkpoint_version")?,
            checkpoint_payload: row.try_get("checkpoint_payload")?,
            planned_at: row.try_get("planned_at")?,
            lease_owner: row.try_get("lease_owner")?,
            lease_token: row.try_get("lease_token")?,
            lease_expires_at: row.try_get("lease_expires_at")?,
            heartbeat_at: row.try_get("heartbeat_at")?,
            attempt_count: row.try_get("attempt_count")?,
            execution_state: row.try_get("execution_state")?,
            execution_version: row.try_get("execution_version")?,
            execution_payload: row.try_get("execution_payload")?,
            execution_fingerprint: row.try_get("execution_fingerprint")?,
            retry_generation: row.try_get("retry_generation")?,
            retry_count: row.try_get("retry_count")?,
            retry_due_at: row.try_get("retry_due_at")?,
            retry_requested_by: row.try_get("retry_requested_by")?,
            retry_reason: row.try_get("retry_reason")?,
            manual_identity_authorization: row.try_get("manual_identity_authorization")?,
            settlement_revision: row.try_get("settlement_revision")?,
            terminal_history_id: row.try_get("terminal_history_id")?,
            manual_review_revision: row.try_get("manual_review_revision")?,
            reviewed_at: row.try_get("reviewed_at")?,
            reviewed_by: row.try_get("reviewed_by")?,
            review_reason: row.try_get("review_reason")?,
            review_decision: row.try_get("review_decision")?,
        })
    }

    /// 解析后的人工身份修正授权（无法解析或为 `null` 时为 `None`）。
    #[must_use]
    pub fn manual_identity_authorization_value(&self) -> Option<Value> {
        parse_json_text(self.manual_identity_authorization.as_deref()).filter(|v| !v.is_null())
    }
}

/// `get_by_task_id`。
pub async fn get_by_task_id(
    conn: &mut PgConnection,
    task_id: &str,
) -> HistoryResult<Option<PendingRow>> {
    if task_id.is_empty() {
        return Ok(None);
    }
    let row = sqlx::query(select_pending!("WHERE task_id = $1 LIMIT 1"))
        .bind(task_id)
        .fetch_optional(conn)
        .await?;
    Ok(row.as_ref().map(PendingRow::from_row).transpose()?)
}

/// `get_by_identity`。
pub async fn get_by_identity(
    conn: &mut PgConnection,
    storage: &str,
    src_path: &str,
) -> HistoryResult<Option<PendingRow>> {
    if storage.is_empty() || src_path.is_empty() {
        return Ok(None);
    }
    let row = sqlx::query(select_pending!(
        "WHERE storage = $1 AND src_path = $2 LIMIT 1"
    ))
    .bind(storage)
    .bind(src_path)
    .fetch_optional(conn)
    .await?;
    Ok(row.as_ref().map(PendingRow::from_row).transpose()?)
}

/// `get_task_id_by_identity`：只取稳定任务标识，不解码规划 JSON。
pub async fn get_task_id_by_identity(
    conn: &mut PgConnection,
    storage: &str,
    src_path: &str,
) -> HistoryResult<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT task_id FROM transferpending WHERE storage = $1 AND src_path = $2",
    )
    .bind(storage)
    .bind(src_path)
    .fetch_optional(conn)
    .await?)
}

/// `has_torrent_tasks`：种子是否还有未成功结算的整理任务（成功结算会删除登记，所以剩下的任何状态都算）。
///
/// 没有记下载器的旧登记按同一哈希保守匹配；明确属于其他下载器的不算。`downloader` 为 `None` 时不限下载器。
pub async fn has_torrent_tasks(
    conn: &mut PgConnection,
    download_hash: &str,
    downloader: Option<&str>,
) -> HistoryResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM transferpending \
         WHERE planning_input #>> '{options,download_hash}' = $1 \
         AND ($2::text IS NULL OR planning_input #>> '{options,downloader}' = $2 \
              OR planning_input #>> '{options,downloader}' IS NULL))",
    )
    .bind(download_hash)
    .bind(downloader)
    .fetch_one(conn)
    .await?)
}

/// `stage_admit` 的参数。
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct Admission {
    pub task_id: String,
    pub storage: String,
    pub src_path: String,
    pub state: String,
    pub now_time: String,
    pub input_version: i32,
    pub planning_input: Value,
    pub input_fingerprint: String,
}

/// `stage_admit`：相同存储与路径已存在时返回原记录，否则插入新任务；参数缺失时为 `None`。
pub async fn stage_admit(
    conn: &mut PgConnection,
    admission: &Admission,
) -> HistoryResult<Option<PendingRow>> {
    let empty_input = match &admission.planning_input {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::String(text) => text.is_empty(),
        Value::Bool(flag) => !flag,
        Value::Number(number) => number.as_f64() == Some(0.0),
    };
    if admission.task_id.is_empty()
        || admission.storage.is_empty()
        || admission.src_path.is_empty()
        || admission.state.is_empty()
        || empty_input
        || admission.input_fingerprint.is_empty()
    {
        return Ok(None);
    }
    if let Some(existing) =
        get_by_identity(&mut *conn, &admission.storage, &admission.src_path).await?
    {
        return Ok(Some(existing));
    }
    sqlx::query(
        "INSERT INTO transferpending (task_id, storage, src_path, created_at, state, updated_at, \
         input_version, planning_input, input_fingerprint, attempt_count, execution_state, \
         retry_generation, retry_count, settlement_revision, manual_review_revision) \
         VALUES ($1, $2, $3, $4, $5, $4, $6, $7::json, $8, 0, 'not_started', 0, 0, 0, 0)",
    )
    .bind(&admission.task_id)
    .bind(&admission.storage)
    .bind(&admission.src_path)
    .bind(&admission.now_time)
    .bind(&admission.state)
    .bind(admission.input_version)
    .bind(json_text(Some(&admission.planning_input)))
    .bind(&admission.input_fingerprint)
    .execute(&mut *conn)
    .await?;
    get_by_task_id(conn, &admission.task_id).await
}

/// 候选游标：规范登记时间（`coalesce(created_at, '')`）与主键。
pub type ClaimCursor = (String, i32);

/// `list_claimable_candidates`：按稳定游标列出未租用或租约已过期、且执行状态可接管的任务。
///
/// 官方版留下的音乐任务不列出：Rust 版恢复不了它们，每轮都重试还会占满名额，挡住后面的任务。
///
/// 返回候选不等于取得租约，调用方必须继续执行 [`claim_task`] 并以受影响行数决定胜负。`skip` 里的任务不列出。
pub async fn list_claimable_candidates(
    conn: &mut PgConnection,
    states: &[String],
    now_time: &str,
    limit: i64,
    after: Option<&ClaimCursor>,
    skip: &[String],
) -> HistoryResult<Vec<(String, String, i32)>> {
    if states.is_empty() || now_time.is_empty() || limit <= 0 {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT task_id, coalesce(created_at, '') AS cursor_created_at, id FROM transferpending \
         WHERE state = ANY($1) \
         AND execution_state IN ('not_started', 'running', 'retry_wait', 'settling') \
         AND (execution_state != 'retry_wait' OR (retry_due_at IS NOT NULL AND retry_due_at <= $2)) \
         AND (lease_token IS NULL OR lease_expires_at IS NULL OR lease_expires_at <= $2) \
         AND coalesce(planning_input->>'media_type', '') <> '音乐' \
         AND coalesce(planning_input#>>'{mediainfo,type}', '') <> '音乐' \
         AND coalesce(planning_input#>>'{options,_meta_kind}', '') <> 'MetaMusic' \
         AND ($4::boolean IS NOT TRUE OR coalesce(created_at, '') > $5 \
              OR (coalesce(created_at, '') = $5 AND id > $6)) \
         AND task_id <> ALL($7) \
         ORDER BY coalesce(created_at, '') ASC, id ASC LIMIT $3",
    )
    .bind(states)
    .bind(now_time)
    .bind(limit)
    .bind(after.is_some())
    .bind(after.map(|(created, _)| created.clone()).unwrap_or_default())
    .bind(after.map_or(0, |(_, id)| *id))
    .bind(skip)
    .fetch_all(conn)
    .await?;
    rows.iter()
        .map(|row| {
            Ok((
                row.try_get::<String, _>("task_id")?,
                row.try_get::<String, _>("cursor_created_at")?,
                row.try_get::<i32, _>("id")?,
            ))
        })
        .collect::<Result<_, sqlx::Error>>()
        .map_err(Into::into)
}

/// `claim_task` 的参数。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct ClaimRequest {
    pub task_id: String,
    pub states: Vec<String>,
    pub owner_id: String,
    pub lease_token: String,
    pub now_time: String,
    pub lease_expires_at: String,
    pub updated_at: String,
}

/// `claim_task`：以未租用或租约已过期为条件原子取得租约；返回 1 表示赢得竞争。
pub async fn claim_task(conn: &mut PgConnection, request: &ClaimRequest) -> HistoryResult<u64> {
    if request.task_id.is_empty()
        || request.states.is_empty()
        || request.owner_id.is_empty()
        || request.lease_token.is_empty()
        || request.now_time.is_empty()
        || request.lease_expires_at.is_empty()
        || request.updated_at.is_empty()
    {
        return Ok(0);
    }
    Ok(sqlx::query(
        "UPDATE transferpending SET lease_owner = $3, lease_token = $4, lease_expires_at = $5, \
         heartbeat_at = $6, attempt_count = transferpending.attempt_count + 1, updated_at = $7 \
         WHERE task_id = $1 AND state = ANY($2) \
         AND execution_state IN ('not_started', 'running', 'retry_wait', 'settling') \
         AND (execution_state != 'retry_wait' OR (retry_due_at IS NOT NULL AND retry_due_at <= $6)) \
         AND (lease_token IS NULL OR lease_expires_at IS NULL OR lease_expires_at <= $6)",
    )
    .bind(&request.task_id)
    .bind(&request.states)
    .bind(&request.owner_id)
    .bind(&request.lease_token)
    .bind(&request.lease_expires_at)
    .bind(&request.now_time)
    .bind(&request.updated_at)
    .execute(conn)
    .await?
    .rows_affected())
}

/// `heartbeat`：仅以当前且未过期的令牌延长租约。
pub async fn heartbeat(
    conn: &mut PgConnection,
    task_id: &str,
    lease_token: &str,
    now_time: &str,
    lease_expires_at: &str,
) -> HistoryResult<u64> {
    if [task_id, lease_token, now_time, lease_expires_at]
        .iter()
        .any(|v| v.is_empty())
    {
        return Ok(0);
    }
    Ok(sqlx::query(
        "UPDATE transferpending SET lease_expires_at = $4, heartbeat_at = $3 WHERE task_id = $1 \
         AND lease_token = $2 AND lease_expires_at IS NOT NULL AND lease_expires_at > $3",
    )
    .bind(task_id)
    .bind(lease_token)
    .bind(now_time)
    .bind(lease_expires_at)
    .execute(conn)
    .await?
    .rows_affected())
}

/// 一次续期全部仍有效的租约，返回续上的任务。
pub async fn heartbeat_many(
    conn: &mut PgConnection,
    leases: &[(String, String)],
    now_time: &str,
    lease_expires_at: &str,
) -> HistoryResult<Vec<String>> {
    let (tasks, tokens): (Vec<&str>, Vec<&str>) =
        leases.iter().map(|(t, l)| (t.as_str(), l.as_str())).unzip();
    Ok(sqlx::query_scalar(
        "UPDATE transferpending p SET lease_expires_at = $4, heartbeat_at = $3 \
         FROM unnest($1::text[], $2::text[]) AS held(task_id, lease_token) \
         WHERE p.task_id = held.task_id AND p.lease_token = held.lease_token \
         AND p.lease_expires_at IS NOT NULL AND p.lease_expires_at > $3 RETURNING p.task_id",
    )
    .bind(tasks)
    .bind(tokens)
    .bind(now_time)
    .bind(lease_expires_at)
    .fetch_all(conn)
    .await?)
}

/// `release_claim`：仅以当前且未过期的令牌释放租约并保存本次错误。
pub async fn release_claim(
    conn: &mut PgConnection,
    task_id: &str,
    lease_token: &str,
    error: Option<&str>,
    now_time: &str,
    updated_at: &str,
) -> HistoryResult<u64> {
    if [task_id, lease_token, now_time, updated_at]
        .iter()
        .any(|v| v.is_empty())
    {
        return Ok(0);
    }
    Ok(sqlx::query(
        "UPDATE transferpending SET lease_owner = NULL, lease_token = NULL, lease_expires_at = NULL, \
         heartbeat_at = NULL, last_error = $3, updated_at = $5 WHERE task_id = $1 AND lease_token = $2 \
         AND lease_expires_at IS NOT NULL AND lease_expires_at > $4",
    )
    .bind(task_id)
    .bind(lease_token)
    .bind(error)
    .bind(now_time)
    .bind(updated_at)
    .execute(conn)
    .await?
    .rows_affected())
}

/// `record_projection_failure`：没有有效租约且诊断变化时记录恢复投影损坏。
pub async fn record_projection_failure(
    conn: &mut PgConnection,
    task_id: &str,
    states: &[String],
    error: &str,
    now_time: &str,
    updated_at: &str,
) -> HistoryResult<u64> {
    if task_id.is_empty()
        || states.is_empty()
        || error.is_empty()
        || now_time.is_empty()
        || updated_at.is_empty()
    {
        return Ok(0);
    }
    Ok(sqlx::query(
        "UPDATE transferpending SET last_error = $3, updated_at = $5 WHERE task_id = $1 \
         AND state = ANY($2) \
         AND (lease_token IS NULL OR lease_expires_at IS NULL OR lease_expires_at <= $4) \
         AND last_error IS DISTINCT FROM $3",
    )
    .bind(task_id)
    .bind(states)
    .bind(error)
    .bind(now_time)
    .bind(updated_at)
    .execute(conn)
    .await?
    .rows_affected())
}

/// `_clear_inactive_claim`：以原执行状态与租约到期 CAS 取得用户恢复权（清除过期租约）。
pub async fn clear_inactive_claim(
    conn: &mut PgConnection,
    task_id: &str,
    execution_state: &str,
    now_utc: &str,
) -> HistoryResult<bool> {
    let updated = sqlx::query(
        "UPDATE transferpending SET lease_owner = NULL, lease_token = NULL, lease_expires_at = NULL, \
         heartbeat_at = NULL WHERE task_id = $1 AND execution_state = $2 \
         AND (lease_token IS NULL OR lease_expires_at IS NULL OR lease_expires_at <= $3)",
    )
    .bind(task_id)
    .bind(execution_state)
    .bind(now_utc)
    .execute(conn)
    .await?
    .rows_affected();
    Ok(updated == 1)
}

/// `delete_terminal_failure`：只删除仍与指定失败历史精确绑定、无租约的失败终态任务。
pub async fn delete_terminal_failure(
    conn: &mut PgConnection,
    task_id: &str,
    history_id: i32,
    settlement_revision: i32,
) -> HistoryResult<u64> {
    if task_id.is_empty() || history_id <= 0 || settlement_revision <= 0 {
        return Ok(0);
    }
    Ok(sqlx::query(
        "DELETE FROM transferpending WHERE transferpending.task_id = $1 \
         AND transferpending.execution_state = 'failed' AND transferpending.terminal_history_id = $2 \
         AND transferpending.settlement_revision = $3 AND transferpending.lease_owner IS NULL \
         AND transferpending.lease_token IS NULL AND (EXISTS (SELECT transferhistory.id FROM \
         transferhistory WHERE transferhistory.id = $2 AND transferhistory.transfer_task_id = \
         transferpending.task_id AND transferhistory.transfer_settlement_revision = \
         transferpending.settlement_revision))",
    )
    .bind(task_id)
    .bind(history_id)
    .bind(settlement_revision)
    .execute(conn)
    .await?
    .rows_affected())
}

/// `delete_terminal_success`：以执行指纹、结算版本与当前租约 CAS 删除已成功结算的任务。
pub async fn delete_terminal_success(
    conn: &mut PgConnection,
    task_id: &str,
    lease_token: &str,
    execution_fingerprint: &str,
    expected_revision: i32,
    now_utc: &str,
) -> HistoryResult<u64> {
    Ok(sqlx::query(
        "DELETE FROM transferpending WHERE task_id = $1 AND execution_state = 'settling' \
         AND execution_fingerprint = $3 AND settlement_revision = $4 AND lease_token = $2 \
         AND lease_expires_at IS NOT NULL AND lease_expires_at > $5",
    )
    .bind(task_id)
    .bind(lease_token)
    .bind(execution_fingerprint)
    .bind(expected_revision)
    .bind(now_utc)
    .execute(conn)
    .await?
    .rows_affected())
}

/// `delete_inactive_for_replacement`：为显式重做删除无有效租约且无真实历史绑定的旧任务。
pub async fn delete_inactive_for_replacement(
    conn: &mut PgConnection,
    task_id: &str,
    storage: &str,
    src_path: &str,
    now_time: &str,
) -> HistoryResult<u64> {
    if [task_id, storage, src_path, now_time]
        .iter()
        .any(|v| v.is_empty())
    {
        return Ok(0);
    }
    Ok(sqlx::query(
        "DELETE FROM transferpending WHERE transferpending.task_id = $1 \
         AND transferpending.storage = $2 AND transferpending.src_path = $3 \
         AND (transferpending.lease_token IS NULL OR transferpending.lease_expires_at IS NULL \
              OR transferpending.lease_expires_at <= $4) \
         AND NOT (EXISTS (SELECT transferhistory.id FROM transferhistory WHERE \
              transferhistory.transfer_task_id = transferpending.task_id \
              OR transferhistory.id = transferpending.terminal_history_id))",
    )
    .bind(task_id)
    .bind(storage)
    .bind(src_path)
    .bind(now_time)
    .execute(conn)
    .await?
    .rows_affected())
}

/// 未开始外部步骤的任务（`_unstarted_cancel_filters`）：执行中、等待结算与人工复核的都不算。
const UNSTARTED: &str = "transferpending.state IN ('accepted', 'provider_pending', 'planned') \
     AND (transferpending.execution_state = 'not_started' \
          OR (transferpending.state = 'accepted' AND transferpending.execution_state = 'retry_wait' \
              AND transferpending.checkpoint_version IS NULL \
              AND transferpending.checkpoint_payload IS NULL AND transferpending.planned_at IS NULL)) \
     AND transferpending.execution_version IS NULL AND transferpending.execution_payload IS NULL \
     AND transferpending.execution_fingerprint IS NULL AND transferpending.settlement_revision = 0 \
     AND transferpending.terminal_history_id IS NULL AND transferpending.manual_review_revision = 0 \
     AND NOT (EXISTS (SELECT 1 FROM transferexecutionstep WHERE \
              transferexecutionstep.task_id = transferpending.task_id)) \
     AND NOT (EXISTS (SELECT 1 FROM transferhistory WHERE \
              transferhistory.transfer_task_id = transferpending.task_id))";

/// 没有有效租约的任务（`$1` 为当前时间）。
const UNCLAIMED: &str = "transferpending.lease_token IS NULL \
     OR transferpending.lease_expires_at IS NULL OR transferpending.lease_expires_at <= $1";

/// 被取消的登记：任务标识与删除时的租约令牌。
pub type CancelledTask = (String, Option<String>);

/// `cancel_unstarted_by_identity`：删除指定源文件的未开始任务。
///
/// 只删除没有有效租约或由 `owner_id` 持有的任务，其他进程正在处理的不动。
pub async fn cancel_unstarted_by_identity(
    conn: &mut PgConnection,
    storage: &str,
    src_path: &str,
    owner_id: &str,
    now_time: &str,
) -> HistoryResult<Vec<CancelledTask>> {
    if [storage, src_path, now_time].iter().any(|v| v.is_empty()) {
        return Ok(Vec::new());
    }
    let sql = format!(
        "DELETE FROM transferpending WHERE ({UNCLAIMED} OR transferpending.lease_owner = $2) \
         AND transferpending.storage = $3 AND transferpending.src_path = $4 AND {UNSTARTED} \
         RETURNING task_id, lease_token"
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(now_time)
        .bind(owner_id)
        .bind(storage)
        .bind(src_path)
        .fetch_all(conn)
        .await?)
}

/// `cancel_all_unstarted`：删除全部未开始的任务，租约条件同 [`cancel_unstarted_by_identity`]。
pub async fn cancel_all_unstarted(
    conn: &mut PgConnection,
    owner_id: &str,
    now_time: &str,
) -> HistoryResult<Vec<CancelledTask>> {
    if now_time.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "DELETE FROM transferpending WHERE ({UNCLAIMED} OR transferpending.lease_owner = $2) \
         AND {UNSTARTED} RETURNING task_id, lease_token"
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(now_time)
        .bind(owner_id)
        .fetch_all(conn)
        .await?)
}

/// `count_unclaimed_unstarted`：没有有效租约的未开始任务数。
pub async fn count_unclaimed_unstarted(
    conn: &mut PgConnection,
    now_time: &str,
) -> HistoryResult<i64> {
    if now_time.is_empty() {
        return Ok(0);
    }
    let sql = format!("SELECT count(*) FROM transferpending WHERE ({UNCLAIMED}) AND {UNSTARTED}");
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(now_time)
        .fetch_one(conn)
        .await?)
}

/// 按主键删除一行任务（ORM `session.delete(pending)`）。
pub async fn delete_by_id(conn: &mut PgConnection, id: i32) -> HistoryResult<u64> {
    Ok(sqlx::query("DELETE FROM transferpending WHERE id = $1")
        .bind(id)
        .execute(conn)
        .await?
        .rows_affected())
}
