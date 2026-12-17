//! AI 队列与失败接管使用的持久整理任务端口（Python `TransferExecutionRepository.get_snapshot` 与
//! `TransferExecutionCommand` 的身份修正授权、重新规划，以及 `ai_takeover_rejection`）。
//!
//! 端口抽象只为契约回放替换持久任务（Python 契约同样以替身注入）；接管判定、执行快照、授权与重新规划
//! 全部复用 `mp-transfer`（#46）：生产实现 [`PgExecutionPort`] 委托
//! [`TransferRecoveryRepository`] 与 [`TransferReplan`]，判定用 [`takeover_rejection`]。

use mp_history::HistoryClock;
use mp_history::recovery::ReplanRequest;
use mp_runtime::event::BoxFuture;
use mp_transfer::error::{TransferError, TransferResult};
pub use mp_transfer::execution::ExecutionSnapshot;
use mp_transfer::recovery::{TransferRecoveryRepository, takeover_rejection};
use mp_transfer::replan::TransferReplan;
use sqlx::PgPool;

/// 失败终态（`TransferExecutionState.FAILED`）。
pub const STATE_FAILED: &str = "failed";

/// 重新规划请求的结果（`TransferReplanResult` 的 `accepted`、`message`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplanOutcome {
    /// 是否已接纳。
    pub accepted: bool,
    /// 提示。
    pub message: String,
}

/// 持久整理任务端口。
///
/// `request_replan` 返回 [`TransferError::Invalid`] 或 [`TransferError::ExecutionConflict`] 表示请求被
/// 拒绝（Python `ValueError`、`TransferExecutionConflictError`），其余错误按存储故障向上传播。
pub trait TransferExecutionPort: Send + Sync {
    /// 读取任务执行快照；任务不存在时为 `None`。
    fn get_snapshot<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFuture<'a, TransferResult<Option<ExecutionSnapshot>>>;

    /// 为失败历史登记一份短期身份修正授权，历史或任务已变化时返回 `false`。
    fn grant_manual_identity_authorization<'a>(
        &'a self,
        history_id: i32,
        task_id: &'a str,
        settlement_revision: i32,
    ) -> BoxFuture<'a, TransferResult<bool>>;

    /// 以已核实的媒体身份重新规划失败任务；`raw_max_failed_retries` 为失败重试上限配置原值。
    fn request_replan<'a>(
        &'a self,
        request: &'a ReplanRequest,
        raw_max_failed_retries: i64,
    ) -> BoxFuture<'a, TransferResult<ReplanOutcome>>;
}

/// `ai_takeover_rejection`：只读核对 AI 接管入口的任务归属；允许接管时返回 `None`。
///
/// 旧历史没有关联任务时直接允许；判定规则为 `mp-transfer` 的 [`takeover_rejection`]。
///
/// # Errors
///
/// 读取执行快照失败时原样返回。
pub async fn ai_takeover_rejection(
    history_id: i32,
    task_id: Option<&str>,
    port: &dyn TransferExecutionPort,
) -> TransferResult<Option<&'static str>> {
    let Some(task_id) = task_id.filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    let snapshot = port.get_snapshot(task_id).await?;
    Ok(takeover_rejection(history_id, snapshot.as_ref()))
}

/// 基于 `mp-transfer` 的生产端口。
#[derive(Debug, Clone)]
pub struct PgExecutionPort {
    recovery: TransferRecoveryRepository,
    replan: TransferReplan,
}

impl PgExecutionPort {
    /// 绑定连接池与时钟。
    #[must_use]
    pub fn new(pool: PgPool, clock: HistoryClock) -> Self {
        Self {
            recovery: TransferRecoveryRepository::new(pool.clone(), clock.clone()),
            replan: TransferReplan::new(pool, clock),
        }
    }
}

impl TransferExecutionPort for PgExecutionPort {
    fn get_snapshot<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFuture<'a, TransferResult<Option<ExecutionSnapshot>>> {
        Box::pin(self.recovery.get_snapshot(task_id))
    }

    fn grant_manual_identity_authorization<'a>(
        &'a self,
        history_id: i32,
        task_id: &'a str,
        settlement_revision: i32,
    ) -> BoxFuture<'a, TransferResult<bool>> {
        Box::pin(self.recovery.grant_manual_identity_authorization(
            history_id,
            task_id,
            settlement_revision,
        ))
    }

    fn request_replan<'a>(
        &'a self,
        request: &'a ReplanRequest,
        raw_max_failed_retries: i64,
    ) -> BoxFuture<'a, TransferResult<ReplanOutcome>> {
        Box::pin(async move {
            let accepted = self
                .replan
                .request_replan(request, raw_max_failed_retries)
                .await?;
            Ok(ReplanOutcome {
                accepted: true,
                message: accepted.message,
            })
        })
    }
}

/// 请求被拒绝（参数无效或执行冲突）时的提示；其他错误返回 `None`。
#[must_use]
pub fn rejection_message(error: &TransferError) -> Option<&str> {
    match error {
        TransferError::Invalid(message) | TransferError::ExecutionConflict(message) => {
            Some(message)
        }
        _ => None,
    }
}
