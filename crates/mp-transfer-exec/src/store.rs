//! 执行步骤与任务执行列的 CAS 原语（Python `app/db/models/transferexecutionstep.py` 的步骤推进，
//! `app/db/models/transferpending.py` 的 `stage_execution_running`、`defer_execution`、
//! `mark_execution_manual_review`、`checkpoint_execution`、`checkpoint_exhausted_failure`、
//! `request_execution_retry`、`resolve_manual_review`、`stage_terminal_failure`、
//! `isolate_unhandled_failure`）。
//!
//! 每个变更都是单条带条件的 SQL，以受影响行数判断竞争结果；只在调用方给出的连接里执行，不提交。
//! `json` 列按 Python `json.dumps` 默认格式写入；Python 显式写入 `None` 的位置写 JSON `null`。

use mp_history::py::{json_text, parse_json_text};
use mp_history::step::{self, StepRow};
use serde_json::Value;
use sqlx::PgConnection;

use crate::error::ExecResult;

/// 关联任务仍持有当前有效租约的谓词（步骤 CAS 的 `_active_lease_exists`）。
const ACTIVE_LEASE: &str = "EXISTS (SELECT transferpending.id FROM transferpending WHERE \
     transferpending.task_id = $1 AND transferpending.lease_token = $2 AND \
     transferpending.lease_expires_at IS NOT NULL AND transferpending.lease_expires_at > $3 AND \
     (transferpending.execution_state = 'running' OR transferpending.execution_state = 'not_started'))";

/// 一行步骤及解析后的 JSON。
#[derive(Debug, Clone, PartialEq)]
pub struct StoredStep {
    /// 原始行。
    pub row: StepRow,
    /// 意图参数（无法解析时为 `null`）。
    pub intent: Value,
    /// 结果证据（SQL `NULL` 或 JSON `null` 为 `None`）。
    pub result: Option<Value>,
}

impl StoredStep {
    /// 由原始行解析。
    #[must_use]
    pub fn from_row(row: StepRow) -> Self {
        let intent = parse_json_text(Some(&row.intent_payload)).unwrap_or(Value::Null);
        let result = parse_json_text(row.result_payload.as_deref()).filter(|v| !v.is_null());
        Self {
            row,
            intent,
            result,
        }
    }
}

/// 读取任务全部步骤（按序号）。
pub async fn list_steps(conn: &mut PgConnection, task_id: &str) -> ExecResult<Vec<StoredStep>> {
    Ok(step::list_by_task_id(conn, task_id)
        .await?
        .into_iter()
        .map(StoredStep::from_row)
        .collect())
}

/// 按操作标识读取步骤。
pub async fn get_step(
    conn: &mut PgConnection,
    operation_id: &str,
) -> ExecResult<Option<StoredStep>> {
    Ok(step::get_by_operation_id(conn, operation_id)
        .await?
        .map(StoredStep::from_row))
}

/// `stage_prepare` 的参数。
#[derive(Debug, Clone, Copy)]
#[allow(missing_docs)]
pub struct PrepareStep<'a> {
    pub task_id: &'a str,
    pub operation_id: &'a str,
    pub checkpoint_fingerprint: &'a str,
    pub ordinal: i64,
    pub phase: &'a str,
    pub kind: &'a str,
    pub intent_version: i32,
    pub intent_payload: &'a Value,
    pub now_time: &'a str,
}

/// `stage_prepare`：暂存尚未执行的稳定步骤意图。
pub async fn stage_prepare(conn: &mut PgConnection, step: &PrepareStep<'_>) -> ExecResult<()> {
    sqlx::query(
        "INSERT INTO transferexecutionstep (task_id, operation_id, checkpoint_fingerprint, ordinal, phase, \
         kind, state, attempt_count, intent_version, intent_payload, prepared_at, updated_at) VALUES \
         ($1, $2, $3, $4, $5, $6, 'prepared', 0, $7, $8::json, $9, $9)",
    )
    .bind(step.task_id)
    .bind(step.operation_id)
    .bind(step.checkpoint_fingerprint)
    .bind(i32::try_from(step.ordinal).unwrap_or(i32::MAX))
    .bind(step.phase)
    .bind(step.kind)
    .bind(step.intent_version)
    .bind(json_text(Some(step.intent_payload)))
    .bind(step.now_time)
    .execute(conn)
    .await?;
    Ok(())
}

