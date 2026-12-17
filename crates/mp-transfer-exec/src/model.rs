//! 执行状态、步骤意图与证据、聚合执行检查点及人工复核投影（Python
//! `app/application/transfer/execution.py` 的数据类与枚举）。

use serde_json::{Map, Value, json};

use crate::error::{ExecError, ExecResult};
use crate::identity::{
    EXECUTION_VERSION, STEP_INTENT_VERSION, STEP_RESULT_VERSION, checkpoint_fingerprint,
    operation_id, py_truthy,
};

macro_rules! string_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident = $text:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$vmeta])* $variant,)+
        }

        impl $name {
            /// 持久值。
            #[must_use]
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }

            /// 按持久值解析。
            #[must_use]
            pub fn parse(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

string_enum! {
    /// 与规划状态正交的持久执行状态（`TransferExecutionState`）。
    ExecutionState {
        /// 尚未开始执行外部步骤。
        NotStarted = "not_started",
        /// 正在执行持久步骤。
        Running = "running",
        /// 已知失败，等待重试到期。
        RetryWait = "retry_wait",
        /// 步骤结果已确定，等待历史与事件共同结算。
        Settling = "settling",
        /// 已结算为失败，等待用户恢复或放弃。
        Failed = "failed",
        /// 外部结果无法安全推断，等待人工复核。
        ManualReview = "manual_review",
    }
}

string_enum! {
    /// 单个稳定外部操作的持久状态（`TransferStepState`）。
    StepState {
        /// 意图已持久化，尚未开始副作用。
        Prepared = "prepared",
        /// 副作用已发起，尚未持久确认结果。
        Started = "started",
        /// 已完成且保存成功证据。
        Succeeded = "succeeded",
        /// 已确定失败。
        Failed = "failed",
        /// 结果不明确，需要人工判定。
        ManualReview = "manual_review",
    }
}

string_enum! {
    /// 允许写入整理历史的确定终态（`TransferTerminalState`）。
    TerminalState {
        /// 整理成功。
        Succeeded = "succeeded",
        /// 整理失败。
        Failed = "failed",
    }
}

string_enum! {
    /// 执行检查点的业务结果（`TransferExecutionOutcome`）。
    ExecutionOutcome {
        /// 文件整理已成功完成。
        Succeeded = "succeeded",
        /// 文件整理明确失败。
        Failed = "failed",
        /// 因覆盖策略跳过现有目标。
        OverwriteSkipped = "overwrite_skipped",
    }
}

string_enum! {
    /// 遗留 STARTED 操作的探测结论（`TransferOperationObservationState`）。
    ObservationState {
        /// 外部操作已经发生。
        Applied = "applied",
        /// 外部操作尚未发生，可开始新尝试。
        NotApplied = "not_applied",
        /// 证据不足。
        Unknown = "unknown",
        /// 外部状态与意图或证据矛盾。
        Conflict = "conflict",
    }
}

string_enum! {
    /// 人工对外部结果不确定步骤的判定（`TransferManualReviewDecision`）。
    ManualReviewDecision {
        /// 确认尚未执行，交回调度器重试。
        NotApplied = "not_applied",
        /// 确认已经执行，以证据收口该步骤。
        Applied = "applied",
        /// 确认失败（尚不能绕过租约结算，总被拒绝）。
        Failed = "failed",
    }
}

/// 一次可持久化外部操作的稳定意图（`TransferStepIntent`）。
#[derive(Debug, Clone, PartialEq)]
pub struct StepIntent {
    /// 稳定操作标识。
    pub operation_id: String,
    /// 所属冻结计划的指纹。
    pub checkpoint_fingerprint: String,
    /// 全局执行序号（从 0 开始）。
    pub ordinal: i64,
    /// 执行阶段。
    pub phase: String,
    /// 操作类型。
    pub kind: String,
    /// 冻结参数。
    pub payload: Map<String, Value>,
    /// 持久格式版本。
    pub version: i32,
}

impl StepIntent {
    /// 校验并构造（`__post_init__`）。
    pub fn new(
        operation_id: String,
        checkpoint_fingerprint: String,
        ordinal: i64,
        phase: String,
        kind: String,
        payload: Map<String, Value>,
        version: i32,
    ) -> ExecResult<Self> {
        if version != STEP_INTENT_VERSION {
            return Err(ExecError::invalid(format!(
                "不支持的整理步骤意图版本：{version}"
            )));
        }
        if operation_id.is_empty()
            || checkpoint_fingerprint.is_empty()
            || ordinal < 0
            || phase.is_empty()
            || kind.is_empty()
        {
            return Err(ExecError::invalid("整理步骤意图缺少稳定身份或顺序"));
        }
        Ok(Self {
            operation_id,
            checkpoint_fingerprint,
            ordinal,
            phase,
            kind,
            payload,
            version,
        })
    }

    /// `TransferStepIntent.create`：绑定稳定操作标识。
    pub fn create(
        task_id: &str,
        checkpoint_fingerprint: &str,
        ordinal: i64,
        phase: &str,
        kind: &str,
        payload: Map<String, Value>,
    ) -> ExecResult<Self> {
        let id = operation_id(
            task_id,
            checkpoint_fingerprint,
            ordinal,
            phase,
            kind,
            &payload,
        )?;
        Self::new(
            id,
            checkpoint_fingerprint.to_owned(),
            ordinal,
            phase.to_owned(),
            kind.to_owned(),
            payload,
            STEP_INTENT_VERSION,
        )
    }
}

/// 执行或探测得到的版本化证据（`TransferStepResult`）。
#[derive(Debug, Clone, PartialEq)]
pub struct StepResult {
    /// 证据内容。
    pub payload: Map<String, Value>,
    /// 持久格式版本。
    pub version: i32,
}

impl StepResult {
    /// 当前版本的证据。
    #[must_use]
    pub fn new(payload: Map<String, Value>) -> Self {
        Self {
            payload,
            version: STEP_RESULT_VERSION,
        }
    }

    /// 由 JSON 对象构造（非对象时为空对象）。
    #[must_use]
    pub fn from_value(value: Value) -> Self {
        Self::new(match value {
            Value::Object(map) => map,
            _ => Map::new(),
        })
    }

    /// 指定版本（校验版本号）。
    pub fn with_version(payload: Map<String, Value>, version: i32) -> ExecResult<Self> {
        if version != STEP_RESULT_VERSION {
            return Err(ExecError::invalid(format!(
                "不支持的整理步骤结果版本：{version}"
            )));
        }
        Ok(Self { payload, version })
    }

    /// 读取字段。
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.payload.get(key)
    }
}

