//! 终态结算（Python `app/db/adapters/chain.py::TransactionalChainDurableEventWriter.transfer_result`
//! 的任务结算分支与 `app/chain/transfer/settlement.py::_build_transfer_result_settlement`）。
//!
//! 同一事务内：校验租约与执行检查点 → 写入（或绑定）整理历史 → 以修订号与租约 CAS 收口
//! pending（成功删除任务与步骤，失败保留终态）→ 追加连续修订的结算回执。重复调用读取已提交回执
//! 幂等返回；事务失败后若回执已由并发调用提交，同样返回该回执。
//!
//! 结果事件（outbox `transfer.*`）属于 #48，这里通过 [`SettlementEffects`] 在同一事务内交给调用方
//! 暂存；未提供时不写事件。选择主题与生成载荷所需的计划、源文件与整理结果由调用方经
//! [`SettlementEventContext`] 随结算透传（对应 Python `transfer_result` 收到的 `event_payload` 来源）。

use std::future::Future;
use std::pin::Pin;

use mp_history::pending::{self, PendingRow};
use mp_history::receipt::{self, ReceiptAppend, ReceiptRow};
use mp_history::transfer_history::{self, TransferHistoryRow, TransferHistoryWrite};
use mp_storage::FileItem;
use serde_json::Value;
use sqlx::PgConnection;

use crate::error::{ExecError, ExecResult};
use crate::model::{ExecutionCheckpoint, ExecutionState, SettlementResult, TerminalState};
use crate::plan::PlanView;
use crate::repository::{ExecutionRepository, execution_payload};
use crate::store::{self, PendingFence};
use crate::transferinfo::TransferInfo;

/// 受租约 fencing 保护的终态结算命令（`TransferResultSettlement`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettlementCommand {
    /// 任务标识。
    pub task_id: String,
    /// 执行租约。
    pub lease_token: String,
    /// 执行检查点指纹。
    pub execution_fingerprint: String,
    /// 结算方向。
    pub outcome: TerminalState,
    /// 失败原因（成功为空）。
    pub error: Option<String>,
}

/// 结算时整理历史的暂存方式。
#[derive(Debug, Clone, PartialEq)]
pub enum HistoryStage {
    /// 按任务身份写入成功或失败历史（`stage_upsert_by_transfer_task_id`）。
    Upsert(Box<TransferHistoryWrite>),
    /// 覆盖裁定不覆盖：复用同源已有成功历史并解除任务映射（`stage_bind_settlement`）。
    BindSuccess {
        /// 源路径。
        src: String,
        /// 源存储。
        storage: Option<String>,
    },
}

/// 已在事务内暂存的结算事实，供结果事件构造使用。
#[derive(Debug, Clone, PartialEq)]
pub struct StagedSettlement {
    /// 暂存后的整理历史。
    pub history: TransferHistoryRow,
    /// 结算命令。
    pub command: SettlementCommand,
    /// 本次结算结果。
    pub result: SettlementResult,
    /// 结果事件上下文（调用方未提供时为空）。
    pub event: Option<SettlementEventContext>,
}

/// 结果事件上下文：Python `__default_callback` 选择 `transfer.*` 主题与生成
/// `_transfer_result_payload` 所需的事实（冻结计划提供 meta/mediainfo 与下载器信息）。
#[derive(Debug, Clone, PartialEq)]
pub struct SettlementEventContext {
    /// 冻结计划。
    pub plan: PlanView,
    /// 源文件。
    pub fileitem: FileItem,
    /// 整理结果。
    pub transferinfo: TransferInfo,
    /// 是否为“同源已有成功记录 + 覆盖裁定不覆盖”（Python 不登记结果事件）。
    pub overwrite_declined: bool,
}

/// 结算事务内的附加效果（#48 的 outbox 事件）。
pub trait SettlementEffects: Send + Sync {
    /// 在结算事务内暂存附加写入；返回错误时整笔结算回滚。
    fn stage<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        staged: &'a StagedSettlement,
    ) -> Pin<Box<dyn Future<Output = ExecResult<()>> + Send + 'a>>;
}

