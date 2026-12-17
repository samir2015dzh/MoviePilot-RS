//! 执行状态的只读投影（Python `app/application/transfer/execution.py` 的操作身份、
//! `TransferExecutionCheckpoint.from_payload` 与仓储 `_project_snapshot`）。
//!
//! 规划阶段需要它们来：重启回放时判断任务是否已经进入执行（冻结源文件）、重新规划时归档原执行
//! 证据（`dataclasses.asdict(snapshot)` 的 JSON 形态）。步骤准备、尝试与结算的写入属于 #47。

use mp_history::pending::PendingRow;
use mp_history::step::StepRow;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::codec::{JsonMap, canonical_json};
use crate::error::{TransferError, TransferResult};

/// 聚合执行检查点的持久格式版本。
pub const TRANSFER_EXECUTION_VERSION: i64 = 1;
/// 单步操作意图的持久格式版本。
pub const TRANSFER_STEP_INTENT_VERSION: i64 = 1;
/// 单步执行结果的持久格式版本。
pub const TRANSFER_STEP_RESULT_VERSION: i64 = 1;
/// 旧执行入口迁移时生成的人工复核凭据步骤类型。
pub const LEGACY_REVIEW_STEP_KIND: &str = "legacy_execution_review";
/// 未记账异常隔离时生成的人工复核凭据步骤类型。
pub const UNHANDLED_REVIEW_STEP_KIND: &str = "unhandled_execution_review";
/// 复核凭据步骤使用的序号（与迁移保留的最大序号相邻，不占用真实执行序号）。
pub const UNHANDLED_REVIEW_STEP_ORDINAL: i32 = 2_147_483_646;
/// 执行状态取值（`TransferExecutionState`）。
pub const EXECUTION_STATES: [&str; 6] = [
    "not_started",
    "running",
    "retry_wait",
    "settling",
    "failed",
    "manual_review",
];
/// 步骤状态取值（`TransferStepState`）。
pub const STEP_STATES: [&str; 5] = [
    "prepared",
    "started",
    "succeeded",
    "failed",
    "manual_review",
];
/// 执行结果取值（`TransferExecutionOutcome`）。
const OUTCOMES: [&str; 3] = ["succeeded", "failed", "overwrite_skipped"];

/// 是否为只用于人工审计、不参与真实执行的复核凭据步骤。
#[must_use]
pub fn is_review_step(kind: &str) -> bool {
    kind == LEGACY_REVIEW_STEP_KIND || kind == UNHANDLED_REVIEW_STEP_KIND
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        out.push(char::from(b"0123456789abcdef"[usize::from(byte & 0x0f)]));
    }
    out
}

/// `build_transfer_operation_id`：由冻结计划和操作语义生成的稳定操作标识。
///
/// # Errors
///
/// 身份字段为空或序号为负时返回 [`TransferError::Invalid`]。
pub fn build_operation_id(
    task_id: &str,
    checkpoint_fingerprint: &str,
    ordinal: i64,
    phase: &str,
    kind: &str,
    intent_payload: &JsonMap,
) -> TransferResult<String> {
    if task_id.is_empty()
        || checkpoint_fingerprint.is_empty()
        || ordinal < 0
        || phase.is_empty()
        || kind.is_empty()
    {
        return Err(TransferError::invalid(
            "整理操作身份缺少稳定任务、计划或步骤信息",
        ));
    }
    let mut canonical = Map::new();
    canonical.insert("schema_version".into(), json!(TRANSFER_STEP_INTENT_VERSION));
    canonical.insert("task_id".into(), json!(task_id));
    canonical.insert(
        "checkpoint_fingerprint".into(),
        json!(checkpoint_fingerprint),
    );
    canonical.insert("ordinal".into(), json!(ordinal));
    canonical.insert("phase".into(), json!(phase));
    canonical.insert("kind".into(), json!(kind));
    canonical.insert(
        "intent_payload".into(),
        Value::Object(intent_payload.clone()),
    );
    Ok(sha256_hex(&canonical_json(&canonical)))
}

/// `build_transfer_checkpoint_fingerprint`。
#[must_use]
pub fn checkpoint_fingerprint(payload: &JsonMap) -> String {
    sha256_hex(&canonical_json(payload))
}

/// 已解析的执行检查点（`TransferExecutionCheckpoint`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionCheckpoint {
    /// 完整序列化检查点的指纹。
    pub fingerprint: String,
    /// 业务结果与整理结果快照。
    pub payload: JsonMap,
    /// 引用的已完成步骤标识。
    pub operation_ids: Vec<String>,
    /// 零副作用时的跳过原因。
    pub skip_reason: Option<String>,
    /// 格式版本。
    pub version: i64,
}

