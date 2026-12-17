//! 识别修正后的重新规划（Python `TransferExecutionCommand.request_replan` 与
//! `TransactionalTransferExecutionRepository.request_replan`）。
//!
//! 只接纳没有任何文件副作用的识别/规划拒绝：失败终态、唯一的内部 `reject` 步骤、冻结计划为零步骤
//! 拒绝计划。通过校验后在同一事务里把原计划与执行投影归档进新规划输入的
//! `options.ai_replan_evidence`，删除原步骤，任务回到接纳态并进入到期可认领的 `retry_wait`，
//! 沿用同一任务身份与重试预算；任何一步失败都整体回滚。

use mp_history::HistoryClock;
use mp_history::clock::{lease_text_at, local_text_at};
use mp_history::feedback::classify_transfer_failure;
use mp_history::pending::{self, PendingRow};
use mp_history::recovery::{ReplanAccepted, ReplanRequest};
use mp_history::retry::clamp_max_failed_retries;
use mp_history::step::StepRow;
use mp_history::transfer_history::{self, TransferHistoryRow};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use crate::admission::sql;
use crate::codec::JsonMap;
use crate::error::{TransferError, TransferResult};
use crate::execution::{build_operation_id, project_snapshot};
use crate::model::{
    TRANSFER_ADMISSION_PLANNED, TRANSFER_ADMISSION_PROVIDER_PENDING, TransferPlanCheckpoint,
    TransferPlanningInput,
};

/// 接纳重新规划后的提示。
pub const REPLAN_ACCEPTED: &str = "已提交识别修正，等待后台重新规划整理";

fn conflict(message: &str) -> TransferError {
    TransferError::ExecutionConflict(message.to_owned())
}

/// 规范化的修正类型：`movie`/`电影` 为 `电影`，`tv`/`电视剧` 为 `电视剧`（`MediaType.from_agent`）。
fn normalized_media_type(value: &str) -> &'static str {
    match value {
        "movie" | "电影" => "电影",
        _ => "电视剧",
    }
}

/// 识别修正的重新规划命令。
#[derive(Debug, Clone)]
pub struct TransferReplan {
    pool: PgPool,
    clock: HistoryClock,
}

impl TransferReplan {
    /// 创建命令。
    #[must_use]
    pub fn new(pool: PgPool, clock: HistoryClock) -> Self {
        Self { pool, clock }
    }

