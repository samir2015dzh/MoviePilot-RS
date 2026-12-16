//! 整理执行持久化端口（Python `TransactionalTransferExecutionRepository` 的执行部分）。
//!
//! 每个方法是一个操作级短事务：失败时回滚，不跨外部 I/O 持有事务。时间与 Python 相同分为两种：
//! 租约 fencing 用固定宽度 UTC 文本，审计列用宿主本地时间。

use mp_history::clock::{HistoryClock, lease_text_at, local_text_at};
use mp_history::pending::{self, PendingRow};
use mp_history::py::parse_json_text;
use mp_history::step as step_rows;
use mp_history::transfer_history;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool, Row};

use crate::error::{ExecError, ExecResult};
use crate::identity::operation_id;
use crate::model::{
    ExecutionCheckpoint, ExecutionSnapshot, ExecutionState, ExecutionStep, ManualReviewDecision,
    ManualReviewDiscardResult, ManualReviewPage, ManualReviewResult, ManualReviewStepView,
    ManualReviewTaskView, RetryRequestResult, StepIntent, StepResult, StepState,
};
use crate::plan::{PlanColumns, PlanView, intent_belongs, plan_identity, validate_plan_steps};
use crate::store::{self, ExecutionColumns, PendingFence, PrepareStep, StepFence, StoredStep};

/// 只用于人工审计、不参与真实执行的旧版复核凭据类型。
pub const LEGACY_REVIEW_STEP_KIND: &str = "legacy_execution_review";
/// 未记账异常的复核凭据类型。
pub const UNHANDLED_REVIEW_STEP_KIND: &str = "unhandled_execution_review";
/// 未记账异常复核凭据的固定序号（避开真实步骤序号）。
pub const UNHANDLED_REVIEW_STEP_ORDINAL: i64 = 2_147_483_646;

const BUSY: &str = "整理任务正在被其他操作处理，请稍后再试";
const STALE: &str = "整理任务记录已失效，请重新识别文件后再整理";
const UNCONFIRMED: &str = "整理任务执行状态暂时无法确认，请刷新整理历史后再试";
const LEASE_LOST: &str = "整理任务租约已失效或被接管";

fn is_review_kind(kind: &str) -> bool {
    kind == LEGACY_REVIEW_STEP_KIND || kind == UNHANDLED_REVIEW_STEP_KIND
}

/// 排除 synthetic 复核凭据（`_execution_steps`）。
fn execution_steps(steps: Vec<StoredStep>) -> Vec<StoredStep> {
    steps
        .into_iter()
        .filter(|step| !is_review_kind(&step.row.kind))
        .collect()
}

/// `_project_step`：冻结步骤为应用层投影。
pub fn project_step(step: &StoredStep) -> ExecResult<ExecutionStep> {
    if step.row.result_version.is_none() != step.result.is_none() {
        return Err(ExecError::conflict(
            "整理步骤记录不完整，请重新识别文件后再整理",
        ));
    }
    let result = match (step.row.result_version, &step.result) {
        (Some(version), Some(payload)) => Some(StepResult {
            payload: payload.as_object().cloned().unwrap_or_default(),
            version,
        }),
        _ => None,
    };
    let state = StepState::parse(&step.row.state).ok_or_else(|| {
        ExecError::invalid(format!(
            "'{}' is not a valid TransferStepState",
            step.row.state
        ))
    })?;
    let intent = StepIntent::new(
        step.row.operation_id.clone(),
        step.row.checkpoint_fingerprint.clone(),
        i64::from(step.row.ordinal),
        step.row.phase.clone(),
        step.row.kind.clone(),
        step.intent.as_object().cloned().unwrap_or_default(),
        step.row.intent_version,
    )?;
    Ok(ExecutionStep {
        task_id: step.row.task_id.clone(),
        operation_id: step.row.operation_id.clone(),
        checkpoint_fingerprint: step.row.checkpoint_fingerprint.clone(),
        ordinal: i64::from(step.row.ordinal),
        phase: step.row.phase.clone(),
        kind: step.row.kind.clone(),
        state,
        attempt_token: step.row.attempt_token.clone(),
        attempt_count: step.row.attempt_count,
        intent,
        result,
        last_error: step.row.last_error.clone(),
        prepared_at: step.row.prepared_at.clone(),
        started_at: step.row.started_at.clone(),
        completed_at: step.row.completed_at.clone(),
        updated_at: step.row.updated_at.clone(),
    })
}

fn parse_state(text: &str) -> ExecResult<ExecutionState> {
    ExecutionState::parse(text).ok_or_else(|| {
        ExecError::invalid(format!("'{text}' is not a valid TransferExecutionState"))
    })
}

/// 任务行的执行检查点（`null` 视为缺失）。
#[must_use]
pub fn execution_payload(pending: &PendingRow) -> Option<Value> {
    parse_json_text(pending.execution_payload.as_deref()).filter(|v| !v.is_null())
}

/// 任务行的冻结计划（`null` 视为缺失）。
#[must_use]
pub fn checkpoint_payload(pending: &PendingRow) -> Option<Value> {
    parse_json_text(pending.checkpoint_payload.as_deref()).filter(|v| !v.is_null())
}

