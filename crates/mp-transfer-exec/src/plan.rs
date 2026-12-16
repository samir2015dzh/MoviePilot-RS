//! 冻结整理计划的执行视图与步骤归属校验（Python `TransactionalTransferExecutionRepository` 的
//! `_plan_identity`、`_intent_belongs_to_checkpoint`、`_validate_plan_steps` 等）。
//!
//! 计划检查点（`TransferPlanCheckpoint`）的完整模型属于规划阶段；执行只需要它的稳定指纹、目标与
//! 有序叶操作。这里直接读取持久 JSON：检查点由 `to_payload()` 写入，规范 JSON 的指纹与 Python
//! `checkpoint.fingerprint` 相同。

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use mp_storage::pathutil;
use serde_json::{Map, Value, json};

use crate::error::{ExecError, ExecResult};
use crate::identity::{checkpoint_fingerprint, operation_id, overwrite_paths, py_eq};
use crate::store::StoredStep;

/// 当前计划版本（含同存储原生改名覆盖策略）。
pub const PLAN_VERSION: i64 = 3;
/// 含最终分类快照的上一计划版本。
pub const PLAN_CLASSIFICATION_VERSION: i64 = 2;
/// 不含分类快照的历史计划版本。
pub const PLAN_LEGACY_VERSION: i64 = 1;

const CORRUPT: &str = "整理任务记录已损坏，请重新识别文件后再整理";
const STALE: &str = "整理任务记录已失效，请重新识别文件后再整理";

/// 一条叶子文件操作（`TransferPlanItem`）。
#[derive(Debug, Clone, PartialEq)]
pub struct PlanItem {
    /// 连续序号。
    pub sequence: i64,
    /// 源文件快照（原始 JSON，不补默认字段）。
    pub source_fileitem: Map<String, Value>,
    /// 目标存储。
    pub target_storage: String,
    /// 目标路径。
    pub target_path: String,
    /// 计划动作。
    pub action: String,
}

impl PlanItem {
    fn source_storage(&self) -> Option<&Value> {
        self.source_fileitem.get("storage")
    }

    fn source_value(&self) -> Value {
        Value::Object(self.source_fileitem.clone())
    }
}

/// 冻结计划的执行视图。
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)] // 与 Python 检查点字段一一对应。
pub struct PlanView {
    /// 原始持久内容。
    pub payload: Value,
    /// 规范 JSON 指纹（`checkpoint.fingerprint`）。
    pub fingerprint: String,
    /// 结构版本。
    pub schema_version: i64,
    /// 规划输入内容。
    pub planning_input: Map<String, Value>,
    /// 规划输入指纹。
    pub input_fingerprint: String,
    /// 目标存储。
    pub target_storage: String,
    /// 目标根路径。
    pub root_target_path: String,
    /// 最终整理路径。
    pub final_target_path: String,
    /// 已解析的整理方式。
    pub resolved_transfer_type: String,
    /// 有序叶操作。
    pub items: Vec<PlanItem>,
    /// 覆盖策略。
    pub overwrite_mode: Option<String>,
    /// 是否刮削。
    pub need_scrape: bool,
    /// 是否通知。
    pub need_notify: bool,
    /// 是否预览。
    pub preview: bool,
    /// 跳过原因。
    pub skip_reason: Option<String>,
    /// 规划拒绝原因。
    pub rejection_error: Option<String>,
    /// 旧插件提供方引用（原始 JSON）。
    pub legacy_transfer_providers: Vec<Value>,
    /// 旧插件调用快照（原始 JSON）。
    pub provider_invocation: Option<Map<String, Value>>,
    /// 执行前清理是否完成。
    pub pre_execution_cleanup_completed: bool,
}

fn opt_string(map: &Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(()),
    }
}

