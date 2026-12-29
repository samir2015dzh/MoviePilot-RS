//! 持久步骤执行器（Python `app/chain/transfer/execution.py::_DurableTransferStepRunner`）。
//!
//! 每个外部操作先持久化意图，再以租约与尝试令牌开始、执行并提交证据。遗留 STARTED 步骤必须先
//! 取得严格观察结论：已发生则直接收口，未发生才重放，其余转人工复核。执行异常后先观察结果：
//! 已发生则收口，结果不明转人工复核，确定未发生时按失败次数进入重试等待或预算耗尽结算。

use std::sync::Arc;

use mp_history::clock::{add_seconds, lease_text_at};
use mp_storage::local::random_token;
use serde_json::{Map, Value};

use crate::error::ExecError;
use crate::model::{
    ExecutionCheckpoint, ExecutionSnapshot, Observation, ObservationState, StepIntent, StepResult,
    StepState,
};
use crate::repository::ExecutionRepository;
use crate::transferinfo::TransferInfo;

/// 固定重试退避（秒）。
pub const RETRY_DELAY_SECONDS: i64 = 30;

/// 步骤边界故障注入点（崩溃恢复测试用）：`(boundary, ordinal)`，boundary 为步骤的
/// `prepared`、`started`、`executed`、`completed`，或结算事务前的 `settle`（ordinal 为 0）。
/// 返回 `Err(message)` 时按运行期异常（Python `RuntimeError`）中断当前任务。
pub type FaultHook = Arc<dyn Fn(&str, i64) -> Result<(), String> + Send + Sync>;

/// 读取 `MOVIEPILOT_TRANSFER_FAULT=<boundary>:<ordinal>`，命中时立即终止进程（不运行析构与回滚），
/// 模拟执行到一半被杀。未设置时为 `None`。
#[must_use]
pub fn fault_hook_from_env() -> Option<FaultHook> {
    let spec = std::env::var("MOVIEPILOT_TRANSFER_FAULT").ok()?;
    let (boundary, ordinal) = spec.split_once(':')?;
    let ordinal: i64 = ordinal.trim().parse().ok()?;
    let boundary = boundary.trim().to_owned();
    Some(Arc::new(move |at: &str, step: i64| {
        if at == boundary && step == ordinal {
            std::process::abort();
        }
        Ok(())
    }))
}

/// 调用故障注入点；未设置时为空操作。
pub(crate) fn inject(hook: Option<&FaultHook>, boundary: &str, ordinal: i64) -> RunResult<()> {
    match hook {
        Some(hook) => hook(boundary, ordinal).map_err(RunError::Runtime),
        None => Ok(()),
    }
}

/// 步骤执行失败（Python 中 `execute()` 抛出的异常）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepFailure {
    /// `str(error)`。
    pub message: String,
    /// 是否为存储适配器确认的结果不确定（`StorageOperationUncertainError`）。
    pub uncertain: bool,
    /// 用户主动停止：不再自动重试。
    pub cancelled: bool,
}

impl StepFailure {
    /// 普通执行异常。
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            uncertain: false,
            cancelled: false,
        }
    }
}

impl From<String> for StepFailure {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for StepFailure {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

/// 执行中断原因。
#[derive(Debug)]
pub enum RunError {
    /// 仓储冲突或租约丢失（原样上抛）。
    Exec(ExecError),
    /// 已交回持久重试调度（`_TransferRetryDeferred`）。
    Deferred(String),
    /// 已隔离等待人工复核（`_TransferManualReviewRequired`）。
    ManualReview(String),
    /// 重试预算耗尽，已建立失败结算检查点（`_TransferRetryExhausted`）。
    Exhausted {
        /// 失败原因。
        message: String,
        /// 数据库建立的结算快照。
        snapshot: Box<ExecutionSnapshot>,
    },
    /// 其它运行期错误（Python `RuntimeError` 等）。
    Runtime(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exec(error) => write!(f, "{error}"),
            Self::Deferred(message)
            | Self::ManualReview(message)
            | Self::Exhausted { message, .. }
            | Self::Runtime(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for RunError {}

impl From<ExecError> for RunError {
    fn from(error: ExecError) -> Self {
        Self::Exec(error)
    }
}

/// 步骤执行结果。
pub type RunResult<T> = Result<T, RunError>;

/// 单个任务的持久步骤执行器。
pub struct StepRunner<'r> {
    repository: &'r ExecutionRepository,
    task_id: String,
    lease_token: String,
    checkpoint_fingerprint: String,
    ordinal: i64,
    operation_ids: Vec<String>,
    max_failed_retries: i64,
    fault: Option<FaultHook>,
}

impl std::fmt::Debug for StepRunner<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StepRunner")
            .field("task_id", &self.task_id)
            .field("ordinal", &self.ordinal)
            .finish_non_exhaustive()
    }
}

impl<'r> StepRunner<'r> {
    /// 绑定任务、租约与计划指纹，并从已有步骤恢复全局序号。
    pub async fn new(
        repository: &'r ExecutionRepository,
        task_id: &str,
        lease_token: &str,
        checkpoint_fingerprint: &str,
        max_failed_retries: i64,
    ) -> RunResult<Self> {
        let snapshot = repository.get_snapshot(task_id).await?;
        let steps = snapshot.map(|s| s.steps).unwrap_or_default();
        let matching = steps
            .iter()
            .filter(|s| s.checkpoint_fingerprint == checkpoint_fingerprint)
            .map(|s| s.ordinal)
            .min();
        let ordinal =
            matching.unwrap_or_else(|| steps.iter().map(|s| s.ordinal).max().unwrap_or(-1) + 1);
        let operation_ids = steps
            .iter()
            .filter(|s| s.ordinal < ordinal)
            .map(|s| s.operation_id.clone())
            .collect();
        Ok(Self {
            repository,
            task_id: task_id.to_owned(),
            lease_token: lease_token.to_owned(),
            checkpoint_fingerprint: checkpoint_fingerprint.to_owned(),
            ordinal,
            operation_ids,
            max_failed_retries,
            fault: None,
        })
    }

