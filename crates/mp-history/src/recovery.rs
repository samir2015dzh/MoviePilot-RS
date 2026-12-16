//! 失败或损坏整理任务的用户恢复（Python `TransferRecoveryCommand.discard_failed`、
//! `discard_corrupt_by_history` 与 `TransferExecutionCommand.request_replan` 的持久层前置校验）。
//!
//! 每个操作在独立短事务中执行：提前返回的分支回滚，已取得的恢复权（清除过期租约）随之撤销。

use sqlx::{PgPool, Postgres, Transaction};

use crate::clock::HistoryClock;
use crate::error::{HistoryError, HistoryResult};
use crate::{pending, step, transfer_history};

/// 持久执行状态：已结算为失败。
pub const EXECUTION_FAILED: &str = "failed";
/// 持久执行状态：等待人工复核。
pub const EXECUTION_MANUAL_REVIEW: &str = "manual_review";
/// 持久执行状态的全部取值（`TransferExecutionState`）。
pub const EXECUTION_STATES: [&str; 6] = [
    "not_started",
    "running",
    "retry_wait",
    "settling",
    EXECUTION_FAILED,
    EXECUTION_MANUAL_REVIEW,
];
/// 准入状态：已冻结计划。
pub const ADMISSION_PLANNED: &str = "planned";
/// 准入状态：等待整理提供方。
pub const ADMISSION_PROVIDER_PENDING: &str = "provider_pending";

/// `TransferFailureDiscardResult`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscardResult {
    /// 是否已放弃（或已被其他操作放弃）。
    pub discarded: bool,
    /// 放弃时读取到的执行状态（无法解析时为 `None`）。
    pub state: Option<String>,
    /// 提示。
    pub message: String,
}

impl DiscardResult {
    fn new(discarded: bool, state: Option<String>, message: &str) -> Self {
        Self {
            discarded,
            state,
            message: message.to_owned(),
        }
    }
}

fn known_state(value: &str) -> Option<String> {
    EXECUTION_STATES.contains(&value).then(|| value.to_owned())
}

async fn rollback(tx: Transaction<'_, Postgres>) -> HistoryResult<()> {
    tx.rollback().await?;
    Ok(())
}

/// 用户恢复操作（放弃失败任务、放弃损坏任务、重新规划前置校验）。
#[derive(Debug, Clone)]
pub struct TransferRecovery {
    pool: PgPool,
    clock: HistoryClock,
}

impl TransferRecovery {
    /// 绑定连接池与时钟（租约比较用 UTC 定宽时间）。
    #[must_use]
    pub fn new(pool: PgPool, clock: HistoryClock) -> Self {
        Self { pool, clock }
    }