const FEEDBACK_KEYS: [&str; 4] = [
    "failure_stage",
    "recovery_action",
    "cleanup_status",
    "cleanup_error",
];

/// `_normalize_legacy_fileitem_timestamps`：旧快照没有纳秒字段时忽略恢复出的空值。
fn normalize_legacy_timestamps(current: &mut Value, frozen: &Value) {
    let (Value::Object(current), Value::Object(frozen)) = (current, frozen) else {
        return;
    };
    for key in ["modify_time_ns", "change_time_ns"] {
        if !frozen.contains_key(key) && current.get(key).is_none_or(Value::is_null) {
            current.remove(key);
        }
    }
    if let (Some(Value::Array(children)), Some(Value::Array(frozen_children))) =
        (current.get_mut("children"), frozen.get("children"))
    {
        for (child, frozen_child) in children.iter_mut().zip(frozen_children) {
            normalize_legacy_timestamps(child, frozen_child);
        }
    }
}

/// `_build_transfer_result_settlement`：由执行结果与覆盖裁决构造结算命令，并核对冻结整理结果。
pub fn build_settlement(
    task_id: &str,
    lease_token: &str,
    checkpoint: &ExecutionCheckpoint,
    transferinfo: &TransferInfo,
    overwrite_declined: bool,
) -> ExecResult<SettlementCommand> {
    if task_id.is_empty() || lease_token.is_empty() {
        return Err(ExecError::lease_lost("整理终态缺少持久任务身份或租约"));
    }
    let successful = transferinfo.success || overwrite_declined;
    let outcome = if successful {
        TerminalState::Succeeded
    } else {
        TerminalState::Failed
    };
    checkpoint.validate_settlement_outcome(outcome.as_str())?;
    if let Some(Value::Object(frozen)) = checkpoint.payload.get("transferinfo") {
        let mut current = transferinfo.to_json();
        let mut frozen = frozen.clone();
        if let Value::Object(map) = &mut current {
            for key in FEEDBACK_KEYS {
                if map.get(key).is_some_and(Value::is_null) {
                    map.remove(key);
                }
            }
            for key in FEEDBACK_KEYS {
                if frozen.get(key).is_none_or(Value::is_null) {
                    frozen.remove(key);
                }
            }
            for field in ["fileitem", "target_diritem", "target_item"] {
                if let (Some(current), Some(frozen)) = (map.get_mut(field), frozen.get(field)) {
                    normalize_legacy_timestamps(current, frozen);
                }
            }
        }
        if Value::Object(frozen) != current {
            return Err(ExecError::conflict(
                "整理任务状态已发生变化，请刷新整理历史后再试",
            ));
        }
    }
    Ok(SettlementCommand {
        task_id: task_id.to_owned(),
        lease_token: lease_token.to_owned(),
        execution_fingerprint: checkpoint.fingerprint.clone(),
        outcome,
        error: (!successful).then(|| {
            transferinfo
                .message
                .clone()
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "整理失败".to_owned())
        }),
    })
}

/// `_validate_receipt`：重放请求与回执的终态身份必须完全一致。
fn validate_receipt(receipt: &ReceiptRow, command: &SettlementCommand) -> ExecResult<()> {
    let expected_status = command.outcome == TerminalState::Succeeded;
    if receipt.task_id != command.task_id
        || receipt.outcome != command.outcome.as_str()
        || receipt.execution_fingerprint != command.execution_fingerprint
        || receipt.lease_token != command.lease_token
        || receipt.history_status != expected_status
        || receipt.error != command.error
    {
        return Err(ExecError::conflict("整理终态与 durable 回执不一致"));
    }
    Ok(())
}