    /// `request_replan`：校验参数后在一个短事务里原子修正零副作用的识别拒绝。
    ///
    /// `raw_max_failed_retries` 为 `TRANSFER_MAX_FAILED_RETRIES` 配置原值（按 1..=10 钳制）。
    ///
    /// # Errors
    ///
    /// 参数无效为 [`TransferError::Invalid`]；不安全或过期的请求为
    /// [`TransferError::ExecutionConflict`]；数据库错误原样返回。
    pub async fn request_replan(
        &self,
        request: &ReplanRequest,
        raw_max_failed_retries: i64,
    ) -> TransferResult<ReplanAccepted> {
        request.validate()?;
        let now = self.clock.now();
        let now_utc = lease_text_at(now);
        let updated_at = local_text_at(now, self.clock.tz());
        let context = ReplanContext {
            request,
            now_utc: &now_utc,
            updated_at: &updated_at,
            max_failed_retries: clamp_max_failed_retries(raw_max_failed_retries),
        };
        let mut tx = self.pool.begin().await?;
        match context.apply(&mut tx).await {
            Ok(accepted) => {
                tx.commit().await?;
                Ok(accepted)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }
}

struct ReplanContext<'a> {
    request: &'a ReplanRequest,
    now_utc: &'a str,
    updated_at: &'a str,
    max_failed_retries: i64,
}

impl ReplanContext<'_> {
    async fn apply(&self, conn: &mut PgConnection) -> TransferResult<ReplanAccepted> {
        let request = self.request;
        let history = transfer_history::get(&mut *conn, request.history_id).await?;
        let Some(history) = history.filter(|h| {
            h.transfer_task_id.as_deref() == Some(request.task_id.as_str())
                && h.transfer_settlement_revision == Some(request.settlement_revision)
        }) else {
            return Err(conflict("分析期间整理历史或结算版本已变化，请重新分析"));
        };
        let Some(row) = pending::get_by_task_id(&mut *conn, &request.task_id).await? else {
            return Err(conflict("没有找到对应的失败整理任务，请刷新后重试"));
        };
        if !pending::clear_inactive_claim(
            &mut *conn,
            &row.task_id,
            &row.execution_state,
            self.now_utc,
        )
        .await?
        {
            return Err(conflict("整理任务正在处理中，暂时无法重新规划"));
        }
        let checkpoint = plan_identity(&row)?;
        let fingerprint = checkpoint.fingerprint();
        let steps = mp_history::step::list_by_task_id(&mut *conn, &row.task_id).await?;
        let manual_identity = self.validate_recognition(&row, &history, &checkpoint, &steps)?;
        validate_plan_steps(&row.task_id, &checkpoint, &fingerprint, &steps)?;
        let snapshot = project_snapshot(&row, &steps)?;
        let planning = self.rewrite_input(&checkpoint, snapshot)?;
        let payload = planning.to_payload();
        let input_fingerprint = planning.fingerprint();
        mp_history::step::delete_by_task_id(&mut *conn, &row.task_id).await?;
        let (requested_by, reason) = if manual_identity {
            (
                format!("{}+manual_identity", request.requested_by),
                "管理用户确认媒体身份后由智能助手重新规划",
            )
        } else {
            (
                request.requested_by.clone(),
                "智能助手核实媒体身份及季集后重新规划",
            )
        };
        sql::replan(
            &mut *conn,
            &sql::ReplanUpdate {
                id: row.id,
                planning_input: &payload,
                input_fingerprint: &input_fingerprint,
                retry_due_at: self.now_utc,
                retry_requested_by: &requested_by,
                retry_reason: reason,
                updated_at: self.updated_at,
            },
        )
        .await?;
        Ok(ReplanAccepted {
            retry_generation: row.retry_generation + 1,
            message: REPLAN_ACCEPTED.to_owned(),
        })
    }

    /// `_validate_recognition_replan`：拒绝复核、过期回执、预算耗尽或任何可能含文件副作用的
    /// 重新规划；返回本次放行是否消费了人工身份修正授权。
    fn validate_recognition(
        &self,
        row: &PendingRow,
        history: &TransferHistoryRow,
        checkpoint: &TransferPlanCheckpoint,
        steps: &[StepRow],
    ) -> TransferResult<bool> {
        if row.execution_state != "failed" {
            return Err(conflict("任务需要人工确认或正在处理，不能自动重新规划"));
        }
        if history.status == Some(true)
            || row.terminal_history_id != Some(history.id)
            || history.transfer_settlement_revision != Some(row.settlement_revision)
        {
            return Err(conflict("整理历史与任务结算版本已变化，请刷新后重试"));
        }
        let manual_identity = row
            .manual_identity_authorization_value()
            .as_ref()
            .and_then(Value::as_object)
            .is_some_and(|authorization| {
                number_equals(authorization.get("history_id"), i64::from(history.id))
                    && number_equals(
                        authorization.get("settlement_revision"),
                        i64::from(row.settlement_revision),
                    )
                    && authorization
                        .get("expires_at")
                        .and_then(Value::as_str)
                        .is_some_and(|expires| expires > self.now_utc)
            });
        let retries = i64::from(history.retry_count.unwrap_or_default().max(row.retry_count));
        if (history.auto_paused || retries >= self.max_failed_retries) && !manual_identity {
            return Err(conflict("整理任务自动重试次数已耗尽，请人工处理"));
        }
        let stage = match history.failure_stage.as_deref() {
            Some(stage) if !stage.is_empty() => stage.to_owned(),
            _ => classify_transfer_failure(checkpoint.rejection_error.as_deref(), false)
                .stage
                .as_str()
                .to_owned(),
        };
        if stage != "recognition" && stage != "planning" {
            return Err(conflict(
                "当前失败需要先修复文件或存储配置，不能自动修正识别",
            ));
        }
        let planning = TransferPlanningInput::from_payload(
            &serde_json::from_str::<Value>(&row.planning_input).unwrap_or(Value::Null),
        )?;
        if planning.fingerprint() != row.input_fingerprint
            || i64::from(row.input_version) != planning.schema_version
            || planning.meta.as_ref().is_none_or(JsonMap::is_empty)
        {
            return Err(conflict("原始规划输入不完整或已变化，不能自动重新规划"));
        }
        if checkpoint
            .rejection_error
            .as_deref()
            .is_none_or(str::is_empty)
            || !checkpoint.items.is_empty()
            || checkpoint.provider_invocation.is_some()
            || !checkpoint.legacy_transfer_providers.is_empty()
            || steps.len() != 1
        {
            return Err(conflict("已有文件操作计划或证据，不能自动替换，请人工处理"));
        }
        let step = &steps[0];
        if step.phase != "planning" || step.kind != "reject" || step.state != "succeeded" {
            return Err(conflict("存在文件操作或不确定执行证据，不能自动重新规划"));
        }
        Ok(manual_identity)
    }

