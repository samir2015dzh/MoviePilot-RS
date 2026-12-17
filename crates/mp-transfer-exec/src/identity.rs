//! 稳定身份：规范 JSON、操作标识、检查点指纹与安全覆盖的暂存/备份路径（Python
//! `app/application/transfer/execution.py` 的 `_canonical_json`、`build_transfer_operation_id`、
//! `build_transfer_checkpoint_fingerprint`、`build_transfer_overwrite_paths`）。

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use mp_core::pyjson::{self, DumpOptions};
use mp_storage::pathutil;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::error::{ExecError, ExecResult};

/// 单步操作意图的持久格式版本（`TRANSFER_STEP_INTENT_VERSION`）。
pub const STEP_INTENT_VERSION: i32 = 1;
/// 单步结果与探测证据的持久格式版本（`TRANSFER_STEP_RESULT_VERSION`）。
pub const STEP_RESULT_VERSION: i32 = 1;
/// 聚合执行检查点的持久格式版本（`TRANSFER_EXECUTION_VERSION`）。
pub const EXECUTION_VERSION: i32 = 1;

const CANONICAL: DumpOptions = DumpOptions {
    ensure_ascii: true,
    item_separator: ",",
    key_separator: ":",
    sort_keys: true,
};

/// `json.dumps(payload, ensure_ascii=True, sort_keys=True, separators=(",", ":"), allow_nan=False)`。
#[must_use]
pub fn canonical_json(value: &Value) -> String {
    pyjson::dumps(value, &CANONICAL)
}

/// 文本的 SHA-256 十六进制摘要。
#[must_use]
pub fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// `build_transfer_checkpoint_fingerprint`：规范 JSON 的 SHA-256。
#[must_use]
pub fn checkpoint_fingerprint(payload: &Value) -> String {
    sha256_hex(&canonical_json(payload))
}

/// `build_transfer_operation_id`：由冻结计划与操作语义生成跨租约、尝试与重启稳定的标识。
pub fn operation_id(
    task_id: &str,
    checkpoint_fingerprint: &str,
    ordinal: i64,
    phase: &str,
    kind: &str,
    intent_payload: &Map<String, Value>,
) -> ExecResult<String> {
    if task_id.is_empty()
        || checkpoint_fingerprint.is_empty()
        || ordinal < 0
        || phase.is_empty()
        || kind.is_empty()
    {
        return Err(ExecError::invalid(
            "整理操作身份缺少稳定任务、计划或步骤信息",
        ));
    }
    let canonical = canonical_json(&json!({
        "schema_version": STEP_INTENT_VERSION,
        "task_id": task_id,
        "checkpoint_fingerprint": checkpoint_fingerprint,
        "ordinal": ordinal,
        "phase": phase,
        "kind": kind,
        "intent_payload": Value::Object(intent_payload.clone()),
    }));
    Ok(sha256_hex(&canonical))
}

/// `build_transfer_overwrite_paths`：由冻结叶操作推导同目录的暂存与备份路径。
///
/// 本地存储用点号前缀且不带扩展名（中断残留不被媒体扫描）；其他存储用非空主文件名并保留目标扩展名。
/// 目标路径没有文件名时（Python `with_name` 抛 `ValueError`）返回 [`ExecError::Invalid`]。
pub fn overwrite_paths(
    source: &Value,
    target_storage: &str,
    target_path: &str,
    transfer_type: &str,
) -> ExecResult<(String, String)> {
    let identity = canonical_json(&json!({
        "source": source,
        "storage": target_storage,
        "path": target_path,
        "type": transfer_type,
    }));
    let digest = &sha256_hex(&identity)[..24];
    let is_local = target_storage == "local";
    let prefix = if is_local { ".mp" } else { "mp" };
    let suffix = if is_local {
        String::new()
    } else {
        pathutil::suffix(pathutil::name(target_path))
            .to_string_lossy()
            .into_owned()
    };
    let derive = |label: &str| -> ExecResult<String> {
        let name = format!("{prefix}-{label}-{digest}{suffix}");
        pathutil::with_name(target_path, OsStr::new(&name))
            .map(|path| String::from_utf8_lossy(path.as_os_str().as_bytes()).into_owned())
            .ok_or_else(|| ExecError::invalid(format!("{target_path} has an empty name")))
    };
    Ok((derive("stage")?, derive("backup")?))
}

/// Python `bool(value)`（JSON 值）。
#[must_use]
pub fn py_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// Python 字典等值比较（`1 == 1.0 == True`，`0 == False`）。
#[must_use]
pub fn py_eq(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| py_eq(value, other)))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| py_eq(x, y))
        }
        (Value::Number(_) | Value::Bool(_), Value::Number(_) | Value::Bool(_)) => {
            numeric(left) == numeric(right)
        }
        _ => left == right,
    }
}

fn numeric(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Value::Number(number) => number.as_f64(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_sorts_and_escapes() {
        let value = json!({"b": 1, "a": ["é", 1.5]});
        assert_eq!(canonical_json(&value), r#"{"a":["\u00e9",1.5],"b":1}"#);
    }

    #[test]
    fn overwrite_paths_follow_storage() {
        let (stage, backup) =
            overwrite_paths(&json!({"path": "/a.mkv"}), "local", "/m/x.mkv", "copy").unwrap();
        assert!(
            stage.starts_with("/m/.mp-stage-")
                && std::path::Path::new(&stage).extension().is_none()
        );
        assert!(backup.starts_with("/m/.mp-backup-"));
        let (stage, _) =
            overwrite_paths(&json!({"path": "/a.mkv"}), "alist", "/m/x.mkv", "copy").unwrap();
        assert!(
            stage.starts_with("/m/mp-stage-")
                && std::path::Path::new(&stage).extension() == Some(std::ffi::OsStr::new("mkv"))
        );
    }

    #[test]
    fn python_equality() {
        assert!(py_eq(&json!({"a": 1}), &json!({"a": 1.0})));
        assert!(py_eq(&json!([true]), &json!([1])));
        assert!(!py_eq(&json!({"a": 1}), &json!({"a": "1"})));
    }
}