/// 外部操作的探测结论与证据（`TransferOperationObservation`）。
#[derive(Debug, Clone, PartialEq)]
pub struct Observation {
    /// 结论。
    pub state: ObservationState,
    /// 证据。
    pub evidence: StepResult,
}

impl Observation {
    /// 构造。
    #[must_use]
    pub fn new(state: ObservationState, evidence: Value) -> Self {
        Self {
            state,
            evidence: StepResult::from_value(evidence),
        }
    }
}

/// 脱离数据库的单步骤投影（`TransferExecutionStep`）。
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct ExecutionStep {
    pub task_id: String,
    pub operation_id: String,
    pub checkpoint_fingerprint: String,
    pub ordinal: i64,
    pub phase: String,
    pub kind: String,
    pub state: StepState,
    pub attempt_token: Option<String>,
    pub attempt_count: i32,
    pub intent: StepIntent,
    pub result: Option<StepResult>,
    pub last_error: Option<String>,
    pub prepared_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub updated_at: String,
}

/// 供终态结算重放的聚合执行结果（`TransferExecutionCheckpoint`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionCheckpoint {
    /// 完整序列化内容的指纹。
    pub fingerprint: String,
    /// 含业务结果与整理结果快照的内容。
    pub payload: Map<String, Value>,
    /// 引用的步骤标识。
    pub operation_ids: Vec<String>,
    /// 零副作用时的原因。
    pub skip_reason: Option<String>,
    /// 持久格式版本。
    pub version: i32,
}