/// `_project_snapshot`：冻结任务与步骤的聚合状态。
pub fn project_snapshot(
    pending: &PendingRow,
    steps: &[StoredStep],
) -> ExecResult<ExecutionSnapshot> {
    let payload = execution_payload(pending);
    let has_identity =
        pending.execution_version.is_some() && pending.execution_fingerprint.is_some();
    if payload.is_some() != has_identity {
        return Err(ExecError::conflict(
            "整理任务执行检查点字段不一致，请重新识别文件后再整理",
        ));
    }
    let checkpoint = match &payload {
        Some(payload) => {
            let checkpoint = ExecutionCheckpoint::from_payload(
                payload,
                pending.execution_fingerprint.as_deref().unwrap_or_default(),
            )?;
            if Some(checkpoint.version) != pending.execution_version {
                return Err(ExecError::conflict(
                    "整理任务记录版本不一致，请重新识别文件后再整理",
                ));
            }
            Some(checkpoint)
        }
        None => None,
    };
    Ok(ExecutionSnapshot {
        task_id: pending.task_id.clone(),
        state: parse_state(&pending.execution_state)?,
        checkpoint,
        retry_generation: pending.retry_generation,
        retry_count: pending.retry_count,
        retry_due_at: pending.retry_due_at.clone(),
        settlement_revision: pending.settlement_revision,
        terminal_history_id: pending.terminal_history_id,
        last_error: pending.last_error.clone(),
        steps: steps
            .iter()
            .filter(|step| !is_review_kind(&step.row.kind))
            .map(project_step)
            .collect::<ExecResult<_>>()?,
    })
}

/// `_project_manual_review`：只选择当前或最近一次复核步骤。
pub fn project_manual_review(
    pending: &PendingRow,
    steps: &[StoredStep],
) -> ExecResult<ManualReviewTaskView> {
    let state = parse_state(&pending.execution_state)?;
    let candidates: Vec<&StoredStep> = match state {
        ExecutionState::ManualReview => steps
            .iter()
            .filter(|step| step.row.state == "manual_review")
            .collect(),
        ExecutionState::RetryWait if pending.manual_review_revision > 0 => steps
            .iter()
            .filter(|step| {
                (step.row.state == "failed" || step.row.state == "succeeded")
                    && Some(&step.row.updated_at) == pending.reviewed_at.as_ref()
            })
            .collect(),
        _ => return Err(ExecError::conflict("该整理任务当前不需要人工复核")),
    };
    let step = candidates
        .into_iter()
        .max_by_key(|step| (step.row.ordinal, step.row.id))
        .ok_or_else(|| ExecError::conflict("人工复核信息不完整，请重新打开整理记录"))?;
    Ok(ManualReviewTaskView {
        task_id: pending.task_id.clone(),
        source_storage: pending.storage.clone(),
        source_path: pending.src_path.clone(),
        state,
        step: ManualReviewStepView {
            operation_id: step.row.operation_id.clone(),
            kind: step.row.kind.clone(),
            intent: step.intent.clone(),
            evidence: step.result.clone(),
            error: step.row.last_error.clone(),
        },
        review_revision: pending.manual_review_revision,
    })
}

/// `_plan_identity` 的任务行适配。
pub fn pending_plan(pending: &PendingRow) -> ExecResult<PlanView> {
    let payload = checkpoint_payload(pending);
    plan_identity(PlanColumns {
        state: &pending.state,
        checkpoint_version: pending.checkpoint_version,
        checkpoint_payload: payload.as_ref(),
        planned_at: pending.planned_at.as_deref(),
        input_fingerprint: &pending.input_fingerprint,
    })
}

fn intent_matches(step: &StoredStep, task_id: &str, intent: &StepIntent) -> bool {
    step.row.task_id == task_id
        && step.row.checkpoint_fingerprint == intent.checkpoint_fingerprint
        && i64::from(step.row.ordinal) == intent.ordinal
        && step.row.phase == intent.phase
        && step.row.kind == intent.kind
        && step.row.intent_version == intent.version
        && crate::identity::py_eq(&step.intent, &Value::Object(intent.payload.clone()))
}

/// `_require_active_lease`。
fn require_active_lease(
    pending: Option<PendingRow>,
    lease_token: &str,
    now_utc: &str,
) -> ExecResult<PendingRow> {
    match pending {
        Some(row)
            if row.lease_token.as_deref() == Some(lease_token)
                && row
                    .lease_expires_at
                    .as_deref()
                    .is_some_and(|at| at > now_utc) =>
        {
            Ok(row)
        }
        _ => Err(ExecError::lease_lost(LEASE_LOST)),
    }
}

/// `_raise_fenced_failure`：区分租约丢失与同租约内的状态冲突。
fn fenced_failure(
    pending: Option<PendingRow>,
    lease_token: &str,
    now_utc: &str,
    detail: &str,
) -> ExecError {
    match require_active_lease(pending, lease_token, now_utc) {
        Ok(_) => ExecError::conflict(detail),
        Err(error) => error,
    }
}

async fn fenced(
    conn: &mut PgConnection,
    task_id: &str,
    lease_token: &str,
    now_utc: &str,
    detail: &str,
) -> ExecResult<ExecError> {
    let pending = pending::get_by_task_id(conn, task_id).await?;
    Ok(fenced_failure(pending, lease_token, now_utc, detail))
}

/// 一次事务共享的 UTC fencing 与本地审计时间。
#[derive(Debug, Clone)]
pub struct Times {
    /// 固定宽度 UTC 文本。
    pub utc: String,
    /// 宿主本地时间文本。
    pub local: String,
}