fn string_or(map: &Map<String, Value>, key: &str, default: &str) -> Result<String, ()> {
    match map.get(key) {
        None => Ok(default.to_owned()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(()),
    }
}

fn bool_or(map: &Map<String, Value>, key: &str, default: bool) -> Result<bool, ()> {
    match map.get(key) {
        None => Ok(default),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(()),
    }
}

fn nonempty_str(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|s| !s.is_empty())
}

impl PlanView {
    /// 解析并做结构校验；失败时为 `Err(())`（调用方映射为“记录已损坏”）。
    #[allow(clippy::result_unit_err)]
    pub fn parse(payload: &Value) -> Result<Self, ()> {
        let Value::Object(map) = payload else {
            return Err(());
        };
        let schema_version = map
            .get("schema_version")
            .and_then(Value::as_i64)
            .filter(|v| (PLAN_LEGACY_VERSION..=PLAN_VERSION).contains(v))
            .ok_or(())?;
        let Some(Value::Object(planning_input)) = map.get("planning_input") else {
            return Err(());
        };
        if planning_input.get("schema_version").and_then(Value::as_i64) != Some(1) {
            return Err(());
        }
        let Some(Value::Object(input_source)) = planning_input.get("source_fileitem") else {
            return Err(());
        };
        if !nonempty_str(input_source.get("storage")) || !nonempty_str(input_source.get("path")) {
            return Err(());
        }
        let items = match map.get("items") {
            None => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    let Value::Object(item) = item else {
                        return Err(());
                    };
                    let Some(Value::Object(source)) = item.get("source_fileitem") else {
                        return Err(());
                    };
                    let parsed = PlanItem {
                        sequence: match item.get("sequence") {
                            None => -1,
                            Some(value) => value.as_i64().ok_or(())?,
                        },
                        source_fileitem: source.clone(),
                        target_storage: string_or(item, "target_storage", "")?,
                        target_path: string_or(item, "target_path", "")?,
                        action: string_or(item, "action", "transfer")?,
                    };
                    if parsed.sequence < 0
                        || parsed.target_storage.is_empty()
                        || parsed.target_path.is_empty()
                        || parsed.action.is_empty()
                        || !crate::identity::py_truthy(source.get("storage"))
                        || !crate::identity::py_truthy(source.get("path"))
                    {
                        return Err(());
                    }
                    Ok(parsed)
                })
                .collect::<Result<Vec<_>, ()>>()?,
            Some(_) => return Err(()),
        };
        let legacy_transfer_providers = match map.get("legacy_transfer_providers") {
            None => Vec::new(),
            Some(Value::Array(items)) => items.clone(),
            Some(_) => return Err(()),
        };
        let provider_invocation = match map.get("provider_invocation") {
            None | Some(Value::Null) => None,
            Some(Value::Object(invocation)) => Some(invocation.clone()),
            Some(_) => return Err(()),
        };
        let view = Self {
            payload: payload.clone(),
            fingerprint: checkpoint_fingerprint(payload),
            schema_version,
            input_fingerprint: checkpoint_fingerprint(&Value::Object(planning_input.clone())),
            planning_input: planning_input.clone(),
            target_storage: string_or(map, "target_storage", "")?,
            root_target_path: string_or(map, "root_target_path", "")?,
            final_target_path: string_or(map, "final_target_path", "")?,
            resolved_transfer_type: string_or(map, "resolved_transfer_type", "")?,
            items,
            overwrite_mode: opt_string(map, "overwrite_mode")?,
            need_scrape: bool_or(map, "need_scrape", false)?,
            need_notify: bool_or(map, "need_notify", true)?,
            preview: bool_or(map, "preview", false)?,
            skip_reason: opt_string(map, "skip_reason")?,
            rejection_error: opt_string(map, "rejection_error")?,
            legacy_transfer_providers,
            provider_invocation,
            pre_execution_cleanup_completed: bool_or(
                map,
                "pre_execution_cleanup_completed",
                false,
            )?,
        };
        view.validate()?;
        Ok(view)
    }

    fn validate(&self) -> Result<(), ()> {
        if let Some(invocation) = &self.provider_invocation {
            if self.legacy_transfer_providers.is_empty() || self.pre_execution_cleanup_completed {
                return Err(());
            }
            let present = |key: &str| crate::identity::py_truthy(invocation.get(key));
            if !present("meta")
                || !present("meta_kind")
                || !present("mediainfo")
                || !present("mediainfo_kind")
            {
                return Err(());
            }
            if !self.target_storage.is_empty()
                || !self.root_target_path.is_empty()
                || !self.final_target_path.is_empty()
                || !self.resolved_transfer_type.is_empty()
                || !self.items.is_empty()
                || self.skip_reason.as_deref().is_some_and(|s| !s.is_empty())
                || self
                    .rejection_error
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
            {
                return Err(());
            }
        } else if self.target_storage.is_empty()
            || self.root_target_path.is_empty()
            || self.final_target_path.is_empty()
            || self.resolved_transfer_type.is_empty()
        {
            return Err(());
        }
        if let Some(error) = &self.rejection_error
            && (mp_history::py::strip(error).is_empty() || !self.items.is_empty())
        {
            return Err(());
        }
        if !self
            .items
            .iter()
            .enumerate()
            .all(|(index, item)| item.sequence == i64::try_from(index).unwrap_or(-1))
        {
            return Err(());
        }
        if self.provider_invocation.is_none()
            && self.items.is_empty()
            && !self.preview
            && self.skip_reason.as_deref().is_none_or(str::is_empty)
            && self.rejection_error.as_deref().is_none_or(str::is_empty)
        {
            return Err(());
        }
        Ok(())
    }

    /// 是否只冻结了旧插件调用。
    #[must_use]
    pub fn is_provider_pending(&self) -> bool {
        self.provider_invocation.is_some()
    }

    /// 规划输入的源文件快照。
    #[must_use]
    pub fn source_fileitem(&self) -> &Map<String, Value> {
        match self.planning_input.get("source_fileitem") {
            Some(Value::Object(map)) => map,
            _ => unreachable!("解析时已校验 source_fileitem"),
        }
    }

    fn source_value(&self) -> Value {
        Value::Object(self.source_fileitem().clone())
    }
}