    /// 设置故障注入点。
    #[must_use]
    pub fn with_fault(mut self, fault: Option<FaultHook>) -> Self {
        self.fault = fault;
        self
    }

    /// 已消费的操作标识。
    #[must_use]
    pub fn operation_ids(&self) -> &[String] {
        &self.operation_ids
    }

    fn fault(&self, boundary: &str, ordinal: i64) -> RunResult<()> {
        inject(self.fault.as_ref(), boundary, ordinal)
    }

    fn retry_due_at(&self) -> String {
        lease_text_at(add_seconds(
            self.repository.clock().now(),
            RETRY_DELAY_SECONDS,
        ))
    }

    /// `run`：幂等消费一个步骤。
    #[allow(clippy::too_many_lines)]
    pub async fn run<E, O>(
        &mut self,
        phase: &str,
        kind: &str,
        payload: Map<String, Value>,
        execute: E,
        observe: O,
    ) -> RunResult<StepResult>
    where
        E: AsyncFnOnce() -> Result<StepResult, StepFailure>,
        O: AsyncFn() -> Observation,
    {
        let intent = StepIntent::create(
            &self.task_id,
            &self.checkpoint_fingerprint,
            self.ordinal,
            phase,
            kind,
            payload,
        )?;
        let ordinal = self.ordinal;
        self.ordinal += 1;
        self.operation_ids.push(intent.operation_id.clone());
        let mut step = self
            .repository
            .prepare_step(&self.task_id, &self.lease_token, &intent)
            .await?;
        self.fault("prepared", ordinal)?;
        match step.state {
            StepState::Succeeded => {
                return step
                    .result
                    .ok_or_else(|| RunError::Runtime("已成功整理步骤缺少结果证据".into()));
            }
            StepState::ManualReview => {
                return Err(RunError::ManualReview(
                    step.last_error
                        .filter(|e| !e.is_empty())
                        .unwrap_or_else(|| "整理步骤正在等待人工复核".into()),
                ));
            }
            StepState::Prepared => {
                step = self
                    .repository
                    .start_step(
                        &self.task_id,
                        &self.lease_token,
                        &step.operation_id,
                        &random_token(),
                    )
                    .await?;
            }
            StepState::Failed => {
                step = self
                    .repository
                    .resume_failed_step(
                        &self.task_id,
                        &self.lease_token,
                        &step.operation_id,
                        &random_token(),
                    )
                    .await?;
            }
            StepState::Started => {
                let observation = observe().await;
                match observation.state {
                    ObservationState::Applied => {
                        return self
                            .complete(
                                &step.operation_id,
                                step.attempt_token.as_deref(),
                                &observation.evidence,
                                "探测完成的整理步骤缺少结果证据",
                            )
                            .await;
                    }
                    ObservationState::NotApplied => {
                        step = self
                            .repository
                            .restart_after_not_applied(
                                &self.task_id,
                                &self.lease_token,
                                &step.operation_id,
                                step.attempt_token.as_deref().unwrap_or_default(),
                                &random_token(),
                                &observation.evidence,
                            )
                            .await?;
                    }
                    state => {
                        let reason = format!(
                            "遗留步骤 {} 外部结果为 {}，禁止自动重放",
                            step.operation_id,
                            state.as_str()
                        );
                        self.repository
                            .mark_manual_review(
                                &self.task_id,
                                &self.lease_token,
                                &step.operation_id,
                                &reason,
                                Some(&observation.evidence),
                                step.attempt_token.as_deref(),
                            )
                            .await?;
                        return Err(RunError::ManualReview(reason));
                    }
                }
            }
        }
        self.fault("started", ordinal)?;
        let operation_id = step.operation_id.clone();
        let attempt = step.attempt_token.clone();
        let outcome = execute().await;
        self.fault("executed", ordinal)?;
        let result = match outcome {
            Ok(result) => {
                self.complete(
                    &operation_id,
                    attempt.as_deref(),
                    &result,
                    "整理步骤完成后缺少持久结果",
                )
                .await
            }
            Err(error) => {
                let observation = if error.uncertain {
                    let mut payload = Map::new();
                    payload.insert("execute_error".into(), Value::String(error.message.clone()));
                    Observation {
                        state: ObservationState::Unknown,
                        evidence: StepResult::new(payload),
                    }
                } else {
                    observe().await
                };
                self.after_failure(&operation_id, attempt.as_deref(), &error, observation)
                    .await
            }
        };
        if result.is_ok() {
            self.fault("completed", ordinal)?;
        }
        result
    }