impl ExecutionCheckpoint {
    /// `TransferExecutionCheckpoint.from_payload`：校验版本、结构与指纹。
    ///
    /// # Errors
    ///
    /// 结构、指纹或内容无效时返回 [`TransferError::ExecutionConflict`]（消息同 Python）。
    pub fn from_payload(payload: &Value, fingerprint: &str) -> TransferResult<Self> {
        let conflict = |message: &str| TransferError::ExecutionConflict(message.to_owned());
        let Value::Object(serialized) = payload else {
            return Err(conflict("整理执行检查点 JSON 结构无效"));
        };
        if checkpoint_fingerprint(serialized) != fingerprint {
            return Err(conflict("整理执行检查点 JSON 与指纹不一致"));
        }
        let version = match serialized.get("schema_version") {
            Some(Value::Number(number)) if number.as_i64() == Some(TRANSFER_EXECUTION_VERSION) => {
                TRANSFER_EXECUTION_VERSION
            }
            Some(Value::Number(number)) if number.as_f64() == Some(1.0) => {
                TRANSFER_EXECUTION_VERSION
            }
            _ => return Err(conflict("整理执行检查点版本不受支持")),
        };
        let (Some(Value::Object(result_payload)), Some(Value::Array(operation_ids))) =
            (serialized.get("payload"), serialized.get("operation_ids"))
        else {
            return Err(conflict("整理执行检查点结构无效"));
        };
        let operation_ids = operation_ids
            .iter()
            .map(|item| match item {
                Value::String(text) if !text.is_empty() => Ok(text.clone()),
                _ => Err(conflict("整理执行检查点包含无效操作标识")),
            })
            .collect::<TransferResult<Vec<_>>>()?;
        let skip_reason = match serialized.get("skip_reason") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => return Err(conflict("整理执行跳过原因类型无效")),
        };
        let checkpoint = Self {
            fingerprint: fingerprint.to_owned(),
            payload: result_payload.clone(),
            operation_ids,
            skip_reason,
            version,
        };
        checkpoint
            .validate()
            .map_err(|_| conflict("整理执行检查点内容无效"))?;
        Ok(checkpoint)
    }

    /// `__post_init__` 的不变量。
    fn validate(&self) -> Result<(), &'static str> {
        if self.fingerprint.is_empty() {
            return Err("整理执行检查点版本或指纹无效");
        }
        let mut seen = std::collections::HashSet::new();
        if !self.operation_ids.iter().all(|id| seen.insert(id)) {
            return Err("整理执行检查点不能引用重复操作");
        }
        if self.operation_ids.is_empty() && self.skip_reason.as_deref().is_none_or(str::is_empty) {
            return Err("零副作用整理执行检查点必须记录 skip_reason");
        }
        let outcome = match self.payload.get("outcome") {
            Some(Value::String(text)) if OUTCOMES.contains(&text.as_str()) => text.as_str(),
            _ => return Err("整理执行检查点 outcome 无效"),
        };
        match self.payload.get("transferinfo") {
            None | Some(Value::Null) => {
                if outcome == "overwrite_skipped" {
                    return Err("覆盖跳过执行检查点缺少冻结 TransferInfo");
                }
            }
            Some(Value::Object(info)) => {
                let success = crate::codec::truthy(info.get("success"));
                let skipped = crate::codec::truthy(info.get("overwrite_skipped"));
                if success != (outcome == "succeeded")
                    || skipped != (outcome == "overwrite_skipped")
                {
                    return Err("整理执行 checkpoint outcome 与 TransferInfo 不一致");
                }
            }
            Some(_) => return Err("整理执行检查点 TransferInfo 必须是 JSON 对象"),
        }
        if checkpoint_fingerprint(&self.to_payload()) != self.fingerprint {
            return Err("整理执行检查点内容与指纹不一致");
        }
        Ok(())
    }

    /// `to_payload`：完整版本化执行检查点。
    #[must_use]
    pub fn to_payload(&self) -> JsonMap {
        let mut out = Map::new();
        out.insert("schema_version".into(), json!(self.version));
        out.insert("payload".into(), Value::Object(self.payload.clone()));
        out.insert("operation_ids".into(), json!(self.operation_ids));
        out.insert(
            "skip_reason".into(),
            self.skip_reason.clone().map_or(Value::Null, Value::String),
        );
        out
    }

    /// `dataclasses.asdict` 形态（字段声明顺序）。
    #[must_use]
    pub fn asdict(&self) -> Value {
        json!({
            "fingerprint": self.fingerprint,
            "payload": self.payload,
            "operation_ids": self.operation_ids,
            "skip_reason": self.skip_reason,
            "version": self.version,
        })
    }
}