    /// 以核实的媒体身份和季集改写冻结计划中的规划输入，并归档原计划与执行证据。
    fn rewrite_input(
        &self,
        checkpoint: &TransferPlanCheckpoint,
        snapshot: Value,
    ) -> TransferResult<TransferPlanningInput> {
        let request = self.request;
        let media_type = normalized_media_type(&request.media_type);
        let mut planning = checkpoint.planning_input.clone();
        let mut meta = planning.meta.clone().unwrap_or_default();
        meta.insert("type".into(), json!(media_type));
        if let Some(season) = request.season {
            meta.insert("begin_season".into(), json!(season));
            meta.insert("end_season".into(), Value::Null);
            meta.insert("total_season".into(), json!(1));
        }
        if let Some(episode) = request.episode {
            meta.insert("begin_episode".into(), json!(episode));
            meta.insert("end_episode".into(), Value::Null);
            meta.insert("total_episode".into(), json!(1));
        }
        let mut evidence = JsonMap::new();
        evidence.insert("plan".into(), Value::Object(checkpoint.to_payload()));
        evidence.insert("execution".into(), snapshot);
        evidence.insert("requested_by".into(), json!(request.requested_by));
        evidence.insert("requested_at".into(), json!(self.updated_at));
        planning.media_source = Some(request.media_source.clone());
        planning.media_id = Some(mp_history::py::strip(&request.media_id).to_owned());
        planning.media_type = Some(media_type.to_owned());
        planning.meta = Some(meta);
        planning.mediainfo = None;
        planning.episodes_info = Vec::new();
        planning
            .options
            .insert("_mediainfo_kind".into(), Value::Null);
        planning
            .options
            .insert("ai_replan_evidence".into(), Value::Object(evidence));
        planning.validate()?;
        Ok(planning)
    }
}

/// Python `==` 比较 JSON 值与整数（`1 == 1.0`、`True == 1` 均为真）：浮点按精确相等比较。
#[allow(clippy::float_cmp, clippy::cast_precision_loss)]
fn number_equals(value: Option<&Value>, expected: i64) -> bool {
    match value {
        Some(Value::Number(number)) => number.as_i64().map_or_else(
            || {
                number
                    .as_f64()
                    .is_some_and(|f| f.fract() == 0.0 && f == expected as f64)
            },
            |n| n == expected,
        ),
        Some(Value::Bool(flag)) => i64::from(*flag) == expected,
        _ => false,
    }
}