    /// `discard_failed`：原子删除指定失败任务、步骤证据并解除历史映射。
    pub async fn discard_failed(
        &self,
        task_id: &str,
        history_id: i32,
        settlement_revision: i32,
    ) -> HistoryResult<DiscardResult> {
        if task_id.is_empty() || history_id <= 0 || settlement_revision <= 0 {
            return Err(HistoryError::invalid(
                "放弃失败整理任务缺少任务、历史或结算版本",
            ));
        }
        let now_utc = self.clock.lease_text();
        let mut tx = self.pool.begin().await?;
        let Some(row) = pending::get_by_task_id(&mut tx, task_id).await? else {
            let history = transfer_history::get(&mut tx, history_id).await?;
            rollback(tx).await?;
            return Ok(if history.is_none_or(|h| h.transfer_task_id.is_none()) {
                DiscardResult::new(true, None, "整理任务已被其他操作放弃")
            } else {
                DiscardResult::new(false, None, "没有找到对应的整理任务，请刷新后重试")
            });
        };
        let Some(state) = known_state(&row.execution_state) else {
            rollback(tx).await?;
            return Err(HistoryError::invalid(format!(
                "'{}' is not a valid TransferExecutionState",
                row.execution_state
            )));
        };
        if state != EXECUTION_FAILED {
            rollback(tx).await?;
            let message = if state == EXECUTION_MANUAL_REVIEW {
                "这条整理任务需要先完成人工确认，再重试"
            } else {
                "这条整理任务当前无法放弃，请刷新后重试"
            };
            return Ok(DiscardResult::new(false, Some(state), message));
        }
        if row.terminal_history_id != Some(history_id)
            || row.settlement_revision != settlement_revision
        {
            rollback(tx).await?;
            return Ok(DiscardResult::new(
                false,
                Some(state),
                "整理任务状态已变化，请刷新后重试",
            ));
        }
        if !pending::clear_inactive_claim(&mut tx, task_id, &row.execution_state, &now_utc).await? {
            rollback(tx).await?;
            return Ok(DiscardResult::new(
                false,
                Some(state),
                "整理任务正在处理中或状态已变化，暂时无法放弃，请稍后重试",
            ));
        }
        let deleted =
            pending::delete_terminal_failure(&mut tx, task_id, history_id, settlement_revision)
                .await?;
        if deleted != 1 {
            let current = pending::get_by_task_id(&mut tx, task_id).await?;
            let history = transfer_history::get(&mut tx, history_id).await?;
            rollback(tx).await?;
            if current.is_none() && history.is_none_or(|h| h.transfer_task_id.is_none()) {
                return Ok(DiscardResult::new(true, None, "整理任务已被其他操作放弃"));
            }
            return Ok(DiscardResult::new(
                false,
                current.and_then(|p| known_state(&p.execution_state)),
                "整理任务状态已变化，请刷新后重试",
            ));
        }
        step::delete_by_task_id(&mut tx, task_id).await?;
        let detached = transfer_history::detach_failed_transfer_task(
            &mut tx,
            history_id,
            task_id,
            settlement_revision,
        )
        .await?;
        if detached != 1 {
            rollback(tx).await?;
            return Err(HistoryError::conflict(
                "整理失败记录清理未完成，请刷新整理历史后再试",
            ));
        }
        tx.commit().await?;
        Ok(DiscardResult::new(
            true,
            Some(EXECUTION_FAILED.to_owned()),
            "已放弃这条失败的整理任务",
        ))
    }

    /// `discard_corrupt_by_history`：无活动租约时删除损坏任务与步骤，并解除历史绑定（保留历史）。
    pub async fn discard_corrupt_by_history(
        &self,
        task_id: &str,
        history_id: i32,
    ) -> HistoryResult<DiscardResult> {
        if task_id.is_empty() || history_id <= 0 {
            return Err(HistoryError::invalid("放弃损坏任务缺少任务或历史"));
        }
        let now_utc = self.clock.lease_text();
        let mut tx = self.pool.begin().await?;
        let row: Option<(i32, String)> =
            sqlx::query_as("SELECT id, execution_state FROM transferpending WHERE task_id = $1")
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await?;
        let history = transfer_history::get(&mut tx, history_id).await?;
        let Some((pending_id, execution_state)) = row else {
            rollback(tx).await?;
            return Ok(DiscardResult::new(true, None, "整理任务已被清理"));
        };
        let state = known_state(&execution_state);
        if history.is_none_or(|h| h.transfer_task_id.as_deref() != Some(task_id)) {
            rollback(tx).await?;
            return Ok(DiscardResult::new(
                false,
                state,
                "整理历史与任务绑定已变化，请刷新后重试",
            ));
        }
        if !pending::clear_inactive_claim(&mut tx, task_id, &execution_state, &now_utc).await? {
            rollback(tx).await?;
            return Ok(DiscardResult::new(
                false,
                state,
                "整理任务正在处理中或状态已变化，暂时无法放弃",
            ));
        }
        transfer_history::clear_task_mapping(&mut tx, history_id).await?;
        step::delete_by_task_id(&mut tx, task_id).await?;
        pending::delete_by_id(&mut tx, pending_id).await?;
        tx.commit().await?;
        Ok(DiscardResult::new(true, state, "已放弃损坏整理任务"))
    }

    /// `request_replan` 的持久层前置校验：历史绑定、任务存在、恢复权与计划检查点字段。
    ///
    /// 校验通过后仍需解析冻结计划（`TransferPlanCheckpoint`）并改写规划输入，该部分随整理执行核心
    /// （#46）移植；这里在事务回滚后返回 [`HistoryError::Conflict`]，不改动任何持久状态。
    pub async fn request_replan(&self, request: &ReplanRequest) -> HistoryResult<ReplanAccepted> {
        request.validate()?;
        let now_utc = self.clock.lease_text();
        let mut tx = self.pool.begin().await?;
        let result = Self::replan_checks(&mut tx, request, &now_utc).await;
        rollback(tx).await?;
        result?;
        Err(HistoryError::conflict(REPLAN_UNAVAILABLE))
    }