fn parse_object(text: &str) -> Option<JsonMap> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

/// `_project_step` 后的 `asdict` 形态。
fn project_step(step: &StepRow) -> TransferResult<Value> {
    let result = match (step.result_version, step.result_payload.as_deref()) {
        (None, None) => Value::Null,
        (Some(version), Some(payload)) => {
            if i64::from(version) != TRANSFER_STEP_RESULT_VERSION {
                return Err(TransferError::invalid(format!(
                    "不支持的整理步骤结果版本：{version}"
                )));
            }
            let payload = parse_object(payload)
                .ok_or_else(|| TransferError::invalid("整理步骤结果必须是 JSON 对象"))?;
            json!({"payload": payload, "version": version})
        }
        _ => {
            return Err(TransferError::ExecutionConflict(
                "整理步骤记录不完整，请重新识别文件后再整理".into(),
            ));
        }
    };
    if i64::from(step.intent_version) != TRANSFER_STEP_INTENT_VERSION {
        return Err(TransferError::invalid(format!(
            "不支持的整理步骤意图版本：{}",
            step.intent_version
        )));
    }
    if step.operation_id.is_empty()
        || step.checkpoint_fingerprint.is_empty()
        || step.ordinal < 0
        || step.phase.is_empty()
        || step.kind.is_empty()
    {
        return Err(TransferError::invalid("整理步骤意图缺少稳定身份或顺序"));
    }
    let intent_payload = parse_object(&step.intent_payload)
        .ok_or_else(|| TransferError::invalid("整理步骤意图必须是 JSON 对象"))?;
    if !STEP_STATES.contains(&step.state.as_str()) {
        return Err(TransferError::invalid(format!(
            "'{}' is not a valid TransferStepState",
            step.state
        )));
    }
    Ok(json!({
        "task_id": step.task_id,
        "operation_id": step.operation_id,
        "checkpoint_fingerprint": step.checkpoint_fingerprint,
        "ordinal": step.ordinal,
        "phase": step.phase,
        "kind": step.kind,
        "state": step.state,
        "attempt_token": step.attempt_token,
        "attempt_count": step.attempt_count,
        "intent": {
            "operation_id": step.operation_id,
            "checkpoint_fingerprint": step.checkpoint_fingerprint,
            "ordinal": step.ordinal,
            "phase": step.phase,
            "kind": step.kind,
            "payload": intent_payload,
            "version": step.intent_version,
        },
        "result": result,
        "last_error": step.last_error,
        "prepared_at": step.prepared_at,
        "started_at": step.started_at,
        "completed_at": step.completed_at,
        "updated_at": step.updated_at,
    }))
}

/// 执行检查点列的一致性校验与解析（`_project_snapshot` 的前半部分）。
///
/// # Errors
///
/// 列不一致、指纹或版本无效时返回 [`TransferError::ExecutionConflict`]。
pub fn parse_execution_checkpoint(row: &PendingRow) -> TransferResult<Option<ExecutionCheckpoint>> {
    let has_column = row.execution_payload.is_some();
    let has_identity = row.execution_version.is_some() && row.execution_fingerprint.is_some();
    if has_column != has_identity {
        return Err(TransferError::ExecutionConflict(
            "整理任务执行检查点字段不一致，请重新识别文件后再整理".into(),
        ));
    }
    let Some(text) = row.execution_payload.as_deref() else {
        return Ok(None);
    };
    let payload: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let checkpoint = ExecutionCheckpoint::from_payload(
        &payload,
        row.execution_fingerprint.as_deref().unwrap_or_default(),
    )?;
    if row.execution_version.map(i64::from) != Some(checkpoint.version) {
        return Err(TransferError::ExecutionConflict(
            "整理任务记录版本不一致，请重新识别文件后再整理".into(),
        ));
    }
    Ok(Some(checkpoint))
}

