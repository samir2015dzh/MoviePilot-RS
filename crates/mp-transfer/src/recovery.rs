//! 失败任务的只读接管校验与人工身份授权（Python `app/application/transfer/recovery.py` 的
//! `ai_takeover_rejection`、`TransferExecutionCommand.grant_manual_identity_authorization` 与
//! `TransactionalTransferExecutionRepository` 的 `get_snapshot`/`grant_manual_identity_authorization`）。
//!
//! 人工身份授权是识别修正重新规划（[`crate::replan`]）一次性消费的短期凭据：绑定失败历史与结算
//! 版本，30 分钟内有效，覆盖写入 `transferpending.manual_identity_authorization`，不保存授权历史。

use mp_history::HistoryClock;
use mp_history::clock::{add_seconds, lease_text_at};
use mp_history::pending;
use mp_history::py::{json_text, strip};
use mp_history::transfer_history;
use serde_json::json;
use sqlx::{PgConnection, PgPool};

use crate::error::{TransferError, TransferResult};
use crate::execution::ExecutionSnapshot;

/// 人工身份授权有效期（秒）。
pub const MANUAL_IDENTITY_AUTHORIZATION_TTL_SECONDS: i64 = 30 * 60;
/// 接管拒绝：任务与历史已变化。
pub const TAKEOVER_CHANGED: &str = "整理任务与历史状态已变化，请刷新后重试";
/// 接管拒绝：任务等待人工确认。
pub const TAKEOVER_MANUAL_REVIEW: &str = "这条整理任务需要先完成人工确认，再交给智能助手";
/// 接管拒绝：任务仍在处理或等待重试。
pub const TAKEOVER_BUSY: &str = "整理任务正在处理或等待重试，请等待当前任务结束";

/// `ai_takeover_rejection` 的判定部分：给定最新执行快照，返回不允许接管的原因。
#[must_use]
pub fn takeover_rejection(
    history_id: i32,
    snapshot: Option<&ExecutionSnapshot>,
) -> Option<&'static str> {
    let Some(snapshot) = snapshot.filter(|s| s.terminal_history_id == Some(history_id)) else {
        return Some(TAKEOVER_CHANGED);
    };
    match snapshot.state.as_str() {
        "manual_review" => Some(TAKEOVER_MANUAL_REVIEW),
        "failed" => None,
        _ => Some(TAKEOVER_BUSY),
    }
}

/// 失败任务恢复相关的持久读写。
#[derive(Debug, Clone)]
pub struct TransferRecoveryRepository {
    pool: PgPool,
    clock: HistoryClock,
}

impl TransferRecoveryRepository {
    /// 创建仓储。
    #[must_use]
    pub fn new(pool: PgPool, clock: HistoryClock) -> Self {
        Self { pool, clock }
    }

    /// `get_snapshot`：一次只读读取任务执行快照；任务不存在为 `None`。
    ///
    /// # Errors
    ///
    /// 执行检查点或步骤记录无效时返回与 Python 相同的错误；数据库错误原样返回。
    pub async fn get_snapshot(&self, task_id: &str) -> TransferResult<Option<ExecutionSnapshot>> {
        let mut conn = self.pool.acquire().await?;
        let Some(row) = pending::get_by_task_id(&mut conn, task_id).await? else {
            return Ok(None);
        };
        let steps = mp_history::step::list_by_task_id(&mut conn, task_id).await?;
        ExecutionSnapshot::project(&row, &steps).map(Some)
    }

