//! 已冻结计划任务的执行与结算编排（Python `app/chain/transfer/plan.py` 的
//! `__handle_planned_transfer`、`_plan_checkpoint_and_execute`、`__execute_planning_rejection`、
//! `__restore_settling_transfer_result`，`app/chain/transfer/settlement.py::__default_callback`
//! 的持久结算部分，以及 `app/chain/transfer/execution.py::__handle_transfer_execution_error`）。
//!
//! 调用方（#46 的准入与租约调度）负责取得任务租约；这里只消费已冻结计划：恢复 `settling` 结果或
//! 执行规划拒绝、宿主计划步骤，建立执行检查点，再以租约 fencing 原子结算整理历史与任务终态。
//! 失败计数缓存只在结算提交后更新。未记账异常隔离为人工复核；无法恢复的计划冲突清理任务。

use std::future::Future;
use std::pin::Pin;

use mp_history::retry::{FileFingerprint, RetryPolicy};
use mp_history::transfer_history::TransferHistoryWrite;
use mp_history::write::{FailureCounters, HistoryContext, failure_fields, success_fields};
use mp_history::{pending, transfer_history};
use mp_storage::FileItem;
use serde_json::{Map, Value};

use crate::error::ExecError;
use crate::facts::{media_facts, meta_facts, source_facts, transfer_facts};
use crate::handler::{HandlerEnv, PlanExecutor};
use crate::model::{
    ExecutionOutcome, ExecutionState, Observation, ObservationState, SettlementResult, StepResult,
};
use crate::plan::PlanView;
use crate::repository::{ExecutionRepository, pending_plan};
use crate::runner::{FaultHook, RunError, RunResult, StepRunner, inject};
use crate::settlement::{
    HistoryStage, SettlementEffects, SettlementEventContext, build_settlement,
};
use crate::transferinfo::{TransferInfo, fileitem_from_json};

/// 重试预算耗尽时的统一失败原因。
pub const EXHAUSTED_MESSAGE: &str = "整理操作多次失败，请稍后重试";
/// 转入人工复核时返回给调用方的提示。
pub const MANUAL_REVIEW_MESSAGE: &str = "整理任务已转入人工复核，请打开整理队列查看详情";
/// 其它执行异常返回给调用方的提示。
pub const FAILURE_MESSAGE: &str = "整理任务处理失败，请稍后重试";

const INCOMPLETE: &str = "整理任务记录不完整，请重新识别文件后再整理";

/// 已结算任务的事实，供下载器联动、刮削与通知（#48）使用。
#[derive(Debug, Clone)]
pub struct SettledTask {
    /// 冻结计划。
    pub plan: PlanView,
    /// 源文件。
    pub fileitem: FileItem,
    /// 整理结果。
    pub transferinfo: TransferInfo,
    /// 结算结果。
    pub settlement: SettlementResult,
    /// 是否为“同源已有成功记录 + 覆盖裁定不覆盖”。
    pub overwrite_declined: bool,
    /// 失败结算时的累计失败次数。
    pub retry_count: i64,
    /// 失败结算时是否已达到自动整理暂停阈值。
    pub auto_paused: bool,
    /// 任务所属的整理批次（[`TaskExecutor::transfer_batch_id`]）。
    pub transfer_batch_id: Option<String>,
}

impl SettledTask {
    /// 规划输入中的下载器。
    #[must_use]
    pub fn downloader(&self) -> Option<&str> {
        option_text(&self.plan.planning_input, "downloader")
    }

    /// 规划输入中的种子 hash。
    #[must_use]
    pub fn download_hash(&self) -> Option<&str> {
        option_text(&self.plan.planning_input, "download_hash")
    }
}

fn option_text<'a>(planning_input: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    planning_input
        .get("options")
        .and_then(Value::as_object)
        .and_then(|options| options.get(key))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// 结算提交后的后续动作（`__default_callback` 在原子结算之后的部分）。