/// `_plan_identity`：恢复完整冻结计划并校验状态、版本与输入指纹。
///
/// # Errors
///
/// 状态未就绪、字段不完整、记录损坏或指纹不一致时返回 [`TransferError::ExecutionConflict`]。
pub fn plan_identity(row: &PendingRow) -> TransferResult<TransferPlanCheckpoint> {
    if row.state != TRANSFER_ADMISSION_PLANNED && row.state != TRANSFER_ADMISSION_PROVIDER_PENDING {
        return Err(conflict("整理任务尚未准备完成，请稍后再试"));
    }
    let payload = row
        .checkpoint_payload
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .filter(|value| !value.is_null());
    let (Some(version), Some(payload), Some(_)) =
        (row.checkpoint_version, payload, row.planned_at.as_ref())
    else {
        return Err(conflict(
            "整理任务计划检查点字段不完整，请重新识别文件后再整理",
        ));
    };
    let checkpoint = TransferPlanCheckpoint::from_payload(&payload)
        .map_err(|_| conflict("整理任务记录已损坏，请重新识别文件后再整理"))?;
    if i64::from(version) != checkpoint.schema_version {
        return Err(conflict("整理任务记录版本不一致，请重新识别文件后再整理"));
    }
    let expected_state = if checkpoint.is_provider_pending() {
        TRANSFER_ADMISSION_PROVIDER_PENDING
    } else {
        TRANSFER_ADMISSION_PLANNED
    };
    if checkpoint.planning_input.fingerprint() != row.input_fingerprint
        || row.state != expected_state
    {
        return Err(conflict("整理任务状态已发生变化，请刷新整理历史后再试"));
    }
    Ok(checkpoint)
}

/// `_validate_plan_steps` 在零步骤拒绝计划上的部分：序号从零连续、任务与计划指纹一致、
/// 意图为 `{"error": rejection_error}` 且操作标识可由冻结计划重算。
///
/// 只在 [`ReplanContext::validate_recognition`] 已确认唯一步骤为 `planning/reject` 之后调用；
/// 文件操作步骤与 provider 回退前计划的归属校验属于执行状态机（#47）。
fn validate_plan_steps(
    task_id: &str,
    checkpoint: &TransferPlanCheckpoint,
    fingerprint: &str,
    steps: &[StepRow],
) -> TransferResult<()> {
    if steps
        .iter()
        .enumerate()
        .any(|(index, step)| usize::try_from(step.ordinal).ok() != Some(index))
    {
        return Err(conflict("整理任务正在被其他操作处理，请稍后再试"));
    }
    let stale = || conflict("整理任务记录已失效，请重新识别文件后再整理");
    for step in steps {
        if step.task_id != task_id {
            return Err(conflict("整理任务状态已发生变化，请刷新整理历史后再试"));
        }
        if step.checkpoint_fingerprint != fingerprint {
            return Err(stale());
        }
        let payload = serde_json::from_str::<Value>(&step.intent_payload).unwrap_or(Value::Null);
        let expected = json!({"error": checkpoint.rejection_error});
        if step.phase != "planning" || step.kind != "reject" || payload != expected {
            return Err(stale());
        }
        let Value::Object(payload) = payload else {
            return Err(stale());
        };
        let operation_id = build_operation_id(
            task_id,
            &step.checkpoint_fingerprint,
            i64::from(step.ordinal),
            &step.phase,
            &step.kind,
            &payload,
        )?;
        if step.operation_id != operation_id {
            return Err(stale());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_type_is_normalized_like_from_agent() {
        assert_eq!(normalized_media_type("movie"), "电影");
        assert_eq!(normalized_media_type("tv"), "电视剧");
        assert_eq!(normalized_media_type("电视剧"), "电视剧");
    }

    #[test]
    fn number_comparison_follows_python_equality() {
        assert!(number_equals(Some(&json!(3)), 3));
        assert!(number_equals(Some(&json!(3.0)), 3));
        assert!(!number_equals(Some(&json!("3")), 3));
        assert!(number_equals(Some(&json!(true)), 1));
        assert!(!number_equals(None, 3));
    }
}
