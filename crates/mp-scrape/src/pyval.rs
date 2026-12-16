//! 按 Python 语义读取 JSON 值（`dict.get`、`x or default`、`for item in x`）。

use mp_media::text::{py_str, py_type_name, truthy};
use serde_json::Value;

use crate::error::PyError;

/// `value.get(key)`：字典取键（缺失为 `None`），其他类型抛 `AttributeError`。
pub fn get<'a>(value: &'a Value, key: &str) -> Result<Option<&'a Value>, PyError> {
    match value {
        Value::Object(map) => Ok(map.get(key).filter(|v| !v.is_null())),
        other => Err(PyError::no_get(other)),
    }
}

/// `str(value or default)`。
#[must_use]
pub fn or_text(value: Option<&Value>, default: &str) -> String {
    if truthy(value) {
        py_str(value.unwrap_or(&Value::Null))
    } else {
        default.to_owned()
    }
}

/// `for item in value`：列表逐项，字典逐键，字符串逐字符；其余类型抛 `TypeError`。
pub fn iterate(value: &Value) -> Result<Vec<Value>, PyError> {
    match value {
        Value::Array(items) => Ok(items.clone()),
        Value::Object(map) => Ok(map.keys().map(|k| Value::String(k.clone())).collect()),
        Value::String(text) => Ok(text.chars().map(|c| Value::String(c.into())).collect()),
        other => Err(PyError::type_error(format!(
            "'{}' object is not iterable",
            py_type_name(other)
        ))),
    }
}

/// `for item in (value or [])`。
pub fn iterate_or_empty(value: Option<&Value>) -> Result<Vec<Value>, PyError> {
    if truthy(value) {
        iterate(value.unwrap_or(&Value::Null))
    } else {
        Ok(Vec::new())
    }
}

/// 字段值（`null` 视为缺失）。
#[must_use]
pub fn present(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| !v.is_null())
}