/// 步骤 CAS 的公共身份参数。
#[derive(Debug, Clone, Copy)]
#[allow(missing_docs)]
pub struct StepFence<'a> {
    pub task_id: &'a str,
    pub lease_token: &'a str,
    pub operation_id: &'a str,
    pub now_utc: &'a str,
    pub updated_at: &'a str,
}

async fn execute(conn: &mut PgConnection, sql: String, binds: Binds<'_>) -> ExecResult<u64> {
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for value in binds.0 {
        query = match value {
            Bind::Text(text) => query.bind(text),
            Bind::OptText(text) => query.bind(text),
            Bind::OptInt(value) => query.bind(value),
            Bind::Int(value) => query.bind(value),
        };
    }
    Ok(query.execute(conn).await?.rows_affected())
}

enum Bind<'a> {
    Text(&'a str),
    OptText(Option<String>),
    OptInt(Option<i32>),
    Int(i32),
}

struct Binds<'a>(Vec<Bind<'a>>);

impl<'a> StepFence<'a> {
    fn binds(&self) -> Vec<Bind<'a>> {
        vec![
            Bind::Text(self.task_id),
            Bind::Text(self.lease_token),
            Bind::Text(self.now_utc),
            Bind::Text(self.operation_id),
            Bind::Text(self.updated_at),
        ]
    }
}

/// `start_attempt`：以有效租约把 PREPARED 步骤推进为 STARTED。
pub async fn start_attempt(
    conn: &mut PgConnection,
    fence: &StepFence<'_>,
    attempt_token: &str,
) -> ExecResult<u64> {
    let mut binds = fence.binds();
    binds.push(Bind::Text(attempt_token));
    execute(
        conn,
        format!(
            "UPDATE transferexecutionstep SET state = 'started', attempt_token = $6, \
             attempt_count = transferexecutionstep.attempt_count + 1, started_at = $5, completed_at = NULL, \
             last_error = NULL, updated_at = $5 WHERE transferexecutionstep.task_id = $1 AND \
             transferexecutionstep.operation_id = $4 AND transferexecutionstep.state = 'prepared' AND \
             transferexecutionstep.attempt_token IS NULL AND {ACTIVE_LEASE}"
        ),
        Binds(binds),
    )
    .await
}

/// `restart_after_not_applied`：以未发生证据与旧尝试令牌重启遗留 STARTED 步骤。
pub async fn restart_after_not_applied(
    conn: &mut PgConnection,
    fence: &StepFence<'_>,
    previous_attempt_token: &str,
    attempt_token: &str,
    result_version: i32,
    result_payload: &Value,
) -> ExecResult<u64> {
    let mut binds = fence.binds();
    binds.push(Bind::Text(previous_attempt_token));
    binds.push(Bind::Text(attempt_token));
    binds.push(Bind::Int(result_version));
    binds.push(Bind::OptText(json_text(Some(result_payload))));
    execute(
        conn,
        format!(
            "UPDATE transferexecutionstep SET attempt_token = $7, \
             attempt_count = transferexecutionstep.attempt_count + 1, result_version = $8, \
             result_payload = $9::json, started_at = $5, completed_at = NULL, last_error = NULL, \
             updated_at = $5 WHERE transferexecutionstep.task_id = $1 AND \
             transferexecutionstep.operation_id = $4 AND transferexecutionstep.state = 'started' AND \
             transferexecutionstep.attempt_token = $6 AND {ACTIVE_LEASE}"
        ),
        Binds(binds),
    )
    .await
}

/// `resume_failed_attempt`：以重试调度的新租约恢复 FAILED 步骤并保留失败证据。
pub async fn resume_failed_attempt(
    conn: &mut PgConnection,
    fence: &StepFence<'_>,
    attempt_token: &str,
) -> ExecResult<u64> {
    let mut binds = fence.binds();
    binds.push(Bind::Text(attempt_token));
    execute(
        conn,
        format!(
            "UPDATE transferexecutionstep SET state = 'started', attempt_token = $6, \
             attempt_count = transferexecutionstep.attempt_count + 1, started_at = $5, completed_at = NULL, \
             updated_at = $5 WHERE transferexecutionstep.task_id = $1 AND \
             transferexecutionstep.operation_id = $4 AND transferexecutionstep.state = 'failed' AND \
             transferexecutionstep.attempt_token IS NULL AND {ACTIVE_LEASE}"
        ),
        Binds(binds),
    )
    .await
}