/// 可安全清理的计划冲突标记（`discard_conflict`）。
const CORRUPT_MARKERS: [&str; 6] = [
    "记录已失效",
    "记录不完整",
    "版本不一致",
    "检查点",
    "恢复状态不完整",
    // prepare 的 fencing 失败：持久状态已不在可准备集合里，重放只会反复抛同一冲突。
    "不能准备外部步骤",
];

/// 整理执行仓储。
#[derive(Debug, Clone)]
pub struct ExecutionRepository {
    pool: PgPool,
    clock: HistoryClock,
}

impl ExecutionRepository {
    /// 构造。
    #[must_use]
    pub fn new(pool: PgPool, clock: HistoryClock) -> Self {
        Self { pool, clock }
    }

    /// 连接池。
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// 时钟。
    #[must_use]
    pub fn clock(&self) -> &HistoryClock {
        &self.clock
    }

    /// `_times`。
    #[must_use]
    pub fn times(&self) -> Times {
        let now = self.clock.now();
        Times {
            utc: lease_text_at(now),
            local: local_text_at(now, self.clock.tz()),
        }
    }

    /// `get_snapshot`：只读获取任务执行快照。
    pub async fn get_snapshot(&self, task_id: &str) -> ExecResult<Option<ExecutionSnapshot>> {
        let mut conn = self.pool.acquire().await?;
        let Some(pending) = pending::get_by_task_id(&mut conn, task_id).await? else {
            return Ok(None);
        };
        let steps = store::list_steps(&mut conn, task_id).await?;
        project_snapshot(&pending, &steps).map(Some)
    }

