//! 与 Python 内建行为一致的小工具。

use mp_core::pyjson;
use mp_media::text::{is_py_space, py_str};
use serde_json::Value;

/// `" ".join(str(value).split())`：按 Python 空白规则折叠。
#[must_use]
pub fn collapse_whitespace(text: &str) -> String {
    text.split(is_py_space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Python `str.strip()`。
#[must_use]
pub fn strip(text: &str) -> &str {
    text.trim_matches(is_py_space)
}

/// Python `int(value)`（JSON 值）：整数原样、浮点截断、布尔转 0/1、字符串按十进制整数解析；
/// 其余（含无法解析）为 `None`（对应 Python 的 `TypeError`/`ValueError`）。
#[must_use]
pub fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => number.as_i64().or_else(|| {
            number.as_f64().and_then(|f| {
                #[allow(clippy::cast_possible_truncation)]
                let truncated = f.trunc() as i64;
                #[allow(clippy::cast_precision_loss)]
                (f.is_finite() && (truncated as f64 - f.trunc()).abs() < 1.0).then_some(truncated)
            })
        }),
        Value::String(text) => mp_config::parse_py_int(text).and_then(|v| i64::try_from(v).ok()),
        _ => None,
    }
}

/// Python `float(value)`（JSON 值）：数字与布尔直接转换，字符串按 Python 浮点语法解析。
#[must_use]
pub fn py_float(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Value::Number(number) => number.as_f64(),
        Value::String(text) => mp_config::parse_py_float(text),
        _ => None,
    }
}

/// Python `str(value)`（JSON 值）。
#[must_use]
pub fn py_text(value: &Value) -> String {
    py_str(value)
}

/// `SQLAlchemy` `JSON` 列写入的文本：`None` 为 SQL `NULL`，其余为 Python `json.dumps` 默认格式
/// （Python 的 `None` 值写入 JSON `null`，用 `Some(Value::Null)` 表示）。
#[must_use]
pub fn json_text(value: Option<&Value>) -> Option<String> {
    value.map(pyjson::dumps_default)
}

/// 读取 `json` 列的原始文本（键顺序保持不变）；无法解析时为 `None`。
#[must_use]
pub fn parse_json_text(text: Option<&str>) -> Option<Value> {
    text.and_then(|text| serde_json::from_str(text).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn collapses_python_whitespace() {
        assert_eq!(collapse_whitespace(" a\u{1c}b\t\nc  "), "a b c");
        assert_eq!(collapse_whitespace("   "), "");
    }

    #[test]
    fn converts_like_python_int() {
        assert_eq!(py_int(&json!(12)), Some(12));
        assert_eq!(py_int(&json!(1.9)), Some(1));
        assert_eq!(py_int(&json!(" 7 ")), Some(7));
        assert_eq!(py_int(&json!("1.5")), None);
        assert_eq!(py_int(&json!(true)), Some(1));
        assert_eq!(py_int(&json!(null)), None);
    }
}