/// `complete_attempt`：以租约与尝试双 CAS 提交成功证据。
pub async fn complete_attempt(
    conn: &mut PgConnection,
    fence: &StepFence<'_>,
    attempt_token: &str,
    result_version: i32,
    result_payload: &Value,
) -> ExecResult<u64> {
    let mut binds = fence.binds();
    binds.push(Bind::Text(attempt_token));
    binds.push(Bind::Int(result_version));
    binds.push(Bind::OptText(json_text(Some(result_payload))));
    execute(
        conn,
        format!(
            "UPDATE transferexecutionstep SET state = 'succeeded', attempt_token = NULL, result_version = $7, \
             result_payload = $8::json, last_error = NULL, completed_at = $5, updated_at = $5 WHERE \
             transferexecutionstep.task_id = $1 AND transferexecutionstep.operation_id = $4 AND \
             transferexecutionstep.state = 'started' AND transferexecutionstep.attempt_token = $6 AND \
             {ACTIVE_LEASE}"
        ),
        Binds(binds),
    )
    .await
}

/// 可选证据（版本与内容同时存在或同时缺失）。`None` 时 Python 写入 JSON `null`。
fn evidence_binds<'a>(evidence: Option<(i32, &Value)>) -> [Bind<'a>; 2] {
    match evidence {
        Some((version, payload)) => [
            Bind::OptInt(Some(version)),
            Bind::OptText(json_text(Some(payload))),
        ],
        None => [
            Bind::OptInt(None),
            Bind::OptText(json_text(Some(&Value::Null))),
        ],
    }
}

/// `fail_attempt`：以租约与尝试双 CAS 提交已知失败证据。
pub async fn fail_attempt(
    conn: &mut PgConnection,
    fence: &StepFence<'_>,
    attempt_token: &str,
    error: &str,
    evidence: Option<(i32, &Value)>,
) -> ExecResult<u64> {
    let mut binds = fence.binds();
    binds.push(Bind::Text(attempt_token));
    binds.push(Bind::Text(error));
    binds.extend(evidence_binds(evidence));
    execute(
        conn,
        format!(
            "UPDATE transferexecutionstep SET state = 'failed', attempt_token = NULL, result_version = $8, \
             result_payload = $9::json, last_error = $7, completed_at = $5, updated_at = $5 WHERE \
             transferexecutionstep.task_id = $1 AND transferexecutionstep.operation_id = $4 AND \
             transferexecutionstep.state = 'started' AND transferexecutionstep.attempt_token = $6 AND \
             {ACTIVE_LEASE}"
        ),
        Binds(binds),
    )
    .await
}

/// `mark_manual_review`：以当前尝试身份隔离外部结果不可判定的步骤。
pub async fn mark_manual_review(
    conn: &mut PgConnection,
    fence: &StepFence<'_>,
    attempt_token: Option<&str>,
    error: &str,
    evidence: Option<(i32, &Value)>,
) -> ExecResult<u64> {
    let mut binds = fence.binds();
    binds.push(Bind::Text(error));
    binds.extend(evidence_binds(evidence));
    let attempt = match attempt_token {
        Some(token) => {
            binds.push(Bind::Text(token));
            "transferexecutionstep.attempt_token = $9"
        }
        None => "transferexecutionstep.attempt_token IS NULL",
    };
    execute(
        conn,
        format!(
            "UPDATE transferexecutionstep SET state = 'manual_review', attempt_token = NULL, \
             result_version = $7, result_payload = $8::json, last_error = $6, completed_at = $5, \
             updated_at = $5 WHERE transferexecutionstep.task_id = $1 AND \
             transferexecutionstep.operation_id = $4 AND transferexecutionstep.state IN \
             ('prepared', 'started', 'failed') AND {attempt} AND {ACTIVE_LEASE}"
        ),
        Binds(binds),
    )
    .await
}