    /// `list_manual_reviews`：数据库内过滤分页人工复核任务。
    pub async fn list_manual_reviews(
        &self,
        state: ExecutionState,
        page: i64,
        page_size: i64,
    ) -> ExecResult<ManualReviewPage> {
        let predicate = match state {
            ExecutionState::ManualReview => "execution_state = 'manual_review'",
            ExecutionState::RetryWait => {
                "execution_state = 'retry_wait' AND manual_review_revision > 0"
            }
            other => {
                return Err(ExecError::invalid(format!(
                    "人工复核查询不支持状态：{}",
                    other.as_str()
                )));
            }
        };
        let mut conn = self.pool.acquire().await?;
        let total: i64 = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) AS count_1 FROM transferpending WHERE {predicate}"
        )))
        .fetch_one(&mut *conn)
        .await?
        .try_get(0)?;
        let task_ids: Vec<String> = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT task_id FROM transferpending WHERE {predicate} \
             ORDER BY updated_at DESC, id DESC LIMIT $1 OFFSET $2"
        )))
        .bind(page_size)
        .bind((page - 1).saturating_mul(page_size))
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .map(|row| row.try_get::<String, _>(0))
        .collect::<Result<_, _>>()?;
        let mut items = Vec::with_capacity(task_ids.len());
        for task_id in task_ids {
            let Some(pending) = pending::get_by_task_id(&mut conn, &task_id).await? else {
                continue;
            };
            let steps = store::list_steps(&mut conn, &task_id).await?;
            items.push(project_manual_review(&pending, &steps)?);
        }
        Ok(ManualReviewPage {
            items,
            total,
            page,
            page_size,
        })
    }

    /// `get_manual_review`：读取待复核或已判定等待恢复的单个任务。
    pub async fn get_manual_review(
        &self,
        task_id: &str,
    ) -> ExecResult<Option<ManualReviewTaskView>> {
        let mut conn = self.pool.acquire().await?;
        let Some(pending) = pending::get_by_task_id(&mut conn, task_id).await? else {
            return Ok(None);
        };
        let reviewable = pending.execution_state == "manual_review"
            || (pending.execution_state == "retry_wait" && pending.manual_review_revision > 0);
        if !reviewable {
            return Ok(None);
        }
        let steps = store::list_steps(&mut conn, task_id).await?;
        project_manual_review(&pending, &steps).map(Some)
    }

    /// `prepare_step`：外部副作用前以有效租约幂等提交稳定步骤意图。
    pub async fn prepare_step(
        &self,
        task_id: &str,
        lease_token: &str,
        intent: &StepIntent,
    ) -> ExecResult<ExecutionStep> {
        let times = self.times();
        let mut tx = self.pool.begin().await?;
        let result = prepare_in(&mut tx, task_id, lease_token, intent, &times).await;
        match result {
            Ok(step) => {
                tx.commit().await?;
                Ok(step)
            }
            Err(error) if error.is_unique_violation() => Err(ExecError::conflict(BUSY)),
            Err(error) => Err(error),
        }
    }

    async fn step_transition<F>(
        &self,
        task_id: &str,
        lease_token: &str,
        operation_id: &str,
        detail: &str,
        apply: F,
    ) -> ExecResult<ExecutionStep>
    where
        F: for<'c> AsyncFnOnce(&'c mut PgConnection, &'c StepFence<'c>) -> ExecResult<u64>,
    {
        let times = self.times();
        let mut tx = self.pool.begin().await?;
        let fence = StepFence {
            task_id,
            lease_token,
            operation_id,
            now_utc: &times.utc,
            updated_at: &times.local,
        };
        if apply(&mut tx, &fence).await? != 1 {
            return Err(fenced(&mut tx, task_id, lease_token, &times.utc, detail).await?);
        }
        let step = store::get_step(&mut tx, operation_id)
            .await?
            .ok_or_else(|| ExecError::conflict(UNCONFIRMED))?;
        let projected = project_step(&step)?;
        tx.commit().await?;
        Ok(projected)
    }

    /// `start_step`：把 PREPARED 步骤推进为 STARTED。
    pub async fn start_step(
        &self,
        task_id: &str,
        lease_token: &str,
        operation_id: &str,
        attempt_token: &str,
    ) -> ExecResult<ExecutionStep> {
        self.step_transition(
            task_id,
            lease_token,
            operation_id,
            "整理步骤不是可开始的 PREPARED 状态",
            async |conn, fence| store::start_attempt(conn, fence, attempt_token).await,
        )
        .await
    }

    /// `restart_after_not_applied`：以 `NOT_APPLIED` 证据与旧尝试令牌重启遗留步骤。
    pub async fn restart_after_not_applied(
        &self,
        task_id: &str,
        lease_token: &str,
        operation_id: &str,
        previous_attempt_token: &str,
        attempt_token: &str,
        evidence: &StepResult,
    ) -> ExecResult<ExecutionStep> {
        let payload = Value::Object(evidence.payload.clone());
        self.step_transition(
            task_id,
            lease_token,
            operation_id,
            "遗留步骤状态或旧 attempt token 已变化",
            async |conn, fence| {
                store::restart_after_not_applied(
                    conn,
                    fence,
                    previous_attempt_token,
                    attempt_token,
                    evidence.version,
                    &payload,
                )
                .await
            },
        )
        .await
    }

    /// `complete_step`：以租约与尝试双 CAS 提交成功证据。
    pub async fn complete_step(
        &self,
        task_id: &str,
        lease_token: &str,
        operation_id: &str,
        attempt_token: &str,
        result: &StepResult,
    ) -> ExecResult<ExecutionStep> {
        let payload = Value::Object(result.payload.clone());
        self.step_transition(
            task_id,
            lease_token,
            operation_id,
            "整理步骤 attempt token 已变化或状态不是 STARTED",
            async |conn, fence| {
                store::complete_attempt(conn, fence, attempt_token, result.version, &payload).await
            },
        )
        .await
    }

    /// `resume_failed_step`：重试到期并重新认领后恢复同一 FAILED 操作。
    pub async fn resume_failed_step(
        &self,
        task_id: &str,
        lease_token: &str,
        operation_id: &str,
        attempt_token: &str,
    ) -> ExecResult<ExecutionStep> {
        let times = self.times();
        let mut tx = self.pool.begin().await?;
        let pending = require_active_lease(
            pending::get_by_task_id(&mut tx, task_id).await?,
            lease_token,
            &times.utc,
        )?;
        let plan = pending_plan(&pending)?;
        let steps = execution_steps(store::list_steps(&mut tx, task_id).await?);
        validate_plan_steps(task_id, &plan, &steps)?;
        if !steps
            .iter()
            .any(|step| step.row.operation_id == operation_id)
        {
            return Err(ExecError::conflict(STALE));
        }
        let pending_fence = PendingFence {
            task_id,
            lease_token,
            now_utc: &times.utc,
            updated_at: &times.local,
        };
        let version = pending.checkpoint_version.unwrap_or_default();
        if store::stage_execution_running(
            &mut tx,
            &pending_fence,
            &pending.state,
            version,
            &plan.payload,
        )
        .await?
            != 1
        {
            return Err(fenced_failure(
                Some(pending),
                lease_token,
                &times.utc,
                "重试任务未到期或当前状态不能恢复",
            ));
        }
        let fence = StepFence {
            task_id,
            lease_token,
            operation_id,
            now_utc: &times.utc,
            updated_at: &times.local,
        };
        if store::resume_failed_attempt(&mut tx, &fence, attempt_token).await? != 1 {
            return Err(fenced_failure(
                Some(pending),
                lease_token,
                &times.utc,
                "整理步骤不是可恢复的 FAILED 状态",
            ));
        }
        let step = store::get_step(&mut tx, operation_id)
            .await?
            .ok_or_else(|| ExecError::conflict(UNCONFIRMED))?;
        let projected = project_step(&step)?;
        tx.commit().await?;
        Ok(projected)
    }

    /// `defer_step`：提交已知失败证据、重试世代与到期时间并释放租约。
    #[allow(clippy::too_many_arguments)]
    pub async fn defer_step(
        &self,
        task_id: &str,
        lease_token: &str,
        operation_id: &str,
        attempt_token: &str,
        error: &str,
        retry_due_at: &str,
        evidence: Option<&StepResult>,
    ) -> ExecResult<ExecutionSnapshot> {
        let times = self.times();
        let mut tx = self.pool.begin().await?;
        let fence = StepFence {
            task_id,
            lease_token,
            operation_id,
            now_utc: &times.utc,
            updated_at: &times.local,
        };
        let payload = evidence.map(|e| Value::Object(e.payload.clone()));
        let evidence_pair = evidence.zip(payload.as_ref()).map(|(e, p)| (e.version, p));
        let updated =
            store::fail_attempt(&mut tx, &fence, attempt_token, error, evidence_pair).await?;
        let pending = pending::get_by_task_id(&mut tx, task_id).await?;
        if updated != 1 {
            return Err(fenced_failure(
                pending,
                lease_token,
                &times.utc,
                "整理步骤已知失败证据与当前 attempt 冲突",
            ));
        }
        let pending_fence = PendingFence {
            task_id,
            lease_token,
            now_utc: &times.utc,
            updated_at: &times.local,
        };
        if store::defer_execution(&mut tx, &pending_fence, error, retry_due_at).await? != 1 {
            return Err(fenced_failure(
                pending,
                lease_token,
                &times.utc,
                "整理任务不能进入重试等待",
            ));
        }
        let pending = pending::get_by_task_id(&mut tx, task_id)
            .await?
            .ok_or_else(|| ExecError::conflict(UNCONFIRMED))?;
        let steps = store::list_steps(&mut tx, task_id).await?;
        let snapshot = project_snapshot(&pending, &steps)?;
        tx.commit().await?;
        Ok(snapshot)
    }

    /// `exhaust_step`：提交预算耗尽失败并保留租约建立失败结算检查点。
    pub async fn exhaust_step(
        &self,
        task_id: &str,
        lease_token: &str,
        operation_id: &str,
        attempt_token: &str,
        error: &str,
        evidence: Option<&StepResult>,
    ) -> ExecResult<ExecutionSnapshot> {
        let times = self.times();
        let mut tx = self.pool.begin().await?;
        let fence = StepFence {
            task_id,
            lease_token,
            operation_id,
            now_utc: &times.utc,
            updated_at: &times.local,
        };
        let payload = evidence.map(|e| Value::Object(e.payload.clone()));
        let evidence_pair = evidence.zip(payload.as_ref()).map(|(e, p)| (e.version, p));
        let updated =
            store::fail_attempt(&mut tx, &fence, attempt_token, error, evidence_pair).await?;
        let pending = pending::get_by_task_id(&mut tx, task_id).await?;
        if updated != 1 {
            return Err(fenced_failure(
                pending,
                lease_token,
                &times.utc,
                "预算耗尽失败证据与当前 attempt 冲突",
            ));
        }
        let steps = execution_steps(store::list_steps(&mut tx, task_id).await?);
        let mut result = Map::new();
        result.insert("outcome".into(), json!("failed"));
        result.insert("failed_operation_id".into(), json!(operation_id));
        result.insert("error".into(), json!(error));
        result.insert(
            "evidence".into(),
            evidence.map_or(Value::Null, |e| {
                json!({"schema_version": e.version, "payload": Value::Object(e.payload.clone())})
            }),
        );
        let checkpoint = ExecutionCheckpoint::create(
            result,
            steps.iter().map(|s| s.row.operation_id.clone()).collect(),
            None,
        )?;
        let pending_fence = PendingFence {
            task_id,
            lease_token,
            now_utc: &times.utc,
            updated_at: &times.local,
        };
        let columns = ExecutionColumns {
            version: checkpoint.version,
            payload: &checkpoint.to_payload(),
            fingerprint: &checkpoint.fingerprint,
        };
        if store::checkpoint_exhausted_failure(&mut tx, &pending_fence, &columns, error).await? != 1
        {
            return Err(fenced_failure(
                pending,
                lease_token,
                &times.utc,
                "整理任务不能进入失败结算状态",
            ));
        }
        let pending = pending::get_by_task_id(&mut tx, task_id)
            .await?
            .ok_or_else(|| ExecError::conflict("整理失败状态暂时无法确认，请刷新整理历史后再试"))?;
        let snapshot = project_snapshot(&pending, &steps)?;
        tx.commit().await?;
        Ok(snapshot)
    }

    /// `request_retry`：登记用户重试意图，不认领、执行或删除既有证据。
    pub async fn request_retry(
        &self,
        task_id: &str,
        reason: &str,
        requested_by: &str,
    ) -> ExecResult<RetryRequestResult> {
        let times = self.times();
        let mut tx = self.pool.begin().await?;
        let pending = pending::get_by_task_id(&mut tx, task_id)
            .await?
            .ok_or_else(|| ExecError::conflict("这条整理任务已不存在或已经处理完成"))?;
        let state = parse_state(&pending.execution_state)?;
        let reply = |accepted: bool, state: ExecutionState, generation: i32, message: &str| {
            RetryRequestResult {
                accepted,
                state,
                retry_generation: generation,
                message: message.to_owned(),
            }
        };
        if state == ExecutionState::RetryWait {
            return Ok(reply(
                true,
                state,
                pending.retry_generation,
                "整理任务已在等待重新处理",
            ));
        }
        if state != ExecutionState::Failed {
            let message = if state == ExecutionState::ManualReview {
                "这条整理任务需要先完成人工确认，再重试"
            } else {
                "这条整理任务当前无法重试，请刷新后再试"
            };
            return Ok(reply(false, state, pending.retry_generation, message));
        }
        if !pending::clear_inactive_claim(&mut tx, task_id, &pending.execution_state, &times.utc)
            .await?
        {
            return Ok(reply(
                false,
                state,
                pending.retry_generation,
                "整理任务正在处理中或状态已变化，请刷新后重试",
            ));
        }
        let updated = store::request_execution_retry(
            &mut tx,
            task_id,
            reason,
            requested_by,
            &times.utc,
            &times.local,
        )
        .await?;
        if updated != 1 {
            let pending = pending::get_by_task_id(&mut tx, task_id)
                .await?
                .ok_or_else(|| {
                    ExecError::conflict("这条整理任务已被其他操作处理，请刷新整理历史确认最新状态")
                })?;
            let state = parse_state(&pending.execution_state)?;
            // Python 在此直接返回，未提交的恢复权随 Session 关闭回滚。
            return Ok(if state == ExecutionState::RetryWait {
                reply(
                    true,
                    state,
                    pending.retry_generation,
                    "整理任务已提交重试，请勿重复操作",
                )
            } else {
                reply(
                    false,
                    state,
                    pending.retry_generation,
                    "整理任务状态已变化，请刷新后重试",
                )
            });
        }
        let pending = pending::get_by_task_id(&mut tx, task_id)
            .await?
            .ok_or_else(|| ExecError::conflict("整理重试状态暂时无法确认，请刷新整理历史后再试"))?;
        let result = reply(
            true,
            ExecutionState::RetryWait,
            pending.retry_generation,
            "已提交重新整理，后台将自动处理",
        );
        tx.commit().await?;
        Ok(result)
    }

    /// `resolve_manual_review`：无租约短事务中原子提交步骤与任务的人工判定。
    pub async fn resolve_manual_review(
        &self,
        task_id: &str,
        operation_id: &str,
        decision: ManualReviewDecision,
        actor: &str,
        reason: &str,
        result: Option<&StepResult>,
    ) -> ExecResult<ManualReviewResult> {
        if decision == ManualReviewDecision::Failed {
            return Err(ExecError::conflict(
                "该整理任务需要通过正常流程完成结算，请重新整理",
            ));
        }
        if decision == ManualReviewDecision::Applied && result.is_none() {
            return Err(ExecError::invalid("人工判定已发生时必须提供结果证据"));
        }
        let times = self.times();
        let target_state = if decision == ManualReviewDecision::Applied {
            "succeeded"
        } else {
            "failed"
        };
        let mut tx = self.pool.begin().await?;
        let step = store::get_step(&mut tx, operation_id).await?;
        if decision == ManualReviewDecision::Applied
            && step
                .as_ref()
                .is_some_and(|s| s.row.task_id == task_id && is_review_kind(&s.row.kind))
        {
            return Err(ExecError::conflict(
                "这条整理步骤无法确认是否已经执行，请人工确认文件状态后再继续；\
                 请先人工回滚，或确认未发生后选择 NOT_APPLIED",
            ));
        }
        let payload = result.map(|r| Value::Object(r.payload.clone()));
        let evidence = result.zip(payload.as_ref()).map(|(r, p)| (r.version, p));
        let step_updated = store::resolve_step_manual_review(
            &mut tx,
            task_id,
            operation_id,
            target_state,
            reason,
            evidence,
            &times.local,
        )
        .await?;
        if step_updated != 1 {
            return Err(ExecError::conflict(
                "该步骤当前无法进行人工确认，请刷新整理历史后再试",
            ));
        }
        let pending_updated = store::resolve_pending_manual_review(
            &mut tx,
            task_id,
            decision.as_str(),
            actor,
            reason,
            &times.utc,
            &times.local,
        )
        .await?;
        if pending_updated != 1 {
            return Err(ExecError::conflict(
                "该整理任务当前无法进行人工确认，请刷新整理历史后再试",
            ));
        }
        let pending = pending::get_by_task_id(&mut tx, task_id).await?;
        let step = store::get_step(&mut tx, operation_id).await?;
        let (Some(pending), Some(step)) = (pending, step) else {
            return Err(ExecError::conflict(
                "人工确认结果暂时无法保存，请刷新整理历史后再试",
            ));
        };
        let resolved = ManualReviewResult {
            task_id: task_id.to_owned(),
            operation_id: operation_id.to_owned(),
            decision,
            state: parse_state(&pending.execution_state)?,
            review_revision: pending.manual_review_revision,
            step: project_step(&step)?,
        };
        tx.commit().await?;
        Ok(resolved)
    }

    /// `discard_manual_review`：原子解除人工复核占用，不执行任何文件操作。
    pub async fn discard_manual_review(
        &self,
        task_id: &str,
        operation_id: &str,
    ) -> ExecResult<ManualReviewDiscardResult> {
        let times = self.times();
        let reply = |discarded: bool, message: &str| ManualReviewDiscardResult {
            task_id: task_id.to_owned(),
            operation_id: operation_id.to_owned(),
            discarded,
            message: message.to_owned(),
        };
        let mut tx = self.pool.begin().await?;
        let Some(pending) = pending::get_by_task_id(&mut tx, task_id).await? else {
            return Ok(reply(true, "整理任务已被清理"));
        };
        if parse_state(&pending.execution_state)? != ExecutionState::ManualReview {
            return Ok(reply(false, "整理任务状态已变化，请刷新后重试"));
        }
        if !pending::clear_inactive_claim(&mut tx, task_id, &pending.execution_state, &times.utc)
            .await?
        {
            return Ok(reply(false, "整理任务正在处理中，暂时无法放弃"));
        }
        let step = store::get_step(&mut tx, operation_id).await?;
        if !step.is_some_and(|s| s.row.task_id == task_id && s.row.state == "manual_review") {
            return Ok(reply(false, "复核步骤已变化，请刷新后重试"));
        }
        step_rows::delete_by_task_id(&mut tx, task_id).await?;
        pending::delete_by_id(&mut tx, pending.id).await?;
        tx.commit().await?;
        Ok(reply(true, "已放弃整理任务；未修改任何文件"))
    }

    /// `mark_manual_review`：原子隔离外部结果未知的步骤与任务并释放租约。
    pub async fn mark_manual_review(
        &self,
        task_id: &str,
        lease_token: &str,
        operation_id: &str,
        error: &str,
        evidence: Option<&StepResult>,
        attempt_token: Option<&str>,
    ) -> ExecResult<ExecutionSnapshot> {
        let times = self.times();
        let mut tx = self.pool.begin().await?;
        let fence = StepFence {
            task_id,
            lease_token,
            operation_id,
            now_utc: &times.utc,
            updated_at: &times.local,
        };
        let payload = evidence.map(|e| Value::Object(e.payload.clone()));
        let evidence_pair = evidence.zip(payload.as_ref()).map(|(e, p)| (e.version, p));
        let updated =
            store::mark_manual_review(&mut tx, &fence, attempt_token, error, evidence_pair).await?;
        let pending = pending::get_by_task_id(&mut tx, task_id).await?;
        if updated != 1 {
            return Err(fenced_failure(
                pending,
                lease_token,
                &times.utc,
                "人工复核证据与当前步骤状态冲突",
            ));
        }
        let pending_fence = PendingFence {
            task_id,
            lease_token,
            now_utc: &times.utc,
            updated_at: &times.local,
        };
        if store::mark_execution_manual_review(&mut tx, &pending_fence, error).await? != 1 {
            return Err(fenced_failure(
                pending,
                lease_token,
                &times.utc,
                "整理任务不能进入人工复核",
            ));
        }
        let pending = pending::get_by_task_id(&mut tx, task_id)
            .await?
            .ok_or_else(|| ExecError::conflict("人工复核状态暂时无法确认，请刷新整理历史后再试"))?;
        let steps = store::list_steps(&mut tx, task_id).await?;
        let snapshot = project_snapshot(&pending, &steps)?;
        tx.commit().await?;
        Ok(snapshot)
    }

    /// `checkpoint_execution`：完整步骤集合均成功时提交可重放终态执行检查点。
    pub async fn checkpoint_execution(
        &self,
        task_id: &str,
        lease_token: &str,
        checkpoint: &ExecutionCheckpoint,
    ) -> ExecResult<ExecutionSnapshot> {
        let times = self.times();
        let mut tx = self.pool.begin().await?;
        let pending = require_active_lease(
            pending::get_by_task_id(&mut tx, task_id).await?,
            lease_token,
            &times.utc,
        )?;
        let plan = pending_plan(&pending)?;
        let steps = execution_steps(store::list_steps(&mut tx, task_id).await?);
        validate_plan_steps(task_id, &plan, &steps)?;
        if !steps
            .iter()
            .map(|s| &s.row.operation_id)
            .eq(checkpoint.operation_ids.iter())
        {
            return Err(ExecError::conflict(
                "整理任务状态已发生变化，请刷新整理历史后再试",
            ));
        }
        if steps.iter().any(|s| s.row.state != "succeeded") {
            return Err(ExecError::conflict(
                "整理任务仍有步骤未完成，请先完成前置步骤",
            ));
        }
        let fence = PendingFence {
            task_id,
            lease_token,
            now_utc: &times.utc,
            updated_at: &times.local,
        };
        let version = pending.checkpoint_version.unwrap_or_default();
        if store::stage_execution_running(&mut tx, &fence, &pending.state, version, &plan.payload)
            .await?
            != 1
        {
            return Err(fenced_failure(
                Some(pending),
                lease_token,
                &times.utc,
                "整理任务当前状态不能建立执行检查点",
            ));
        }
        let columns = ExecutionColumns {
            version: checkpoint.version,
            payload: &checkpoint.to_payload(),
            fingerprint: &checkpoint.fingerprint,
        };
        if store::checkpoint_execution(&mut tx, &fence, &columns).await? != 1 {
            return Err(fenced_failure(
                Some(pending),
                lease_token,
                &times.utc,
                "整理任务当前状态不能提交执行检查点",
            ));
        }
        let pending = pending::get_by_task_id(&mut tx, task_id)
            .await?
            .ok_or_else(|| ExecError::conflict(UNCONFIRMED))?;
        let snapshot = project_snapshot(&pending, &steps)?;
        tx.commit().await?;
        Ok(snapshot)
    }

    /// `isolate_unhandled_failure`：隔离未记账异常并保存可发现的复核凭据。
    pub async fn isolate_unhandled_failure(
        &self,
        task_id: &str,
        lease_token: &str,
        error: &str,
    ) -> ExecResult<bool> {
        let times = self.times();
        let mut tx = self.pool.begin().await?;
        let fence = PendingFence {
            task_id,
            lease_token,
            now_utc: &times.utc,
            updated_at: &times.local,
        };
        if store::isolate_unhandled_failure(&mut tx, &fence, error).await? != 1 {
            tx.commit().await?;
            return Ok(false);
        }
        let pending = pending::get_by_task_id(&mut tx, task_id)
            .await?
            .ok_or_else(|| ExecError::conflict("异常隔离后未找到整理任务"))?;
        let steps = store::list_steps(&mut tx, task_id).await?;
        let existing = steps
            .iter()
            .find(|s| s.row.kind == UNHANDLED_REVIEW_STEP_KIND)
            .map(|s| s.row.operation_id.clone());
        let operation = if let Some(id) = existing {
            id
        } else {
            let mut payload = Map::new();
            payload.insert(
                "source".into(),
                json!({"storage": pending.storage, "path": pending.src_path}),
            );
            let intent = StepIntent::create(
                task_id,
                &pending.input_fingerprint,
                UNHANDLED_REVIEW_STEP_ORDINAL,
                "review",
                UNHANDLED_REVIEW_STEP_KIND,
                payload,
            )?;
            store::stage_prepare(
                &mut tx,
                &PrepareStep {
                    task_id,
                    operation_id: &intent.operation_id,
                    checkpoint_fingerprint: &intent.checkpoint_fingerprint,
                    ordinal: intent.ordinal,
                    phase: &intent.phase,
                    kind: &intent.kind,
                    intent_version: intent.version,
                    intent_payload: &Value::Object(intent.payload.clone()),
                    now_time: &times.local,
                },
            )
            .await?;
            intent.operation_id
        };
        store::set_review_step(&mut tx, &operation, error, &times.local).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// `discard_corrupt_task`：在当前有效租约下清理损坏任务、步骤及历史任务映射。
    pub async fn discard_corrupt_task(
        &self,
        task_id: &str,
        lease_token: &str,
        error: &str,
    ) -> ExecResult<bool> {
        if task_id.is_empty() || lease_token.is_empty() || error.is_empty() {
            return Ok(false);
        }
        let times = self.times();
        let mut tx = self.pool.begin().await?;
        let current = pending::get_by_task_id(&mut tx, task_id).await?;
        require_active_lease(current, lease_token, &times.utc)?;
        if let Some(history) = transfer_history::get_by_transfer_task_id(&mut tx, task_id).await? {
            transfer_history::clear_task_mapping(&mut tx, history.id).await?;
        }
        step_rows::delete_by_task_id(&mut tx, task_id).await?;
        let deleted =
            sqlx::query("DELETE FROM transferpending WHERE task_id = $1 AND lease_token = $2")
                .bind(task_id)
                .bind(lease_token)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        if deleted != 1 {
            return Err(ExecError::conflict("损坏整理任务清理未完成，请刷新后重试"));
        }
        tx.commit().await?;
        Ok(true)
    }

    /// `TransferRecoveryCommand.discard_conflict`：只清理有租约且无法恢复的计划冲突。
    pub async fn discard_conflict(
        &self,
        task_id: &str,
        lease_token: &str,
        error: &ExecError,
    ) -> ExecResult<bool> {
        let ExecError::Conflict(message) = error else {
            return Ok(false);
        };
        if task_id.is_empty()
            || lease_token.is_empty()
            || !CORRUPT_MARKERS
                .iter()
                .any(|marker| message.contains(marker))
        {
            return Ok(false);
        }
        self.discard_corrupt_task(task_id, lease_token, message)
            .await
    }
}