///
/// Python 在这里依次做：失败时先尝试 AI 接管（`_maybe_take_over_failed_transfer`）再排队失败通知，成功时登记
/// 刮削目标与成功通知；作业全部完成后发送汇总通知与元数据刮削事件，按种子标记“已整理”
/// （`transfer_completed`），移动模式下清理下载器任务与空目录。这些依赖内存作业视图（#46）、通知与 AI 队列
/// （#48）和下载器服务，由装配方实现本接口接上；执行器只在结算成功提交后调用一次，失败不影响已提交的终态。
pub trait TransferFollowup: Send + Sync {
    /// 处理一次已提交的结算。`settled.settlement.already_settled` 为真时表示复用了已有回执（重放），
    /// 实现方应避免重复入队或重复通知（Python 只为新提交的失败回执加入 AI 队列）。
    fn settled<'a>(
        &'a self,
        task_id: &'a str,
        settled: &'a SettledTask,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

    /// 任务所属的作业已全部到达终态；`settled` 为最后一个任务。由持有作业视图的整理工作流调用。
    fn job_finished<'a>(
        &'a self,
        _settled: &'a SettledTask,
        _job: JobSummary,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }

    /// 整理批次的任务全部结束，等待该批次的成功通知可以发出（`release_batch`）；`notification_debounce` 为真时
    /// 仍走静默窗口，合并同组的后续文件。由整理工作流在发出刮削事件之前调用。
    fn release_batch(&self, _batch_id: &str, _notification_debounce: bool) {}
}

/// 作业全部到达终态时的汇总（`__notify` 与 `_success_target_files`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobSummary {
    /// 作业中成功的任务数。
    pub count: usize,
    /// 作业中成功任务的源文件大小合计。
    pub size: i64,
    /// 作业的集数清单。
    pub episodes: Vec<i64>,
    /// 作业内各次成功整理的目标文件（去重，保持首次出现的顺序）。
    pub target_files: Vec<String>,
}

/// 单个任务的处理结果（`Tuple[bool, str]` 与结算事实）。
#[derive(Debug)]
pub struct TaskOutcome {
    /// 是否成功。
    pub status: bool,
    /// 返回给调用方的提示。
    pub message: String,
    /// 已提交的结算。
    pub settled: Option<SettledTask>,
    /// 中断执行的原始错误。
    pub error: Option<RunError>,
}

/// 已冻结计划任务的执行器。
pub struct TaskExecutor<'a> {
    /// 执行仓储。
    pub repository: &'a ExecutionRepository,
    /// 计划执行环境。
    pub env: &'a HandlerEnv<'a>,
    /// 失败重试预算。
    pub retry: RetryPolicy<'a>,
    /// 故障注入点（验收测试）。
    pub fault: Option<FaultHook>,
    /// 结算事务内的附加写入（#48 outbox）。
    pub effects: Option<&'a dyn SettlementEffects>,
    /// 结算提交后的后续动作（通知、AI 接管、刮削与下载器联动）。
    pub followup: Option<&'a dyn TransferFollowup>,
    /// 任务所属的整理批次；恢复回放的任务没有批次。
    pub transfer_batch_id: Option<&'a str>,
}

impl std::fmt::Debug for TaskExecutor<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskExecutor").finish_non_exhaustive()
    }
}

/// 计划恢复后的任务上下文（`restore_planned_task`）。
struct Restored {
    plan: PlanView,
    fileitem: FileItem,
}