/// 任务执行状态的稳定投影（Python `TransferExecutionSnapshot`）；复核凭据步骤不计入。
#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionSnapshot {
    /// 持久任务标识。
    pub task_id: String,
    /// 执行状态（`TransferExecutionState` 的取值）。
    pub state: String,
    /// 执行检查点；未生成时为 `None`。
    pub checkpoint: Option<ExecutionCheckpoint>,
    /// 重试代数。
    pub retry_generation: i32,
    /// 当前恢复周期已消耗的重试次数。
    pub retry_count: i32,
    /// 自动重试最早可认领时间。
    pub retry_due_at: Option<String>,
    /// 终态结算版本。
    pub settlement_revision: i32,
    /// 终态回执关联的历史主键。
    pub terminal_history_id: Option<i32>,
    /// 最近失败原因。
    pub last_error: Option<String>,
    /// 步骤投影（`asdict(TransferExecutionStep)`，按序号排列）。
    pub steps: Vec<Value>,
}

impl ExecutionSnapshot {
    /// `_project_snapshot(pending, steps)`。
    ///
    /// # Errors
    ///
    /// 执行检查点、执行状态或步骤记录无效时返回与 Python 相同的错误。
    pub fn project(row: &PendingRow, steps: &[StepRow]) -> TransferResult<Self> {
        let checkpoint = parse_execution_checkpoint(row)?;
        if !EXECUTION_STATES.contains(&row.execution_state.as_str()) {
            return Err(TransferError::invalid(format!(
                "'{}' is not a valid TransferExecutionState",
                row.execution_state
            )));
        }
        let steps = steps
            .iter()
            .filter(|step| !is_review_step(&step.kind))
            .map(project_step)
            .collect::<TransferResult<Vec<_>>>()?;
        Ok(Self {
            task_id: row.task_id.clone(),
            state: row.execution_state.clone(),
            checkpoint,
            retry_generation: row.retry_generation,
            retry_count: row.retry_count,
            retry_due_at: row.retry_due_at.clone(),
            settlement_revision: row.settlement_revision,
            terminal_history_id: row.terminal_history_id,
            last_error: row.last_error.clone(),
            steps,
        })
    }

    /// `dataclasses.asdict` 形式。
    #[must_use]
    pub fn asdict(&self) -> Value {
        json!({
            "task_id": self.task_id,
            "state": self.state,
            "checkpoint": self.checkpoint.as_ref().map_or(Value::Null, ExecutionCheckpoint::asdict),
            "retry_generation": self.retry_generation,
            "retry_count": self.retry_count,
            "retry_due_at": self.retry_due_at,
            "settlement_revision": self.settlement_revision,
            "terminal_history_id": self.terminal_history_id,
            "last_error": self.last_error,
            "steps": self.steps,
        })
    }
}

/// `asdict(_project_snapshot(pending, steps))`。
///
/// # Errors
///
/// 同 [`ExecutionSnapshot::project`]。
pub fn project_snapshot(row: &PendingRow, steps: &[StepRow]) -> TransferResult<Value> {
    ExecutionSnapshot::project(row, steps).map(|snapshot| snapshot.asdict())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_id_is_stable_and_rejects_blank_identity() {
        let payload = json!({"error": "x"});
        let payload = payload.as_object().unwrap();
        let first = build_operation_id("t", "cp", 0, "planning", "reject", payload).unwrap();
        let second = build_operation_id("t", "cp", 0, "planning", "reject", payload).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
        assert!(build_operation_id("", "cp", 0, "planning", "reject", payload).is_err());
        assert!(build_operation_id("t", "cp", -1, "planning", "reject", payload).is_err());
    }

    #[test]
    fn execution_checkpoint_round_trip_and_tamper_detection() {
        let mut serialized = Map::new();
        serialized.insert("schema_version".into(), json!(1));
        serialized.insert("payload".into(), json!({"outcome": "failed"}));
        serialized.insert("operation_ids".into(), json!(["op"]));
        serialized.insert("skip_reason".into(), Value::Null);
        let fingerprint = checkpoint_fingerprint(&serialized);
        let value = Value::Object(serialized.clone());
        let parsed = ExecutionCheckpoint::from_payload(&value, &fingerprint).unwrap();
        assert_eq!(parsed.to_payload(), serialized);
        let error = ExecutionCheckpoint::from_payload(&value, "bad").unwrap_err();
        assert_eq!(error.to_string(), "整理执行检查点 JSON 与指纹不一致");
        serialized.insert("payload".into(), json!({"outcome": "bogus"}));
        let fingerprint = checkpoint_fingerprint(&serialized);
        let error = ExecutionCheckpoint::from_payload(&Value::Object(serialized), &fingerprint)
            .unwrap_err();
        assert_eq!(error.to_string(), "整理执行检查点内容无效");
    }
}