async fn prepare_in(
    conn: &mut PgConnection,
    task_id: &str,
    lease_token: &str,
    intent: &StepIntent,
    times: &Times,
) -> ExecResult<ExecutionStep> {
    let pending = require_active_lease(
        pending::get_by_task_id(conn, task_id).await?,
        lease_token,
        &times.utc,
    )?;
    let plan = pending_plan(&pending)?;
    let steps = execution_steps(store::list_steps(conn, task_id).await?);
    validate_new_intent(task_id, &plan, &steps, intent)?;
    let fence = PendingFence {
        task_id,
        lease_token,
        now_utc: &times.utc,
        updated_at: &times.local,
    };
    let version = pending.checkpoint_version.unwrap_or_default();
    if store::stage_execution_running(conn, &fence, &pending.state, version, &plan.payload).await?
        != 1
    {
        return Err(fenced_failure(
            Some(pending),
            lease_token,
            &times.utc,
            "整理任务当前状态不能准备外部步骤",
        ));
    }
    let step = match store::get_step(conn, &intent.operation_id).await? {
        None => {
            store::stage_prepare(
                conn,
                &PrepareStep {
                    task_id,
                    operation_id: &intent.operation_id,
                    checkpoint_fingerprint: &intent.checkpoint_fingerprint,
                    ordinal: intent.ordinal,
                    phase: &intent.phase,
                    kind: &intent.kind,
                    intent_version: intent.version,
                    intent_payload: &Value::Object(intent.payload.clone()),
                    now_time: &times.local,
                },
            )
            .await?;
            store::get_step(conn, &intent.operation_id)
                .await?
                .ok_or_else(|| ExecError::conflict(UNCONFIRMED))?
        }
        Some(step) if !intent_matches(&step, task_id, intent) => {
            return Err(ExecError::conflict(BUSY));
        }
        Some(step) => step,
    };
    project_step(&step)
}

