//! 站点配置（JSON）按 Python 语义取值。

use serde_json::Value;

use crate::adapter::SearchFailure;

/// Python 真值判断。
pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Python `str(value)`（标量；容器用 JSON 文本，站点配置的这些字段不会是容器）。
pub(crate) fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `str(value or "")`。
pub(crate) fn text_or_empty(value: Option<&Value>) -> String {
    value
        .filter(|v| truthy(Some(v)))
        .map_or(String::new(), py_str)
}

/// 字符串字段；非字符串或空串为 `None`。
pub(crate) fn text(site: &Value, key: &str) -> Option<String> {
    site.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Python `int(value)`：整数、可截断的小数、布尔与十进制文本；其他为 `None`。
pub(crate) fn int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64().or_else(|| {
            #[allow(clippy::cast_possible_truncation)]
            n.as_f64().map(|f| f.trunc() as i64)
        }),
        Value::Bool(b) => Some(i64::from(*b)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Python `int(value)`，无效时给出同样含义的 `ValueError`。
pub(crate) fn py_int(value: &Value) -> Result<i64, SearchFailure> {
    int(Some(value)).ok_or_else(|| {
        let message = match value {
            Value::String(s) => format!(
                "invalid literal for int() with base 10: {}",
                mp_config::str_repr(s)
            ),
            _ => "站点返回的整数字段无效".to_owned(),
        };
        SearchFailure::value_error(message)
    })
}

/// `int(value or 0)`。
pub(crate) fn int_or_zero(value: Option<&Value>) -> Result<i64, SearchFailure> {
    match value {
        Some(value) if truthy(Some(value)) => py_int(value),
        _ => Ok(0),
    }
}

/// 日志与提示中的站点名称（`site.get("name")`）。
pub(crate) fn site_name(site: &Value) -> String {
    site.get("name").map_or_else(|| "None".to_owned(), py_str)
}