    async fn replan_checks(
        tx: &mut Transaction<'_, Postgres>,
        request: &ReplanRequest,
        now_utc: &str,
    ) -> HistoryResult<()> {
        let history = transfer_history::get(tx, request.history_id).await?;
        if history.is_none_or(|h| {
            h.transfer_task_id.as_deref() != Some(request.task_id.as_str())
                || h.transfer_settlement_revision != Some(request.settlement_revision)
        }) {
            return Err(HistoryError::conflict(
                "分析期间整理历史或结算版本已变化，请重新分析",
            ));
        }
        let Some(row) = pending::get_by_task_id(tx, &request.task_id).await? else {
            return Err(HistoryError::conflict(
                "没有找到对应的失败整理任务，请刷新后重试",
            ));
        };
        if !pending::clear_inactive_claim(tx, &row.task_id, &row.execution_state, now_utc).await? {
            return Err(HistoryError::conflict(
                "整理任务正在处理中，暂时无法重新规划",
            ));
        }
        if row.state != ADMISSION_PLANNED && row.state != ADMISSION_PROVIDER_PENDING {
            return Err(HistoryError::conflict("整理任务尚未准备完成，请稍后再试"));
        }
        if row.checkpoint_version.is_none()
            || row.checkpoint_payload.is_none()
            || row.planned_at.is_none()
        {
            return Err(HistoryError::conflict(
                "整理任务计划检查点字段不完整，请重新识别文件后再整理",
            ));
        }
        Ok(())
    }
}

/// 冻结计划解析随整理执行核心移植前，通过前置校验的重新规划请求得到的提示。
pub const REPLAN_UNAVAILABLE: &str = "当前版本尚未接入整理执行核心，暂时无法重新规划，请稍后重试";

/// `request_replan` 的参数（`TransferExecutionCommand.request_replan`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplanRequest {
    /// 当前失败回执的历史标识。
    pub history_id: i32,
    /// 分析开始时历史关联的持久任务。
    pub task_id: String,
    /// 分析开始时的结算版本。
    pub settlement_revision: i32,
    /// 已核实的媒体来源（规范值）。
    pub media_source: String,
    /// 已核实的来源原生标识。
    pub media_id: String,
    /// `movie` 或 `tv`。
    pub media_type: String,
    /// 修正后的季号。
    pub season: Option<i64>,
    /// 修正后的单集集号。
    pub episode: Option<i64>,
    /// 请求身份。
    pub requested_by: String,
}

/// 被接纳的重新规划（整理执行核心接入后使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplanAccepted {
    /// 新的重试代数。
    pub retry_generation: i32,
    /// 提示。
    pub message: String,
}

impl ReplanRequest {
    /// 命令层参数校验（`ValueError` 文案）。
    pub fn validate(&self) -> HistoryResult<()> {
        if self.history_id <= 0
            || self.settlement_revision <= 0
            || [
                &self.task_id,
                &self.media_source,
                &self.media_id,
                &self.media_type,
                &self.requested_by,
            ]
            .iter()
            .any(|value| value.is_empty())
        {
            return Err(HistoryError::invalid(
                "重新规划缺少历史、媒体身份或请求身份",
            ));
        }
        let movie = match self.media_type.as_str() {
            "movie" | "电影" => true,
            "tv" | "电视剧" => false,
            _ => return Err(HistoryError::invalid("识别修正只支持 movie 或 tv")),
        };
        let media_id = crate::py::strip(&self.media_id);
        if media_id.is_empty() || media_id == "0" {
            return Err(HistoryError::invalid("media_id 必须是非零的来源原生 ID"));
        }
        if self.season.is_some_and(|s| s < 0) || self.episode.is_some_and(|e| e < 1) {
            return Err(HistoryError::invalid("季集修正超出有效范围"));
        }
        if movie && (self.season.is_some() || self.episode.is_some()) {
            return Err(HistoryError::invalid("电影识别修正不能指定季集"));
        }
        Ok(())
    }
}