/// `_validate_new_intent`：待准备意图属于当前冻结计划，且只追加或幂等重放既有序号。
fn validate_new_intent(
    task_id: &str,
    plan: &PlanView,
    steps: &[StoredStep],
    intent: &StepIntent,
) -> ExecResult<()> {
    validate_plan_steps(task_id, plan, steps)?;
    if intent.checkpoint_fingerprint != plan.fingerprint {
        return Err(ExecError::conflict(STALE));
    }
    let payload = Value::Object(intent.payload.clone());
    if !intent_belongs(plan, &intent.phase, &intent.kind, &payload, steps)? {
        return Err(ExecError::conflict(STALE));
    }
    let expected = operation_id(
        task_id,
        &intent.checkpoint_fingerprint,
        intent.ordinal,
        &intent.phase,
        &intent.kind,
        &intent.payload,
    )?;
    if intent.operation_id != expected {
        return Err(ExecError::conflict(STALE));
    }
    if let Some(existing) = steps
        .iter()
        .find(|s| s.row.operation_id == intent.operation_id)
    {
        if !intent_matches(existing, task_id, intent) {
            return Err(ExecError::conflict(BUSY));
        }
        return Ok(());
    }
    if usize::try_from(intent.ordinal).ok() != Some(steps.len()) {
        return Err(ExecError::conflict(STALE));
    }
    Ok(())
}