/// `resolve_manual_review`（步骤）：任务同为无租约人工态时提交判定。
pub async fn resolve_step_manual_review(
    conn: &mut PgConnection,
    task_id: &str,
    operation_id: &str,
    target_state: &str,
    reason: &str,
    result: Option<(i32, &Value)>,
    updated_at: &str,
) -> ExecResult<u64> {
    if target_state != "failed" && target_state != "succeeded" {
        return Ok(0);
    }
    let [version, payload] = evidence_binds(result);
    execute(
        conn,
        "UPDATE transferexecutionstep SET state = $3, result_version = $4, result_payload = $5::json, \
         last_error = $6, completed_at = $7, updated_at = $7 WHERE transferexecutionstep.task_id = $1 \
         AND transferexecutionstep.operation_id = $2 AND transferexecutionstep.state = 'manual_review' AND \
         transferexecutionstep.attempt_token IS NULL AND (EXISTS (SELECT transferpending.id FROM \
         transferpending WHERE transferpending.task_id = $1 AND transferpending.execution_state = \
         'manual_review' AND transferpending.lease_token IS NULL AND transferpending.lease_owner IS NULL))"
            .to_owned(),
        Binds(vec![
            Bind::Text(task_id),
            Bind::Text(operation_id),
            Bind::Text(target_state),
            version,
            payload,
            Bind::OptText((target_state == "failed").then(|| reason.to_owned())),
            Bind::Text(updated_at),
        ]),
    )
    .await
}

/// 复核凭据步骤的状态与错误（`_stage_unhandled_review` 的 ORM 属性赋值）。
pub async fn set_review_step(
    conn: &mut PgConnection,
    operation_id: &str,
    error: &str,
    updated_at: &str,
) -> ExecResult<u64> {
    execute(
        conn,
        "UPDATE transferexecutionstep SET state = 'manual_review', last_error = $2, updated_at = $3 \
         WHERE operation_id = $1"
            .to_owned(),
        Binds(vec![
            Bind::Text(operation_id),
            Bind::Text(error),
            Bind::Text(updated_at),
        ]),
    )
    .await
}

/// 任务执行列 CAS 的公共身份。
#[derive(Debug, Clone, Copy)]
#[allow(missing_docs)]
pub struct PendingFence<'a> {
    pub task_id: &'a str,
    pub lease_token: &'a str,
    pub now_utc: &'a str,
    pub updated_at: &'a str,
}

/// 计划状态与有效租约的公共谓词（`$1` 任务、`$2` 租约、`$3` 当前 UTC）。
const PLANNED_LEASE: &str = "task_id = $1 AND state IN ('planned', 'provider_pending') AND \
     checkpoint_version IS NOT NULL AND checkpoint_payload IS NOT NULL AND planned_at IS NOT NULL AND \
     lease_token = $2 AND lease_expires_at IS NOT NULL AND lease_expires_at > $3";

impl<'a> PendingFence<'a> {
    fn binds(&self) -> Vec<Bind<'a>> {
        vec![
            Bind::Text(self.task_id),
            Bind::Text(self.lease_token),
            Bind::Text(self.now_utc),
            Bind::Text(self.updated_at),
        ]
    }

    fn complete(&self) -> bool {
        !self.task_id.is_empty()
            && !self.lease_token.is_empty()
            && !self.now_utc.is_empty()
            && !self.updated_at.is_empty()
    }
}

/// `stage_execution_running`：以有效租约与完整冻结计划推进或保持 `running`。
pub async fn stage_execution_running(
    conn: &mut PgConnection,
    fence: &PendingFence<'_>,
    admission_state: &str,
    checkpoint_version: i32,
    checkpoint_payload: &Value,
) -> ExecResult<u64> {
    if !fence.complete()
        || admission_state.is_empty()
        || checkpoint_version == 0
        || !crate::identity::py_truthy(Some(checkpoint_payload))
    {
        return Ok(0);
    }
    let mut binds = fence.binds();
    binds.push(Bind::Text(admission_state));
    binds.push(Bind::Int(checkpoint_version));
    binds.push(Bind::OptText(json_text(Some(checkpoint_payload))));
    execute(
        conn,
        "UPDATE transferpending SET execution_state = 'running', retry_due_at = NULL, last_error = NULL, \
         updated_at = $4 WHERE transferpending.task_id = $1 AND transferpending.state = $5 AND \
         transferpending.state IN ('planned', 'provider_pending') AND transferpending.checkpoint_version = $6 \
         AND CAST(transferpending.checkpoint_payload AS JSONB) = CAST($7::json AS JSONB) AND \
         transferpending.planned_at IS NOT NULL AND transferpending.lease_token = $2 AND \
         transferpending.lease_expires_at IS NOT NULL AND transferpending.lease_expires_at > $3 AND \
         transferpending.execution_state IN ('not_started', 'running', 'retry_wait')"
            .to_owned(),
        Binds(binds),
    )
    .await
}