impl TaskExecutor<'_> {
    /// 执行并结算一个已取得租约的任务；异常按 Python 的执行错误收口规则处理。
    pub async fn execute(&self, task_id: &str, lease_token: &str) -> TaskOutcome {
        let mut settled_flag = false;
        match Box::pin(self.run(task_id, lease_token, &mut settled_flag)).await {
            Ok((status, message, settled)) => TaskOutcome {
                status,
                message,
                settled: Some(settled),
                error: None,
            },
            Err(error) => {
                self.handle_error(task_id, lease_token, error, settled_flag)
                    .await
            }
        }
    }

    /// `__handle_transfer_execution_error`。
    async fn handle_error(
        &self,
        task_id: &str,
        lease_token: &str,
        mut error: RunError,
        terminal_settled: bool,
    ) -> TaskOutcome {
        let excluded = matches!(
            error,
            RunError::Exec(ExecError::Conflict(_) | ExecError::LeaseLost(_))
                | RunError::Deferred(_)
                | RunError::Exhausted { .. }
                | RunError::ManualReview(_)
        );
        if !terminal_settled && !excluded {
            let text = error.to_string();
            match self
                .repository
                .isolate_unhandled_failure(task_id, lease_token, &text)
                .await
            {
                Ok(true) => error = RunError::ManualReview(text),
                Ok(false) => {}
                Err(record_error) => tracing::error!("记录整理执行异常失败：{record_error}"),
            }
        }
        let message = if let RunError::ManualReview(reason) = &error {
            tracing::warn!(
                "{task_id} 已转入人工复核，未自动重放；请打开整理队列查看详情，确认外部操作状态后再决定是否重试：{reason}"
            );
            MANUAL_REVIEW_MESSAGE.to_owned()
        } else {
            tracing::error!("{task_id} 整理任务处理出现错误：{error}");
            FAILURE_MESSAGE.to_owned()
        };
        if let RunError::Exec(exec) = &error
            && let Err(cleanup_error) = self
                .repository
                .discard_conflict(task_id, lease_token, exec)
                .await
        {
            tracing::error!("清理损坏整理任务 durable 证据失败：{task_id} - {cleanup_error}");
        }
        TaskOutcome {
            status: false,
            message,
            settled: None,
            error: Some(error),
        }
    }

    async fn restore(&self, task_id: &str) -> RunResult<Restored> {
        let mut conn = self
            .repository
            .pool()
            .acquire()
            .await
            .map_err(ExecError::from)?;
        let pending = pending::get_by_task_id(&mut conn, task_id)
            .await
            .map_err(ExecError::from)?
            .ok_or_else(|| ExecError::lease_lost("整理任务 pending 已不存在"))?;
        drop(conn);
        let plan = pending_plan(&pending)?;
        if plan.is_provider_pending() || !plan.legacy_transfer_providers.is_empty() {
            return Err(RunError::Runtime(
                "整理计划依赖旧版整理插件，当前版本不支持执行".into(),
            ));
        }
        if plan.rejection_error.is_none() {
            if !non_empty_object(plan.payload.get("resolved_meta")) {
                return Err(RunError::Runtime("整理计划检查点缺少已解析元数据".into()));
            }
            if !non_empty_object(plan.payload.get("resolved_mediainfo")) {
                return Err(RunError::Runtime("整理计划检查点缺少已识别媒体信息".into()));
            }
        }
        let fileitem = fileitem_from_json(&Value::Object(plan.source_fileitem().clone()))
            .ok_or_else(|| RunError::Runtime("整理计划源文件快照无效".into()))?;
        Ok(Restored { plan, fileitem })
    }

    async fn run(
        &self,
        task_id: &str,
        lease_token: &str,
        terminal_settled: &mut bool,
    ) -> RunResult<(bool, String, SettledTask)> {
        let Restored { plan, fileitem } = self.restore(task_id).await?;
        let transferinfo = match self.restore_settling(task_id, &plan, &fileitem).await? {
            Some(info) => info,
            None => {
                self.execute_plan(task_id, lease_token, &plan, &fileitem)
                    .await?
            }
        };
        let settled = self
            .settle(task_id, lease_token, plan, fileitem, transferinfo)
            .await?;
        *terminal_settled = true;
        if let Some(followup) = self.followup {
            followup.settled(task_id, &settled).await;
        }
        let status = settled.transferinfo.success;
        let message = if status {
            String::new()
        } else {
            settled.transferinfo.message.clone().unwrap_or_default()
        };
        Ok((status, message, settled))
    }

    /// `__restore_settling_transfer_result`：从执行检查点恢复终态结果，不再执行外部步骤。
    async fn restore_settling(
        &self,
        task_id: &str,
        plan: &PlanView,
        fileitem: &FileItem,
    ) -> RunResult<Option<TransferInfo>> {
        let Some(snapshot) = self.repository.get_snapshot(task_id).await? else {
            return Ok(None);
        };
        if snapshot.state != ExecutionState::Settling {
            return Ok(None);
        }
        let checkpoint = snapshot
            .checkpoint
            .ok_or_else(|| ExecError::conflict(INCOMPLETE))?;
        let outcome = checkpoint
            .outcome()
            .ok_or_else(|| ExecError::conflict(INCOMPLETE))?;
        let transferinfo = match checkpoint.payload.get("transferinfo") {
            Some(Value::Object(info)) => TransferInfo::from_json(&Value::Object(info.clone()))
                .ok_or_else(|| RunError::Runtime("整理执行检查点 TransferInfo 无效".into()))?,
            _ if outcome == ExecutionOutcome::Failed => TransferInfo::failure(
                checkpoint
                    .payload
                    .get("error")
                    .filter(|v| crate::identity::py_truthy(Some(v)))
                    .map_or_else(|| "整理失败".to_owned(), py_str),
                fileitem,
                &plan.resolved_transfer_type,
                plan.need_notify,
            ),
            _ => return Err(ExecError::conflict(INCOMPLETE).into()),
        };
        if transferinfo.success != (outcome == ExecutionOutcome::Succeeded)
            || transferinfo.is_overwrite_skipped()
                != (outcome == ExecutionOutcome::OverwriteSkipped)
        {
            return Err(ExecError::conflict("整理任务状态已发生变化，请刷新整理历史后再试").into());
        }
        Ok(Some(transferinfo))
    }

    /// `_plan_checkpoint_and_execute` 的已冻结计划分支。
    async fn execute_plan(
        &self,
        task_id: &str,
        lease_token: &str,
        plan: &PlanView,
        fileitem: &FileItem,
    ) -> RunResult<TransferInfo> {
        let mut runner = StepRunner::new(
            self.repository,
            task_id,
            lease_token,
            &plan.fingerprint,
            self.retry.max_failed_retries,
        )
        .await?
        .with_fault(self.fault.clone());
        if let Some(error) = plan.rejection_error.as_deref() {
            if error.is_empty() {
                return Err(RunError::Runtime("整理拒绝计划缺少失败原因".into()));
            }
            return self
                .execute_rejection(&mut runner, plan, fileitem, error)
                .await;
        }
        let source_variant = plan
            .payload
            .get("resolved_meta")
            .and_then(|m| m.get("content_variant"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let result = {
            let mut executor = PlanExecutor::new(self.env, &mut runner);
            Box::pin(executor.execute(plan, source_variant.as_deref())).await
        };
        let transferinfo = match result {
            Ok(info) => info,
            Err(RunError::Exhausted { .. }) => {
                // 预算耗尽时仓储已建立失败结算检查点，直接复用。
                return Ok(TransferInfo::failure(
                    EXHAUSTED_MESSAGE,
                    fileitem,
                    &plan.resolved_transfer_type,
                    plan.need_notify,
                ));
            }
            Err(error) => return Err(error),
        };
        runner.checkpoint(&transferinfo).await?;
        Ok(transferinfo)
    }

    /// `__execute_planning_rejection`：以可重放内部步骤确认冻结拒绝。
    async fn execute_rejection(
        &self,
        runner: &mut StepRunner<'_>,
        plan: &PlanView,
        fileitem: &FileItem,
        error: &str,
    ) -> RunResult<TransferInfo> {
        let mut evidence = Map::new();
        evidence.insert("error".into(), Value::String(error.to_owned()));
        let payload = evidence.clone();
        let result = StepResult::new(evidence);
        let applied = result.clone();
        runner
            .run(
                "planning",
                "reject",
                payload,
                async || Ok(result),
                async || Observation {
                    state: ObservationState::Applied,
                    evidence: applied.clone(),
                },
            )
            .await?;
        let transferinfo = TransferInfo::failure(
            error,
            fileitem,
            &plan.resolved_transfer_type,
            plan.need_notify,
        );
        runner.checkpoint(&transferinfo).await?;
        Ok(transferinfo)
    }

    /// `__default_callback` 的持久结算：判定覆盖裁决、写入历史并收口任务。
    #[allow(clippy::too_many_lines)]
    async fn settle(
        &self,
        task_id: &str,
        lease_token: &str,
        plan: PlanView,
        fileitem: FileItem,
        transferinfo: TransferInfo,
    ) -> RunResult<SettledTask> {
        let snapshot = self
            .repository
            .get_snapshot(task_id)
            .await?
            .ok_or_else(|| ExecError::conflict("整理任务状态暂时无法确认，请刷新整理历史后再试"))?;
        let checkpoint = snapshot
            .checkpoint
            .ok_or_else(|| RunError::Runtime("非预览整理终态缺少持久执行检查点".into()))?;
        let src = fileitem.path_os().to_string_lossy().into_owned();
        let storage = fileitem.storage.clone();
        let mut conn = self
            .repository
            .pool()
            .acquire()
            .await
            .map_err(ExecError::from)?;
        let overwrite_declined = !transferinfo.success
            && transferinfo.is_overwrite_skipped()
            && fileitem.has_path()
            && match self
                .retry
                .resolve_history(&mut conn, &src, storage.as_deref(), &[])
                .await
            {
                Ok(history) => history.is_some_and(|h| h.status),
                Err(error) => {
                    tracing::error!("查询整理历史失败: {src} - {error}");
                    false
                }
            };
        let command = build_settlement(
            task_id,
            lease_token,
            &checkpoint,
            &transferinfo,
            overwrite_declined,
        )?;
        let fingerprint = FileFingerprint {
            size: fileitem.size,
            modify_time: fileitem.modify_time,
            fileid: fileitem.fileid.clone(),
        };
        let context = HistoryContext {
            mode: transferinfo.transfer_type.clone().unwrap_or_default(),
            downloader: option_text(&plan.planning_input, "downloader").map(str::to_owned),
            download_hash: option_text(&plan.planning_input, "download_hash").map(str::to_owned),
        };
        let source = source_facts(&fileitem);
        let meta = meta_facts(&plan);
        let media = media_facts(&plan);
        let facts = transfer_facts(&transferinfo);
        let mut retry_count = 0;
        let mut auto_paused = false;
        let stage = if overwrite_declined {
            tracing::info!(
                "{} 未入库并保留原整理记录：{}",
                fileitem
                    .name
                    .as_deref()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default(),
                transferinfo.message.as_deref().unwrap_or_default()
            );
            HistoryStage::BindSuccess {
                src: src.clone(),
                storage: storage.clone(),
            }
        } else if transferinfo.success {
            let (Some(meta), Some(media)) = (meta.as_ref(), media.as_ref()) else {
                return Err(RunError::Runtime("整理计划检查点缺少已识别媒体信息".into()));
            };
            HistoryStage::Upsert(Box::new(write_or_invalid(success_fields(
                &source, &context, meta, media, &facts,
            ))?))
        } else {
            let previous = transfer_history::get_by_src(&mut conn, &src, storage.as_deref())
                .await
                .map_err(ExecError::from)?
                .map(|row| {
                    mp_history::projection::TransferHistorySnapshot::project(row, &self.retry)
                });
            retry_count = self.retry.next_failed_retry_count(
                previous.as_ref(),
                Some(&src),
                storage.as_deref(),
                &fingerprint,
            );
            auto_paused = retry_count >= self.retry.max_failed_retries;
            HistoryStage::Upsert(Box::new(write_or_invalid(failure_fields(
                &source,
                &context,
                meta.as_ref(),
                media.as_ref(),
                Some(&facts),
                FailureCounters {
                    retry_count: Some(i32::try_from(retry_count).unwrap_or(i32::MAX)),
                    auto_paused,
                },
            ))?))
        };
        drop(conn);
        inject(self.fault.as_ref(), "settle", 0)?;
        let event = SettlementEventContext {
            plan,
            fileitem,
            transferinfo,
            overwrite_declined,
        };
        let settlement = self
            .repository
            .settle(&command, &stage, self.effects, Some(&event))
            .await?;
        let SettlementEventContext {
            plan,
            fileitem,
            transferinfo,
            ..
        } = event;
        if transferinfo.success {
            // 失败预算只能在持久成功终态提交后重置。
            self.retry
                .clear_transfer_failures(Some(&src), storage.as_deref());
        } else if !overwrite_declined {
            tracing::warn!(
                "{} 入库失败：{}",
                fileitem
                    .name
                    .as_deref()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default(),
                transferinfo.message.as_deref().unwrap_or_default()
            );
            // 失败计数不是终态真相，只能在原子历史与 pending 结算成功后更新。
            let _count =
                self.retry
                    .record_transfer_failure(Some(&src), storage.as_deref(), &fingerprint);
        }
        Ok(SettledTask {
            plan,
            fileitem,
            transferinfo,
            settlement,
            overwrite_declined,
            retry_count,
            auto_paused,
            transfer_batch_id: self.transfer_batch_id.map(str::to_owned),
        })
    }
}

fn write_or_invalid(
    write: mp_history::HistoryResult<TransferHistoryWrite>,
) -> RunResult<TransferHistoryWrite> {
    write.map_err(|error| RunError::Exec(ExecError::from(error)))
}

fn non_empty_object(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty())
}

/// Python `str(value)`（字符串原样，其它 JSON 值按紧凑文本）。
fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}