/// `_read_settlement_result`：识别已提交终态并幂等返回；未结算时返回空。
pub async fn read_settlement_result(
    conn: &mut PgConnection,
    command: &SettlementCommand,
) -> ExecResult<Option<SettlementResult>> {
    let pending = pending::get_by_task_id(&mut *conn, &command.task_id).await?;
    let latest = receipt::get_latest_by_task_id(&mut *conn, &command.task_id).await?;
    let receipt = receipt::get_by_identity(
        &mut *conn,
        &command.task_id,
        &command.execution_fingerprint,
        &command.lease_token,
        command.outcome.as_str(),
    )
    .await?;
    let failed = pending
        .as_ref()
        .is_some_and(|p| p.execution_state == ExecutionState::Failed.as_str());
    if let Some(pending) = pending.as_ref().filter(|_| failed) {
        let consistent = latest.as_ref().is_some_and(|latest| {
            pending.terminal_history_id == Some(latest.history_id)
                && pending.settlement_revision == latest.settlement_revision
                && pending.execution_fingerprint.as_deref()
                    == Some(latest.execution_fingerprint.as_str())
                && latest.outcome == "failed"
                && !latest.pending_deleted
        });
        if !consistent {
            return Err(ExecError::conflict("失败终态与最新结算回执不一致"));
        }
    }
    if let Some(receipt) = receipt {
        validate_receipt(&receipt, command)?;
        return Ok(Some(SettlementResult {
            history_id: receipt.history_id,
            settlement_revision: receipt.settlement_revision,
            pending_deleted: receipt.pending_deleted,
            already_settled: true,
        }));
    }
    match pending {
        None if latest.is_none() => Err(ExecError::conflict(
            "pending 已不存在且没有可验证的终态回执",
        )),
        None => Err(ExecError::conflict("整理终态与 durable 回执不一致")),
        Some(_) if !failed => Ok(None),
        Some(_) => Err(ExecError::conflict("失败终态缺少匹配的结算回执")),
    }
}

/// `_settlement_revision`：读取 CAS 基准修订号并校验执行身份。
fn settlement_revision(
    pending: Option<&PendingRow>,
    command: &SettlementCommand,
    now_utc: &str,
) -> ExecResult<i32> {
    let pending = pending.ok_or_else(|| ExecError::lease_lost("整理任务 pending 已不存在"))?;
    if pending.lease_token.as_deref() != Some(command.lease_token.as_str())
        || pending
            .lease_expires_at
            .as_deref()
            .is_none_or(|expires| expires <= now_utc)
    {
        return Err(ExecError::lease_lost("整理任务租约已失效或被接管"));
    }
    if pending.execution_state != ExecutionState::Settling.as_str()
        || pending.execution_fingerprint.as_deref() != Some(command.execution_fingerprint.as_str())
    {
        return Err(ExecError::conflict("整理终态与执行检查点不匹配"));
    }
    let payload = execution_payload(pending).unwrap_or(Value::Null);
    let checkpoint = ExecutionCheckpoint::from_payload(&payload, &command.execution_fingerprint)?;
    if pending.execution_version != Some(checkpoint.version) {
        return Err(ExecError::conflict("整理执行检查点列版本与内容不一致"));
    }
    checkpoint.validate_settlement_outcome(command.outcome.as_str())?;
    Ok(pending.settlement_revision)
}