    /// `ai_takeover_rejection`：只读核对 AI 接管入口的任务归属，允许时为 `None`。
    ///
    /// 旧历史没有关联任务（`task_id` 为空）时直接允许。
    ///
    /// # Errors
    ///
    /// 同 [`Self::get_snapshot`]。
    pub async fn ai_takeover_rejection(
        &self,
        history_id: i32,
        task_id: Option<&str>,
    ) -> TransferResult<Option<&'static str>> {
        let Some(task_id) = task_id.filter(|task_id| !task_id.is_empty()) else {
            return Ok(None);
        };
        let snapshot = self.get_snapshot(task_id).await?;
        Ok(takeover_rejection(history_id, snapshot.as_ref()))
    }

    /// `grant_manual_identity_authorization`：为失败历史登记一份 30 分钟有效的身份修正授权，
    /// 覆盖任务当前的授权槽。历史、任务状态或结算版本已变化（或任务仍持有有效租约）时为 `false`。
    ///
    /// # Errors
    ///
    /// 缺少历史、结算版本或任务时为 [`TransferError::Invalid`]；数据库错误原样返回。
    pub async fn grant_manual_identity_authorization(
        &self,
        history_id: i32,
        task_id: &str,
        settlement_revision: i32,
    ) -> TransferResult<bool> {
        let task_id = strip(task_id);
        if history_id <= 0 || settlement_revision <= 0 || task_id.is_empty() {
            return Err(TransferError::invalid("人工授权缺少历史、结算版本或任务"));
        }
        let now = self.clock.now();
        let now_utc = lease_text_at(now);
        let expires_at = lease_text_at(add_seconds(now, MANUAL_IDENTITY_AUTHORIZATION_TTL_SECONDS));
        let mut tx = self.pool.begin().await?;
        let granted = grant(
            &mut tx,
            history_id,
            task_id,
            settlement_revision,
            &now_utc,
            &expires_at,
        )
        .await;
        match granted {
            Ok(true) => {
                tx.commit().await?;
                Ok(true)
            }
            Ok(false) => {
                tx.rollback().await?;
                Ok(false)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }
}

async fn grant(
    conn: &mut PgConnection,
    history_id: i32,
    task_id: &str,
    settlement_revision: i32,
    now_utc: &str,
    expires_at: &str,
) -> TransferResult<bool> {
    let history = transfer_history::get(&mut *conn, history_id).await?;
    let row = pending::get_by_task_id(&mut *conn, task_id).await?;
    let (Some(history), Some(row)) = (history, row) else {
        return Ok(false);
    };
    if history.transfer_task_id.as_deref() != Some(task_id)
        || history.transfer_settlement_revision != Some(settlement_revision)
        || row.execution_state != "failed"
        || row.terminal_history_id != Some(history_id)
        || row.settlement_revision != settlement_revision
    {
        return Ok(false);
    }
    if !pending::clear_inactive_claim(&mut *conn, task_id, &row.execution_state, now_utc).await? {
        return Ok(false);
    }
    let authorization = json!({
        "history_id": history_id,
        "settlement_revision": settlement_revision,
        "expires_at": expires_at,
    });
    sqlx::query(
        "UPDATE transferpending SET manual_identity_authorization = $1::json WHERE task_id = $2",
    )
    .bind(json_text(Some(&authorization)))
    .bind(task_id)
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(state: &str, terminal: Option<i32>) -> ExecutionSnapshot {
        ExecutionSnapshot {
            task_id: "t".into(),
            state: state.into(),
            checkpoint: None,
            retry_generation: 0,
            retry_count: 0,
            retry_due_at: None,
            settlement_revision: 1,
            terminal_history_id: terminal,
            last_error: None,
            steps: Vec::new(),
        }
    }

    #[test]
    fn takeover_rules_follow_python_order() {
        assert_eq!(takeover_rejection(1, None), Some(TAKEOVER_CHANGED));
        assert_eq!(
            takeover_rejection(1, Some(&snapshot("failed", Some(2)))),
            Some(TAKEOVER_CHANGED)
        );
        assert_eq!(
            takeover_rejection(1, Some(&snapshot("manual_review", Some(1)))),
            Some(TAKEOVER_MANUAL_REVIEW)
        );
        assert_eq!(
            takeover_rejection(1, Some(&snapshot("retry_wait", Some(1)))),
            Some(TAKEOVER_BUSY)
        );
        assert_eq!(
            takeover_rejection(1, Some(&snapshot("failed", Some(1)))),
            None
        );
    }
}