impl ExecutionCheckpoint {
    /// 校验并构造（`__post_init__`）。
    pub fn new(
        fingerprint: String,
        payload: Map<String, Value>,
        operation_ids: Vec<String>,
        skip_reason: Option<String>,
        version: i32,
    ) -> ExecResult<Self> {
        if version != EXECUTION_VERSION || fingerprint.is_empty() {
            return Err(ExecError::invalid("整理执行检查点版本或指纹无效"));
        }
        let mut seen = std::collections::HashSet::new();
        if !operation_ids.iter().all(|id| seen.insert(id.as_str())) {
            return Err(ExecError::invalid("整理执行检查点不能引用重复操作"));
        }
        if operation_ids.iter().any(String::is_empty) {
            return Err(ExecError::invalid("整理执行检查点包含无效操作标识"));
        }
        if operation_ids.is_empty() && skip_reason.as_deref().is_none_or(str::is_empty) {
            return Err(ExecError::invalid(
                "零副作用整理执行检查点必须记录 skip_reason",
            ));
        }
        let outcome = payload
            .get("outcome")
            .and_then(Value::as_str)
            .and_then(ExecutionOutcome::parse)
            .ok_or_else(|| ExecError::invalid("整理执行检查点 outcome 无效"))?;
        match payload.get("transferinfo") {
            Some(Value::Null) | None => {
                if outcome == ExecutionOutcome::OverwriteSkipped {
                    return Err(ExecError::invalid(
                        "覆盖跳过执行检查点缺少冻结 TransferInfo",
                    ));
                }
            }
            Some(Value::Object(info)) => {
                if py_truthy(info.get("success")) != (outcome == ExecutionOutcome::Succeeded)
                    || py_truthy(info.get("overwrite_skipped"))
                        != (outcome == ExecutionOutcome::OverwriteSkipped)
                {
                    return Err(ExecError::invalid(
                        "整理执行 checkpoint outcome 与 TransferInfo 不一致",
                    ));
                }
            }
            Some(_) => {
                return Err(ExecError::invalid(
                    "整理执行检查点 TransferInfo 必须是 JSON 对象",
                ));
            }
        }
        let checkpoint = Self {
            fingerprint,
            payload,
            operation_ids,
            skip_reason,
            version,
        };
        if checkpoint_fingerprint(&checkpoint.to_payload()) != checkpoint.fingerprint {
            return Err(ExecError::invalid("整理执行检查点内容与指纹不一致"));
        }
        Ok(checkpoint)
    }

    /// `TransferExecutionCheckpoint.create`：绑定完整序列化内容的指纹。
    pub fn create(
        payload: Map<String, Value>,
        operation_ids: Vec<String>,
        skip_reason: Option<String>,
    ) -> ExecResult<Self> {
        let serialized = json!({
            "schema_version": EXECUTION_VERSION,
            "payload": Value::Object(payload.clone()),
            "operation_ids": operation_ids,
            "skip_reason": skip_reason,
        });
        Self::new(
            checkpoint_fingerprint(&serialized),
            payload,
            operation_ids,
            skip_reason,
            EXECUTION_VERSION,
        )
    }

    /// `to_payload`：可跨重启恢复的完整版本化内容。
    #[must_use]
    pub fn to_payload(&self) -> Value {
        json!({
            "schema_version": self.version,
            "payload": Value::Object(self.payload.clone()),
            "operation_ids": self.operation_ids,
            "skip_reason": self.skip_reason,
        })
    }

    /// 业务结果。
    #[must_use]
    pub fn outcome(&self) -> Option<ExecutionOutcome> {
        self.payload
            .get("outcome")
            .and_then(Value::as_str)
            .and_then(ExecutionOutcome::parse)
    }

    /// `validate_settlement_outcome`：校验结算方向与执行事实一致。
    pub fn validate_settlement_outcome(
        &self,
        settlement_outcome: &str,
    ) -> ExecResult<TerminalState> {
        let outcome = self
            .outcome()
            .ok_or_else(|| ExecError::conflict("整理执行检查点 outcome 无效"))?;
        let terminal = TerminalState::parse(settlement_outcome)
            .ok_or_else(|| ExecError::conflict("整理结算 outcome 无效"))?;
        if outcome != ExecutionOutcome::OverwriteSkipped && outcome.as_str() != terminal.as_str() {
            return Err(ExecError::conflict("整理结算 outcome 与执行检查点不一致"));
        }
        Ok(terminal)
    }