/// `_plan_identity` 的输入：任务行中与计划相关的列。
#[derive(Debug, Clone, Copy)]
pub struct PlanColumns<'a> {
    /// 规划状态。
    pub state: &'a str,
    /// 计划版本列。
    pub checkpoint_version: Option<i32>,
    /// 计划内容（已解析，`null` 视为缺失）。
    pub checkpoint_payload: Option<&'a Value>,
    /// 规划完成时间。
    pub planned_at: Option<&'a str>,
    /// 规划输入指纹列。
    pub input_fingerprint: &'a str,
}

/// `_plan_identity`：恢复冻结计划并核对版本、输入指纹与规划状态。
pub fn plan_identity(columns: PlanColumns<'_>) -> ExecResult<PlanView> {
    if columns.state != "planned" && columns.state != "provider_pending" {
        return Err(ExecError::conflict("整理任务尚未准备完成，请稍后再试"));
    }
    let (Some(version), Some(payload), Some(_)) = (
        columns.checkpoint_version,
        columns.checkpoint_payload,
        columns.planned_at,
    ) else {
        return Err(ExecError::conflict(
            "整理任务计划检查点字段不完整，请重新识别文件后再整理",
        ));
    };
    let view = PlanView::parse(payload).map_err(|()| ExecError::conflict(CORRUPT))?;
    if i64::from(version) != view.schema_version {
        return Err(ExecError::conflict(
            "整理任务记录版本不一致，请重新识别文件后再整理",
        ));
    }
    let changed = "整理任务状态已发生变化，请刷新整理历史后再试";
    if view.input_fingerprint != columns.input_fingerprint {
        return Err(ExecError::conflict(changed));
    }
    let expected = if view.is_provider_pending() {
        "provider_pending"
    } else {
        "planned"
    };
    if columns.state != expected {
        return Err(ExecError::conflict(changed));
    }
    Ok(view)
}