impl ExecutionRepository {
    /// `transfer_result(settlement=...)`：原子写历史、pending 终态与结算回执。
    ///
    /// `event` 原样放入交给 `effects` 的 [`StagedSettlement`]，不参与结算本身。
    pub async fn settle(
        &self,
        command: &SettlementCommand,
        history: &HistoryStage,
        effects: Option<&dyn SettlementEffects>,
        event: Option<&SettlementEventContext>,
    ) -> ExecResult<SettlementResult> {
        let mut conn = self.pool().acquire().await?;
        if let Some(result) = read_settlement_result(&mut conn, command).await? {
            return Ok(result);
        }
        drop(conn);
        match self.settle_once(command, history, effects, event).await {
            Ok(result) => Ok(result),
            Err(error)
                if error.is_unique_violation()
                    || matches!(
                        error,
                        ExecError::Conflict(_) | ExecError::LeaseLost(_) | ExecError::Invalid(_)
                    ) =>
            {
                let mut conn = self.pool().acquire().await?;
                match read_settlement_result(&mut conn, command).await? {
                    Some(replay) => Ok(replay),
                    None => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn settle_once(
        &self,
        command: &SettlementCommand,
        history: &HistoryStage,
        effects: Option<&dyn SettlementEffects>,
        event: Option<&SettlementEventContext>,
    ) -> ExecResult<SettlementResult> {
        let mut tx = self.pool().begin().await?;
        let times = self.times();
        let current = pending::get_by_task_id(&mut tx, &command.task_id).await?;
        let expected_revision = settlement_revision(current.as_ref(), command, &times.utc)?;
        let next_revision = expected_revision + 1;
        let staged = match history {
            HistoryStage::Upsert(write) => Some(
                transfer_history::upsert_by_transfer_task_id(
                    &mut tx,
                    &command.task_id,
                    next_revision,
                    command.outcome == TerminalState::Failed,
                    write,
                    &times.local,
                )
                .await?,
            ),
            HistoryStage::BindSuccess { src, storage } => {
                transfer_history::bind_settlement(&mut tx, src, storage.as_deref()).await?
            }
        };
        let Some(staged) = staged else {
            return Err(ExecError::Runtime(
                "整理历史暂存失败，无法登记 durable 结果事件".into(),
            ));
        };
        let status = staged.status.unwrap_or(false);
        if status != (command.outcome == TerminalState::Succeeded) {
            return Err(ExecError::conflict("整理终态与历史状态不一致"));
        }
        let pending_deleted = self
            .stage_pending_terminal(&mut tx, command, expected_revision, staged.id)
            .await?;
        let settled_at = self.clock().utc_isoformat();
        receipt::stage_append(
            &mut tx,
            &ReceiptAppend {
                task_id: command.task_id.clone(),
                history_id: staged.id,
                settlement_revision: next_revision,
                outcome: command.outcome.as_str().to_owned(),
                execution_fingerprint: command.execution_fingerprint.clone(),
                lease_token: command.lease_token.clone(),
                history_status: status,
                src: staged.src.clone(),
                src_storage: Some(staged.src_storage.clone()),
                pending_deleted,
                error: command.error.clone(),
                settled_at,
            },
        )
        .await?;
        let result = SettlementResult {
            history_id: staged.id,
            settlement_revision: next_revision,
            pending_deleted,
            already_settled: false,
        };
        if let Some(effects) = effects {
            let staged = StagedSettlement {
                history: staged,
                command: command.clone(),
                result,
                event: event.cloned(),
            };
            effects.stage(&mut tx, &staged).await?;
        }
        tx.commit().await?;
        Ok(result)
    }

    /// `_stage_pending_terminal`：以同一修订和租约 CAS 收口 pending，成功时同时清理步骤。
    async fn stage_pending_terminal(
        &self,
        conn: &mut PgConnection,
        command: &SettlementCommand,
        expected_revision: i32,
        history_id: i32,
    ) -> ExecResult<bool> {
        let times = self.times();
        let (updated, pending_deleted) = if command.outcome == TerminalState::Succeeded {
            mp_history::step::delete_by_task_id(&mut *conn, &command.task_id).await?;
            let updated = pending::delete_terminal_success(
                &mut *conn,
                &command.task_id,
                &command.lease_token,
                &command.execution_fingerprint,
                expected_revision,
                &times.utc,
            )
            .await?;
            (updated, true)
        } else {
            let fence = PendingFence {
                task_id: &command.task_id,
                lease_token: &command.lease_token,
                now_utc: &times.utc,
                updated_at: &times.local,
            };
            let updated = store::stage_terminal_failure(
                &mut *conn,
                &fence,
                &command.execution_fingerprint,
                expected_revision,
                history_id,
                command.error.as_deref(),
            )
            .await?;
            (updated, false)
        };
        if updated != 1 {
            let current = pending::get_by_task_id(&mut *conn, &command.task_id).await?;
            let lease_valid = current.is_some_and(|p| {
                p.lease_token.as_deref() == Some(command.lease_token.as_str())
                    && p.lease_expires_at
                        .as_deref()
                        .is_some_and(|expires| expires > times.utc.as_str())
            });
            if !lease_valid {
                return Err(ExecError::lease_lost(
                    "整理任务租约已失效或被其他 worker 接管",
                ));
            }
            return Err(ExecError::conflict("整理终态结算版本发生冲突"));
        }
        Ok(pending_deleted)
    }
}