/// `defer_execution`：进入 `retry_wait` 并原子释放租约。
pub async fn defer_execution(
    conn: &mut PgConnection,
    fence: &PendingFence<'_>,
    error: &str,
    retry_due_at: &str,
) -> ExecResult<u64> {
    if !fence.complete() || error.is_empty() || retry_due_at.is_empty() {
        return Ok(0);
    }
    let mut binds = fence.binds();
    binds.push(Bind::Text(error));
    binds.push(Bind::Text(retry_due_at));
    execute(
        conn,
        format!(
            "UPDATE transferpending SET execution_state = 'retry_wait', \
             retry_generation = transferpending.retry_generation + 1, \
             retry_count = transferpending.retry_count + 1, retry_due_at = $6, lease_owner = NULL, \
             lease_token = NULL, lease_expires_at = NULL, heartbeat_at = NULL, last_error = $5, \
             updated_at = $4 WHERE {PLANNED_LEASE} AND execution_state = 'running'"
        ),
        Binds(binds),
    )
    .await
}

/// `mark_execution_manual_review`：隔离结果未知的任务并释放自动调度租约。
pub async fn mark_execution_manual_review(
    conn: &mut PgConnection,
    fence: &PendingFence<'_>,
    error: &str,
) -> ExecResult<u64> {
    if !fence.complete() || error.is_empty() {
        return Ok(0);
    }
    let mut binds = fence.binds();
    binds.push(Bind::Text(error));
    execute(
        conn,
        format!(
            "UPDATE transferpending SET execution_state = 'manual_review', lease_owner = NULL, \
             lease_token = NULL, lease_expires_at = NULL, heartbeat_at = NULL, last_error = $5, \
             updated_at = $4 WHERE {PLANNED_LEASE} AND execution_state IN \
             ('not_started', 'running', 'retry_wait')"
        ),
        Binds(binds),
    )
    .await
}

/// 执行检查点列。
#[derive(Debug, Clone, Copy)]
#[allow(missing_docs)]
pub struct ExecutionColumns<'a> {
    pub version: i32,
    pub payload: &'a Value,
    pub fingerprint: &'a str,
}

/// `checkpoint_execution`：保存可重放执行检查点并进入 `settling`。
pub async fn checkpoint_execution(
    conn: &mut PgConnection,
    fence: &PendingFence<'_>,
    execution: &ExecutionColumns<'_>,
) -> ExecResult<u64> {
    if !fence.complete()
        || execution.version == 0
        || !crate::identity::py_truthy(Some(execution.payload))
        || execution.fingerprint.is_empty()
    {
        return Ok(0);
    }
    stage_settling(conn, fence, execution, None).await
}

/// `checkpoint_exhausted_failure`：保存预算耗尽失败检查点并保持租约进入 `settling`。
pub async fn checkpoint_exhausted_failure(
    conn: &mut PgConnection,
    fence: &PendingFence<'_>,
    execution: &ExecutionColumns<'_>,
    error: &str,
) -> ExecResult<u64> {
    stage_settling(conn, fence, execution, Some(error)).await
}

async fn stage_settling(
    conn: &mut PgConnection,
    fence: &PendingFence<'_>,
    execution: &ExecutionColumns<'_>,
    error: Option<&str>,
) -> ExecResult<u64> {
    let mut binds = fence.binds();
    binds.push(Bind::Int(execution.version));
    binds.push(Bind::OptText(json_text(Some(execution.payload))));
    binds.push(Bind::Text(execution.fingerprint));
    binds.push(Bind::OptText(error.map(str::to_owned)));
    execute(
        conn,
        format!(
            "UPDATE transferpending SET execution_state = 'settling', execution_version = $5, \
             execution_payload = $6::json, execution_fingerprint = $7, retry_due_at = NULL, last_error = $8, \
             updated_at = $4 WHERE {PLANNED_LEASE} AND execution_state = 'running'"
        ),
        Binds(binds),
    )
    .await
}

/// `request_execution_retry`：只把无租约 FAILED 任务改为立即到期的 `retry_wait`。
pub async fn request_execution_retry(
    conn: &mut PgConnection,
    task_id: &str,
    reason: &str,
    requested_by: &str,
    retry_due_at: &str,
    updated_at: &str,
) -> ExecResult<u64> {
    if [task_id, reason, requested_by, retry_due_at, updated_at]
        .iter()
        .any(|s| s.is_empty())
    {
        return Ok(0);
    }
    execute(
        conn,
        "UPDATE transferpending SET execution_state = 'retry_wait', \
         retry_generation = transferpending.retry_generation + 1, retry_due_at = $4, \
         retry_requested_by = $3, retry_reason = $2, updated_at = $5 WHERE transferpending.task_id = $1 \
         AND transferpending.execution_state = 'failed' AND transferpending.lease_token IS NULL"
            .to_owned(),
        Binds(vec![
            Bind::Text(task_id),
            Bind::Text(reason),
            Bind::Text(requested_by),
            Bind::Text(retry_due_at),
            Bind::Text(updated_at),
        ]),
    )
    .await
}