fn path_text(path: &std::path::Path) -> String {
    String::from_utf8_lossy(path.as_os_str().as_bytes()).into_owned()
}

/// 安全覆盖的完整步骤序列（`_safe_overwrite_intents`）。
fn safe_overwrite_intents(
    plan: &PlanView,
    item: &PlanItem,
) -> ExecResult<Vec<(&'static str, &'static str, Value)>> {
    let source = item.source_value();
    let (stage, backup) = overwrite_paths(
        &source,
        &item.target_storage,
        &item.target_path,
        &plan.resolved_transfer_type,
    )?;
    let stage_type = if plan.resolved_transfer_type == "move" {
        "copy"
    } else {
        plan.resolved_transfer_type.as_str()
    };
    let mut intents = vec![
        (
            "transfer",
            "stage_overwrite_target",
            json!({
                "source": source, "target_storage": item.target_storage,
                "target_path": stage, "transfer_type": stage_type,
            }),
        ),
        (
            "transfer",
            "backup_overwrite_target",
            json!({"storage": item.target_storage, "source_path": item.target_path, "target_path": backup}),
        ),
        (
            "transfer",
            "promote_overwrite_target",
            json!({"storage": item.target_storage, "source_path": stage, "target_path": item.target_path}),
        ),
    ];
    if plan.resolved_transfer_type == "move" {
        intents.push((
            "cleanup",
            "delete_overwrite_source",
            json!({
                "storage": item.source_fileitem.get("storage"),
                "path": item.source_fileitem.get("path"),
            }),
        ));
    }
    intents.push((
        "cleanup",
        "delete_overwrite_backup",
        json!({"storage": item.target_storage, "path": backup}),
    ));
    Ok(intents)
}

fn succeeded(step: &StoredStep) -> bool {
    step.row.state == "succeeded"
}

fn overwrite_decision_succeeded(item: &PlanItem, previous: &[StoredStep]) -> bool {
    let source = item.source_value();
    previous.iter().any(|step| {
        step.row.phase == "decision"
            && (step.row.kind == "resolve_overwrite" || step.row.kind == "resolve_leaf_overwrite")
            && succeeded(step)
            && step.intent.get("source").is_some_and(|v| py_eq(v, &source))
            && step.intent.get("target_storage") == Some(&json!(item.target_storage))
            && step.intent.get("target_path") == Some(&json!(item.target_path))
            && step
                .result
                .as_ref()
                .is_some_and(|r| r.get("over_flag") == Some(&Value::Bool(true)))
    })
}