    async fn complete(
        &self,
        operation_id: &str,
        attempt_token: Option<&str>,
        result: &StepResult,
        missing: &str,
    ) -> RunResult<StepResult> {
        let completed = self
            .repository
            .complete_step(
                &self.task_id,
                &self.lease_token,
                operation_id,
                attempt_token.unwrap_or_default(),
                result,
            )
            .await?;
        completed
            .result
            .ok_or_else(|| RunError::Runtime(missing.to_owned()))
    }

    async fn after_failure(
        &self,
        operation_id: &str,
        attempt_token: Option<&str>,
        failure: &StepFailure,
        observation: Observation,
    ) -> RunResult<StepResult> {
        let error = failure.message.as_str();
        match observation.state {
            ObservationState::Applied => {
                self.complete(
                    operation_id,
                    attempt_token,
                    &observation.evidence,
                    "探测完成的整理步骤缺少结果证据",
                )
                .await
            }
            ObservationState::NotApplied => {
                let snapshot = self
                    .repository
                    .get_snapshot(&self.task_id)
                    .await?
                    .ok_or_else(|| RunError::Runtime("整理执行快照在步骤失败后丢失".into()))?;
                if failure.cancelled || i64::from(snapshot.retry_count) >= self.max_failed_retries {
                    let exhausted = self
                        .repository
                        .exhaust_step(
                            &self.task_id,
                            &self.lease_token,
                            operation_id,
                            attempt_token.unwrap_or_default(),
                            error,
                            Some(&observation.evidence),
                        )
                        .await?;
                    return Err(RunError::Exhausted {
                        message: error.to_owned(),
                        snapshot: Box::new(exhausted),
                    });
                }
                self.repository
                    .defer_step(
                        &self.task_id,
                        &self.lease_token,
                        operation_id,
                        attempt_token.unwrap_or_default(),
                        error,
                        &self.retry_due_at(),
                        Some(&observation.evidence),
                    )
                    .await?;
                Err(RunError::Deferred(error.to_owned()))
            }
            state => {
                let reason = format!(
                    "整理步骤 {operation_id} 执行异常后外部结果为 {}，禁止自动重放：{error}",
                    state.as_str()
                );
                self.repository
                    .mark_manual_review(
                        &self.task_id,
                        &self.lease_token,
                        operation_id,
                        &reason,
                        Some(&observation.evidence),
                        attempt_token,
                    )
                    .await?;
                Err(RunError::ManualReview(reason))
            }
        }
    }

    /// `checkpoint`：提交足以独立重放终态结算的聚合执行结果。
    pub async fn checkpoint(&self, transferinfo: &TransferInfo) -> RunResult<ExecutionCheckpoint> {
        let outcome = if transferinfo.is_overwrite_skipped() {
            "overwrite_skipped"
        } else if transferinfo.success {
            "succeeded"
        } else {
            "failed"
        };
        let mut payload = Map::new();
        payload.insert("outcome".into(), Value::String(outcome.into()));
        payload.insert("transferinfo".into(), transferinfo.to_json());
        let skip_reason = self.operation_ids.is_empty().then(|| {
            transferinfo
                .message
                .clone()
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "zero-side-effect transfer".into())
        });
        let checkpoint =
            ExecutionCheckpoint::create(payload, self.operation_ids.clone(), skip_reason)?;
        let snapshot = self
            .repository
            .checkpoint_execution(&self.task_id, &self.lease_token, &checkpoint)
            .await?;
        snapshot
            .checkpoint
            .ok_or_else(|| RunError::Runtime("整理执行检查点提交后无法回读".into()))
    }
}