    /// `from_payload`：解析并校验数据库中的检查点。
    pub fn from_payload(payload: &Value, fingerprint: &str) -> ExecResult<Self> {
        let Value::Object(serialized) = payload else {
            return Err(ExecError::conflict("整理执行检查点 JSON 结构无效"));
        };
        if checkpoint_fingerprint(payload) != fingerprint {
            return Err(ExecError::conflict("整理执行检查点 JSON 与指纹不一致"));
        }
        let version = match serialized.get("schema_version") {
            Some(Value::Number(n)) if n.as_i64() == Some(i64::from(EXECUTION_VERSION)) => {
                EXECUTION_VERSION
            }
            _ => return Err(ExecError::conflict("整理执行检查点版本不受支持")),
        };
        let (Some(Value::Object(result)), Some(Value::Array(ids))) =
            (serialized.get("payload"), serialized.get("operation_ids"))
        else {
            return Err(ExecError::conflict("整理执行检查点结构无效"));
        };
        let operation_ids = ids
            .iter()
            .map(|id| id.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| ExecError::conflict("整理执行检查点包含无效操作标识"))?;
        let skip_reason = match serialized.get("skip_reason") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => return Err(ExecError::conflict("整理执行跳过原因类型无效")),
        };
        Self::new(
            fingerprint.to_owned(),
            result.clone(),
            operation_ids,
            skip_reason,
            version,
        )
        .map_err(|_| ExecError::conflict("整理执行检查点内容无效"))
    }
}

/// 任务执行投影（`TransferExecutionSnapshot`）。
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct ExecutionSnapshot {
    pub task_id: String,
    pub state: ExecutionState,
    pub checkpoint: Option<ExecutionCheckpoint>,
    pub retry_generation: i32,
    pub retry_count: i32,
    pub retry_due_at: Option<String>,
    pub settlement_revision: i32,
    pub terminal_history_id: Option<i32>,
    pub last_error: Option<String>,
    pub steps: Vec<ExecutionStep>,
}

/// 终态结算结果（`TransferSettlementResult`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettlementResult {
    /// 关联历史主键。
    pub history_id: i32,
    /// 结算修订号。
    pub settlement_revision: i32,
    /// 是否删除了任务记录。
    pub pending_deleted: bool,
    /// 是否复用已有回执。
    pub already_settled: bool,
}

/// 用户重试请求结果（`TransferRetryRequestResult`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryRequestResult {
    /// 是否被接受。
    pub accepted: bool,
    /// 处理后的执行状态。
    pub state: ExecutionState,
    /// 重试代数。
    pub retry_generation: i32,
    /// 说明。
    pub message: String,
}

/// 人工判定结果（`TransferManualReviewResult`）。
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct ManualReviewResult {
    pub task_id: String,
    pub operation_id: String,
    pub decision: ManualReviewDecision,
    pub state: ExecutionState,
    pub review_revision: i32,
    pub step: ExecutionStep,
}

/// 放弃人工复核任务的结果（`TransferManualReviewDiscardResult`）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct ManualReviewDiscardResult {
    pub task_id: String,
    pub operation_id: String,
    pub discarded: bool,
    pub message: String,
}

/// 人工复核步骤的公开证据（`TransferManualReviewStepView`）。
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct ManualReviewStepView {
    pub operation_id: String,
    pub kind: String,
    pub intent: Value,
    pub evidence: Option<Value>,
    pub error: Option<String>,
}

/// 人工复核任务的公开投影（`TransferManualReviewTaskView`）。
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct ManualReviewTaskView {
    pub task_id: String,
    pub source_storage: String,
    pub source_path: String,
    pub state: ExecutionState,
    pub step: ManualReviewStepView,
    pub review_revision: i32,
}

/// 人工复核分页（`TransferManualReviewPage`）。
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct ManualReviewPage {
    pub items: Vec<ManualReviewTaskView>,
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
}