fn safe_overwrite_belongs(
    plan: &PlanView,
    phase: &str,
    kind: &str,
    payload: &Value,
    previous: &[StoredStep],
) -> ExecResult<bool> {
    if phase == "decision" && kind == "resolve_leaf_overwrite" {
        return Ok(plan.source_fileitem().get("type") == Some(&json!("dir"))
            && plan.items.iter().any(|item| {
                py_eq(
                    payload,
                    &json!({
                        "source": item.source_value(), "target_storage": item.target_storage,
                        "target_path": item.target_path, "transfer_type": plan.resolved_transfer_type,
                    }),
                )
            }));
    }
    for item in &plan.items {
        let intents = safe_overwrite_intents(plan, item)?;
        let Some(index) = intents
            .iter()
            .position(|(p, k, v)| *p == phase && *k == kind && py_eq(v, payload))
        else {
            continue;
        };
        if index == 0 {
            return Ok(overwrite_decision_succeeded(item, previous));
        }
        let (previous_phase, previous_kind, previous_payload) = &intents[index - 1];
        if previous.iter().any(|step| {
            step.row.phase == *previous_phase
                && step.row.kind == *previous_kind
                && py_eq(&step.intent, previous_payload)
                && succeeded(step)
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn version_delete_belongs(plan: &PlanView, payload: &Value, previous: &[StoredStep]) -> bool {
    let Value::Object(map) = payload else {
        return false;
    };
    let candidate = map.get("item");
    if map.len() != 2
        || !map.contains_key("storage")
        || map.get("storage") != Some(&json!(plan.target_storage))
        || !matches!(candidate, Some(Value::Object(_)))
    {
        return false;
    }
    let candidate = candidate.unwrap_or(&Value::Null);
    previous.iter().any(|step| {
        step.row.phase == "prepare"
            && step.row.kind == "discover_version_targets"
            && succeeded(step)
            && step.result.as_ref().is_some_and(|r| {
                r.get("items")
                    .and_then(Value::as_array)
                    .is_some_and(|items| items.iter().any(|v| py_eq(v, candidate)))
            })
    })
}

fn move_rename_belongs(plan: &PlanView, payload: &Value, previous: &[StoredStep]) -> bool {
    if plan.resolved_transfer_type != "move" {
        return false;
    }
    for item in &plan.items {
        let source_storage = item.source_storage();
        if source_storage != Some(&json!(item.target_storage)) || item.target_storage == "local" {
            continue;
        }
        let source_name = pathutil::name(OsStr::new(
            item.source_fileitem
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ));
        let Some(intermediate) = pathutil::with_name(&item.target_path, &source_name) else {
            continue;
        };
        let intermediate = path_text(&intermediate);
        if intermediate == item.target_path
            || !py_eq(
                payload,
                &json!({"storage": item.target_storage, "source_path": intermediate, "target_path": item.target_path}),
            )
        {
            continue;
        }
        let expected = json!({
            "source": item.source_value(), "target_storage": item.target_storage,
            "target_path": item.target_path, "transfer_type": "move",
        });
        return previous.iter().any(|step| {
            step.row.phase == "transfer"
                && step.row.kind == "materialize_target"
                && succeeded(step)
                && py_eq(&step.intent, &expected)
                && step.result.as_ref().is_some_and(|r| {
                    r.get("item")
                        .and_then(Value::as_object)
                        .and_then(|i| i.get("path"))
                        == Some(&json!(intermediate))
                })
        });
    }
    false
}

fn transfer_belongs(plan: &PlanView, kind: &str, payload: &Value, previous: &[StoredStep]) -> bool {
    if kind == "rename_move_target" {
        return move_rename_belongs(plan, payload, previous);
    }
    if kind == "materialize_target" {
        return plan.items.iter().any(|item| {
            let transfer_type = if plan.resolved_transfer_type == "move"
                && item.source_storage() != Some(&json!(item.target_storage))
            {
                "copy"
            } else {
                plan.resolved_transfer_type.as_str()
            };
            py_eq(
                payload,
                &json!({
                    "source": item.source_value(), "target_storage": item.target_storage,
                    "target_path": item.target_path, "transfer_type": transfer_type,
                }),
            )
        });
    }
    plan.resolved_transfer_type == "move"
        && plan.items.iter().any(|item| {
            item.source_storage() != Some(&json!(item.target_storage))
                && py_eq(
                    payload,
                    &json!({
                        "source": item.source_value(), "target_storage": item.target_storage,
                        "target_path": item.target_path,
                    }),
                )
        })
}

/// `_intent_belongs_to_checkpoint`：步骤类型与参数是否由冻结计划或其已提交证据导出。
pub fn intent_belongs(
    plan: &PlanView,
    phase: &str,
    kind: &str,
    payload: &Value,
    previous: &[StoredStep],
) -> ExecResult<bool> {
    if matches!(
        kind,
        "stage_overwrite_target"
            | "backup_overwrite_target"
            | "promote_overwrite_target"
            | "delete_overwrite_source"
            | "delete_overwrite_backup"
            | "resolve_leaf_overwrite"
    ) {
        return safe_overwrite_belongs(plan, phase, kind, payload, previous);
    }
    if let Some(error) = plan.rejection_error.as_deref().filter(|e| !e.is_empty()) {
        return Ok(phase == "planning"
            && kind == "reject"
            && py_eq(payload, &json!({"error": error})));
    }
    if let Some(invocation) = &plan.provider_invocation {
        return Ok(phase == "provider"
            && kind == "legacy_transfer_provider_sequence"
            && py_eq(
                payload,
                &json!({
                    "providers": plan.legacy_transfer_providers,
                    "invocation": Value::Object(invocation.clone()),
                }),
            ));
    }
    if phase == "transfer" && kind == plan.resolved_transfer_type {
        return Ok(plan.items.iter().any(|item| {
            py_eq(
                payload,
                &json!({"source": item.source_fileitem.get("path"), "target": item.target_path}),
            )
        }));
    }
    if phase == "transfer"
        && matches!(
            kind,
            "materialize_target" | "rename_move_target" | "delete_move_source"
        )
    {
        return Ok(transfer_belongs(plan, kind, payload, previous));
    }
    let source = plan.source_value();
    let storage_path = || json!({"storage": plan.target_storage, "path": plan.final_target_path});
    Ok(match (phase, kind) {
        ("prepare", "cleanup_previous_destination") => {
            py_eq(payload, &json!({"source_path": source.get("path")}))
        }
        ("prepare", "ensure_target_directory") => {
            let directory = if source.get("type") == Some(&json!("dir")) {
                pathutil::py_path(&plan.final_target_path)
            } else {
                pathutil::parent(&plan.final_target_path)
            };
            py_eq(
                payload,
                &json!({"storage": plan.target_storage, "path": path_text(&directory)}),
            )
        }
        ("prepare", "delete_overwrite_target" | "discover_version_targets") => {
            py_eq(payload, &storage_path())
        }
        ("decision", "resolve_overwrite") => py_eq(
            payload,
            &json!({
                "source": source, "target_storage": plan.target_storage,
                "target_path": plan.final_target_path, "transfer_type": plan.resolved_transfer_type,
                "overwrite_mode": plan.overwrite_mode, "need_notify": plan.need_notify,
            }),
        ),
        ("decision", "plugin_transfer_intercept") => {
            let stable = json!({
                "source": source, "target_storage": plan.target_storage,
                "target_path": plan.final_target_path, "transfer_type": plan.resolved_transfer_type,
            });
            py_eq(payload, &stable)
                || payload.as_object().is_some_and(|map| {
                    let stable = stable.as_object().map_or(0, Map::len);
                    map.len() == stable + 1
                        && matches!(map.get("over_flag"), Some(Value::Bool(_)))
                        && map.iter().filter(|(k, _)| *k != "over_flag").all(|(k, v)| {
                            payload_stable_field(plan, &source, k)
                                .is_some_and(|expected| py_eq(v, &expected))
                        })
                })
        }
        ("prepare", "delete_version_target") => version_delete_belongs(plan, payload, previous),
        _ => false,
    })
}

fn payload_stable_field(plan: &PlanView, source: &Value, key: &str) -> Option<Value> {
    Some(match key {
        "source" => source.clone(),
        "target_storage" => json!(plan.target_storage),
        "target_path" => json!(plan.final_target_path),
        "transfer_type" => json!(plan.resolved_transfer_type),
        _ => return None,
    })
}

/// `_provider_predecessor_checkpoint`：重建旧插件回退前的冻结计划，证明序号零步骤的归属。
#[must_use]
pub fn provider_predecessor(plan: &PlanView, step: &StoredStep) -> Option<PlanView> {
    let result = step.result.as_ref();
    let cleanup_completed = match result.and_then(|r| r.get("cleanup_completed")) {
        None => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return None,
    };
    if cleanup_completed != plan.pre_execution_cleanup_completed
        || (!cleanup_completed
            && (step.row.state != "succeeded"
                || result.and_then(|r| r.get("handled")) != Some(&Value::Bool(false))))
        || step.row.ordinal != 0
        || step.row.phase != "provider"
        || step.row.kind != "legacy_transfer_provider_sequence"
    {
        return None;
    }
    let providers = step.intent.get("providers").and_then(Value::as_array)?;
    let invocation = step.intent.get("invocation").and_then(Value::as_object)?;
    if providers.is_empty() || !providers.iter().all(Value::is_object) {
        return None;
    }
    if !invocation
        .get("fileitem")
        .is_some_and(|f| py_eq(f, &plan.source_value()))
    {
        return None;
    }
    for version in [
        PLAN_VERSION,
        PLAN_CLASSIFICATION_VERSION,
        PLAN_LEGACY_VERSION,
    ] {
        let mut payload = json!({
            "schema_version": version,
            "planning_input": Value::Object(plan.planning_input.clone()),
            "target_storage": "",
            "root_target_path": "",
            "final_target_path": "",
            "resolved_transfer_type": "",
            "items": [],
            "resolved_meta": invocation.get("meta"),
            "resolved_meta_kind": invocation.get("meta_kind"),
            "resolved_mediainfo": invocation.get("mediainfo"),
            "resolved_mediainfo_kind": invocation.get("mediainfo_kind"),
            "resolved_episodes_info": invocation.get("episodes_info").cloned().unwrap_or_else(|| json!([])),
            "legacy_transfer_providers": providers,
            "provider_invocation": Value::Object(invocation.clone()),
            "pre_execution_cleanup_completed": false,
            "need_scrape": false,
            "need_rename": false,
            "need_notify": true,
            "overwrite_mode": null,
            "preview": invocation.get("preview").cloned().unwrap_or(Value::Bool(false)),
            "skip_reason": null,
            "rejection_error": null,
        });
        if version != PLAN_LEGACY_VERSION
            && let (Value::Object(map), Some(snapshot)) =
                (&mut payload, plan.payload.get("classification_snapshot"))
        {
            map.insert("classification_snapshot".into(), snapshot.clone());
        }
        if checkpoint_fingerprint(&payload) == step.row.checkpoint_fingerprint {
            return PlanView::parse(&payload).ok();
        }
    }
    None
}

/// `_validate_plan_steps`：全部持久步骤属于冻结计划演进，身份与全局顺序未被篡改。
pub fn validate_plan_steps(task_id: &str, plan: &PlanView, steps: &[StoredStep]) -> ExecResult<()> {
    if !steps
        .iter()
        .enumerate()
        .all(|(index, step)| i64::from(step.row.ordinal) == i64::try_from(index).unwrap_or(-1))
    {
        return Err(ExecError::conflict(
            "整理任务正在被其他操作处理，请稍后再试",
        ));
    }
    for (index, step) in steps.iter().enumerate() {
        if step.row.task_id != task_id {
            return Err(ExecError::conflict(
                "整理任务状态已发生变化，请刷新整理历史后再试",
            ));
        }
        let predecessor;
        let step_plan = if step.row.checkpoint_fingerprint == plan.fingerprint {
            plan
        } else {
            predecessor = provider_predecessor(plan, step)
                .filter(|p| p.fingerprint == step.row.checkpoint_fingerprint)
                .ok_or_else(|| ExecError::conflict(STALE))?;
            &predecessor
        };
        if !intent_belongs(
            step_plan,
            &step.row.phase,
            &step.row.kind,
            &step.intent,
            &steps[..index],
        )? {
            return Err(ExecError::conflict(STALE));
        }
        let expected = operation_id(
            task_id,
            &step.row.checkpoint_fingerprint,
            i64::from(step.row.ordinal),
            &step.row.phase,
            &step.row.kind,
            step.intent.as_object().unwrap_or(&Map::new()),
        )?;
        if step.row.operation_id != expected {
            return Err(ExecError::conflict(STALE));
        }
    }
    Ok(())
}
