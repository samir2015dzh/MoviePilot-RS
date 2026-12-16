//! 检查点 JSON 编解码的公共部分（Python `app/application/transfer/checkpoint.py` 的
//! `canonical_json`、`read_json_mapping`、`read_json_tuple`）与 Python 内建行为的小工具。

use mp_core::pyjson::{self, DumpOptions};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{TransferError, TransferResult};

/// JSON 对象。
pub type JsonMap = Map<String, Value>;

/// 规范 JSON 的格式：`json.dumps(payload, ensure_ascii=True, sort_keys=True, separators=(",", ":"))`。
const CANONICAL: DumpOptions = DumpOptions {
    ensure_ascii: true,
    item_separator: ",",
    key_separator: ":",
    sort_keys: true,
};

/// `canonical_json`：用于验证与指纹计算的确定性 JSON（`serde_json` 值不含 `NaN`/`Infinity`，
/// 因而不会出现 Python 的“只能包含有限 JSON 值”错误）。
#[must_use]
pub fn canonical_json(payload: &JsonMap) -> String {
    pyjson::dumps(&Value::Object(payload.clone()), &CANONICAL)
}

/// 规范 JSON 的 SHA-256 十六进制指纹。
#[must_use]
pub fn fingerprint(payload: &JsonMap) -> String {
    let digest = Sha256::digest(canonical_json(payload).as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        out.push(char::from(b"0123456789abcdef"[usize::from(byte & 0x0f)]));
    }
    out
}

/// `read_json_mapping`：缺失或 `null` 为 `None`，其他非对象值报错。
pub fn read_json_mapping(payload: &JsonMap, key: &str) -> TransferResult<Option<JsonMap>> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map.clone())),
        Some(_) => Err(TransferError::invalid(format!(
            "整理计划字段 {key} 必须是 JSON 对象"
        ))),
    }
}

/// `read_json_tuple`：缺失为空数组；必须是对象数组。
pub fn read_json_tuple(payload: &JsonMap, key: &str) -> TransferResult<Vec<JsonMap>> {
    let invalid = || TransferError::invalid(format!("整理计划字段 {key} 必须是 JSON 对象数组"));
    match payload.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_object().cloned().ok_or_else(invalid))
            .collect(),
        Some(_) => Err(invalid()),
    }
}

/// Python 真值判断。
#[must_use]
pub fn truthy(value: Option<&Value>) -> bool {
    mp_media::text::truthy(value)
}

/// `str(value or "").strip() or None`。
#[must_use]
pub fn stripped_text(value: Option<&Value>) -> Option<String> {
    if !truthy(value) {
        return None;
    }
    let text = value.map(mp_media::text::py_str).unwrap_or_default();
    let text = mp_media::text::py_strip(&text);
    (!text.is_empty()).then(|| text.to_owned())
}

/// `str(value)`（格式化错误消息用）。
#[must_use]
pub fn py_str(value: &Value) -> String {
    mp_media::text::py_str(value)
}

/// 可选文本字段：缺失时为 `default`，`null` 为 `None`，字符串原样；其他类型按无效载荷拒绝。
pub fn optional_text(
    payload: &JsonMap,
    key: &str,
    default: Option<&str>,
    owner: &str,
) -> TransferResult<Option<String>> {
    match payload.get(key) {
        None => Ok(default.map(str::to_owned)),
        Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(field_type_error(owner, key)),
    }
}

/// 布尔字段：缺失时为 `default`；其他类型按无效载荷拒绝。
pub fn bool_field(
    payload: &JsonMap,
    key: &str,
    default: bool,
    owner: &str,
) -> TransferResult<bool> {
    match payload.get(key) {
        None => Ok(default),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(field_type_error(owner, key)),
    }
}

/// 非 schema 类型的标量字段（Python 不校验而原样保留，本实现拒绝）。
#[must_use]
pub fn field_type_error(owner: &str, key: &str) -> TransferError {
    TransferError::invalid(format!("{owner}字段 {key} 类型无效"))
}

/// 版本号字段：缺失为 0；整数原样，其他值保留文本用于错误消息。
pub fn version_field(payload: &JsonMap, key: &str) -> Result<i64, String> {
    match payload.get(key) {
        None => Ok(0),
        Some(Value::Number(number)) if number.as_i64().is_some() => {
            Ok(number.as_i64().unwrap_or_default())
        }
        Some(other) => Err(py_str(other)),
    }
}

/// 可选对象转 JSON 值（`None` 为 `null`）。
#[must_use]
pub fn map_value(value: Option<&JsonMap>) -> Value {
    value.map_or(Value::Null, |map| Value::Object(map.clone()))
}

/// 可选文本转 JSON 值。
#[must_use]
pub fn text_value(value: Option<&str>) -> Value {
    value.map_or(Value::Null, |text| Value::String(text.to_owned()))
}

/// 可选布尔转 JSON 值。
#[must_use]
pub fn bool_value(value: Option<bool>) -> Value {
    value.map_or(Value::Null, Value::Bool)
}

/// 对象数组转 JSON 值。
#[must_use]
pub fn maps_value(items: &[JsonMap]) -> Value {
    Value::Array(items.iter().cloned().map(Value::Object).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_matches_python() {
        let payload = json!({"b": [1, 1.5, null], "a": "é", "c": {"z": true, "y": -0.0}});
        let map = payload.as_object().unwrap();
        assert_eq!(
            canonical_json(map),
            r#"{"a":"\u00e9","b":[1,1.5,null],"c":{"y":-0.0,"z":true}}"#
        );
        assert_eq!(fingerprint(map).len(), 64);
    }

    #[test]
    fn stripped_text_follows_python() {
        assert_eq!(stripped_text(Some(&json!(" a "))), Some("a".into()));
        assert_eq!(stripped_text(Some(&json!(0))), None);
        assert_eq!(stripped_text(Some(&json!(5))), Some("5".into()));
        assert_eq!(stripped_text(Some(&json!("  "))), None);
        assert_eq!(stripped_text(None), None);
    }
}