/// `resolve_manual_review`（任务）：无租约地提交人工判定审计并交回 `retry_wait`。
pub async fn resolve_pending_manual_review(
    conn: &mut PgConnection,
    task_id: &str,
    decision: &str,
    actor: &str,
    reason: &str,
    retry_due_at: &str,
    updated_at: &str,
) -> ExecResult<u64> {
    if decision != "not_applied" && decision != "applied" {
        return Ok(0);
    }
    execute(
        conn,
        "UPDATE transferpending SET execution_state = 'retry_wait', \
         retry_generation = transferpending.retry_generation + 1, retry_due_at = $5, \
         manual_review_revision = transferpending.manual_review_revision + 1, reviewed_at = $6, \
         reviewed_by = $3, review_reason = $4, review_decision = $2, last_error = $7, updated_at = $6 \
         WHERE transferpending.task_id = $1 AND transferpending.execution_state = 'manual_review' AND \
         transferpending.lease_token IS NULL AND transferpending.lease_owner IS NULL"
            .to_owned(),
        Binds(vec![
            Bind::Text(task_id),
            Bind::Text(decision),
            Bind::Text(actor),
            Bind::Text(reason),
            Bind::Text(retry_due_at),
            Bind::Text(updated_at),
            Bind::OptText((decision == "not_applied").then(|| reason.to_owned())),
        ]),
    )
    .await
}

/// `stage_terminal_failure`：以执行指纹与结算版本 CAS 保留失败终态及其历史。
pub async fn stage_terminal_failure(
    conn: &mut PgConnection,
    fence: &PendingFence<'_>,
    execution_fingerprint: &str,
    expected_revision: i32,
    history_id: i32,
    error: Option<&str>,
) -> ExecResult<u64> {
    let mut binds = fence.binds();
    binds.push(Bind::Text(execution_fingerprint));
    binds.push(Bind::Int(expected_revision));
    binds.push(Bind::Int(history_id));
    binds.push(Bind::OptText(error.map(str::to_owned)));
    binds.push(Bind::OptText(json_text(Some(&Value::Null))));
    execute(
        conn,
        "UPDATE transferpending SET execution_state = 'failed', \
         settlement_revision = transferpending.settlement_revision + 1, terminal_history_id = $7, \
         manual_identity_authorization = $9::json, lease_owner = NULL, lease_token = NULL, \
         lease_expires_at = NULL, heartbeat_at = NULL, last_error = $8, updated_at = $4 WHERE \
         transferpending.task_id = $1 AND transferpending.execution_state = 'settling' AND \
         transferpending.execution_fingerprint = $5 AND transferpending.settlement_revision = $6 AND \
         transferpending.lease_token = $2 AND transferpending.lease_expires_at IS NOT NULL AND \
         transferpending.lease_expires_at > $3"
            .to_owned(),
        Binds(binds),
    )
    .await
}

/// `isolate_unhandled_failure`：把步骤账本之外的异常计入失败次数并隔离复核。
pub async fn isolate_unhandled_failure(
    conn: &mut PgConnection,
    fence: &PendingFence<'_>,
    error: &str,
) -> ExecResult<u64> {
    let mut binds = fence.binds();
    binds.push(Bind::Text(error));
    execute(
        conn,
        "UPDATE transferpending SET execution_state = 'manual_review', \
         retry_count = transferpending.retry_count + 1, retry_due_at = NULL, lease_owner = NULL, \
         lease_token = NULL, lease_expires_at = NULL, heartbeat_at = NULL, last_error = $5, \
         updated_at = $4 WHERE transferpending.task_id = $1 AND transferpending.state IN \
         ('accepted', 'planned', 'provider_pending') AND transferpending.execution_state IN \
         ('not_started', 'running', 'retry_wait') AND transferpending.execution_payload IS NULL AND \
         transferpending.terminal_history_id IS NULL AND transferpending.lease_token = $2 AND \
         transferpending.lease_expires_at IS NOT NULL AND transferpending.lease_expires_at > $3"
            .to_owned(),
        Binds(binds),
    )
    .await
}
