//! Python 动态类型语义的小工具：JSON 值的真值、`str()`/`repr()`、`dict.get`、`int()`、`len()`，
//! 以及 pydantic v2 宽松模式下 `str`/`int`/`float`/`bool` 字段的校验规则。
//!
//! Emby 返回的 JSON 在 Python 侧是原生 `dict`/`list`/`int`/`float`/`str`，客户端对它们做 `x.get(k)`、
//! `if x:`、`str(x)`、`int(x)` 等操作，类型不符时抛出的异常被外层 `except Exception` 吞掉或向上传播。
//! 这里按同样的规则处理 [`serde_json::Value`]，异常用 [`PyErr`] 表示（只保留类名与说明）。

use mp_config::{float_repr, str_repr};
use serde_json::{Map, Value};

/// Python 异常（类名与说明）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{class}: {message}")]
pub struct PyErr {
    /// 异常类名（`TypeError`、`AttributeError`、`ValueError`、`KeyError`……）
    pub class: &'static str,
    /// 说明
    pub message: String,
}

impl PyErr {
    /// 构造异常。
    #[must_use]
    pub fn new(class: &'static str, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
        }
    }

    /// `TypeError`。
    #[must_use]
    pub fn type_error(message: impl Into<String>) -> Self {
        Self::new("TypeError", message)
    }

    /// `AttributeError`（对非 `dict` 调用 `.get`）。
    #[must_use]
    pub fn no_get(value: &Value) -> Self {
        Self::new(
            "AttributeError",
            format!("'{}' object has no attribute 'get'", type_name(value)),
        )
    }

    /// `ValidationError`（pydantic 校验失败）。
    #[must_use]
    pub fn validation(message: impl Into<String>) -> Self {
        Self::new("ValidationError", message)
    }
}

/// 结果别名。
pub type PyResult<T> = Result<T, PyErr>;

/// Python 类型名（`type(x).__name__`）。
#[must_use]
pub fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Python 真值判断（`bool(x)`）。
#[must_use]
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `str(x)`。
#[must_use]
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python `repr(x)`（`dict`/`list` 嵌套时元素用 `repr`）。
#[must_use]
pub fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => number_repr(n),
        Value::String(s) => str_repr(s),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", str_repr(k), py_repr(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn number_repr(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        float_repr(n.as_f64().unwrap_or(0.0))
    }
}

/// `x.get(key)`：`x` 不是 `dict` 时抛 `AttributeError`，键不存在时为 `None`（`Value::Null`）。
pub fn get<'a>(value: &'a Value, key: &str) -> PyResult<&'a Value> {
    match value {
        Value::Object(map) => Ok(map.get(key).unwrap_or(&Value::Null)),
        other => Err(PyErr::no_get(other)),
    }
}

/// `x.get(key, default)`：键不存在时返回 `default`（键存在但为 `None` 时返回 `None`）。
pub fn get_or<'a>(value: &'a Value, key: &str, default: &'a Value) -> PyResult<&'a Value> {
    match value {
        Value::Object(map) => Ok(map.get(key).unwrap_or(default)),
        other => Err(PyErr::no_get(other)),
    }
}

/// `(x or {})`：假值换成空 `dict`。
#[must_use]
pub fn or_empty(value: &Value) -> &Value {
    static EMPTY: std::sync::LazyLock<Value> =
        std::sync::LazyLock::new(|| Value::Object(Map::new()));
    if truthy(value) { value } else { &EMPTY }
}

/// 空 `dict`（`.get(k, {})` 的缺省值）。
#[must_use]
pub fn empty_dict() -> &'static Value {
    static EMPTY: std::sync::LazyLock<Value> =
        std::sync::LazyLock::new(|| Value::Object(Map::new()));
    &EMPTY
}

/// Python `==`：数值按值比较（`1 == 1.0 == True`），其余按结构比较。
#[must_use]
pub fn py_eq(a: &Value, b: &Value) -> bool {
    match (numeric(a), numeric(b)) {
        (Some(x), Some(y)) => x == y,
        _ => match (a, b) {
            (Value::Array(x), Value::Array(y)) => {
                x.len() == y.len() && x.iter().zip(y).all(|(a, b)| py_eq(a, b))
            }
            (Value::Object(x), Value::Object(y)) => {
                x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| py_eq(v, w)))
            }
            _ => a == b,
        },
    }
}

/// 数值（含 `bool`）转为 `f64`；其他类型为 `None`。
#[must_use]
pub fn numeric(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// Python `int(x)`：整数与 `bool` 原样，浮点截断，文本去空白后按十进制解析。
pub fn py_int(value: &Value) -> PyResult<i64> {
    match value {
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    #[allow(clippy::cast_possible_truncation)]
                    Ok(f.trunc() as i64)
                } else {
                    Err(PyErr::new(
                        "OverflowError",
                        "cannot convert float infinity to integer",
                    ))
                }
            } else {
                Err(PyErr::new("OverflowError", "int too large"))
            }
        }
        Value::String(s) => mp_config::parse_py_int(s)
            .and_then(|i| i64::try_from(i).ok())
            .ok_or_else(|| {
                PyErr::new(
                    "ValueError",
                    format!("invalid literal for int() with base 10: {}", str_repr(s)),
                )
            }),
        other => Err(PyErr::type_error(format!(
            "int() argument must be a string, a bytes-like object or a real number, not '{}'",
            type_name(other)
        ))),
    }
}

/// Python `len(x)`：文本按码点计数，列表与字典按元素计数，其余抛 `TypeError`。
pub fn py_len(value: &Value) -> PyResult<usize> {
    match value {
        Value::String(s) => Ok(s.chars().count()),
        Value::Array(a) => Ok(a.len()),
        Value::Object(o) => Ok(o.len()),
        other => Err(PyErr::type_error(format!(
            "object of type '{}' has no len()",
            type_name(other)
        ))),
    }
}

/// Python `for x in value`：列表按元素，字典按键，文本按字符；其余抛 `TypeError`。
pub fn py_iter(value: &Value) -> PyResult<Vec<Value>> {
    match value {
        Value::Array(items) => Ok(items.clone()),
        Value::Object(map) => Ok(map.keys().cloned().map(Value::String).collect()),
        Value::String(s) => Ok(s.chars().map(|c| Value::String(c.to_string())).collect()),
        other => Err(PyErr::type_error(format!(
            "'{}' object is not iterable",
            type_name(other)
        ))),
    }
}

/// Python `x in container`（`container` 为文本、列表或字典）。
pub fn py_contains(container: &Value, x: &str) -> PyResult<bool> {
    match container {
        Value::String(s) => Ok(s.contains(x)),
        Value::Array(items) => Ok(items.iter().any(|v| v.as_str() == Some(x))),
        Value::Object(map) => Ok(map.contains_key(x)),
        other => Err(PyErr::type_error(format!(
            "argument of type '{}' is not iterable",
            type_name(other)
        ))),
    }
}

/// `x[key]`：字典缺键抛 `KeyError`，非字典抛 `TypeError`。
pub fn subscript<'a>(value: &'a Value, key: &str) -> PyResult<&'a Value> {
    match value {
        Value::Object(map) => map
            .get(key)
            .ok_or_else(|| PyErr::new("KeyError", str_repr(key))),
        Value::String(_) => Err(PyErr::type_error(
            "string indices must be integers, not 'str'",
        )),
        Value::Array(_) => Err(PyErr::type_error(
            "list indices must be integers or slices, not str",
        )),
        other => Err(PyErr::type_error(format!(
            "'{}' object is not subscriptable",
            type_name(other)
        ))),
    }
}

/// 按码点截取前 `n` 个字符（`s[:n]`）。
#[must_use]
pub fn take_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((index, _)) => &s[..index],
        None => s,
    }
}

// ---------------------------------------------------------------------------
// pydantic v2 宽松模式
// ---------------------------------------------------------------------------

/// `Optional[str]`：只接受文本。
pub fn lax_str(value: &Value) -> PyResult<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        other => Err(PyErr::validation(format!(
            "Input should be a valid string, got {}",
            type_name(other)
        ))),
    }
}

fn parse_int_text(s: &str) -> Option<i64> {
    let t = s.trim();
    let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse::<i64>().ok()
}

/// `Optional[int]`：整数、`bool`、整值浮点与整数文本。
pub fn lax_int(value: &Value) -> PyResult<Option<i64>> {
    let invalid = || {
        PyErr::validation(format!(
            "Input should be a valid integer, got {}",
            py_repr(value)
        ))
    };
    match value {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(i64::from(*b))),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return Ok(Some(i));
            }
            match n.as_f64() {
                #[allow(clippy::cast_possible_truncation)]
                Some(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.2e18 => {
                    Ok(Some(f as i64))
                }
                _ => Err(invalid()),
            }
        }
        Value::String(s) => parse_int_text(s).map(Some).ok_or_else(invalid),
        _ => Err(invalid()),
    }
}

/// `Optional[float]`：数值、`bool` 与数值文本。
pub fn lax_float(value: &Value) -> PyResult<Option<f64>> {
    match value {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(f64::from(u8::from(*b)))),
        Value::Number(n) => Ok(n.as_f64()),
        Value::String(s) => mp_config::parse_py_float(s.trim())
            .map(Some)
            .ok_or_else(|| {
                PyErr::validation(format!(
                    "Input should be a valid number, got {}",
                    str_repr(s)
                ))
            }),
        other => Err(PyErr::validation(format!(
            "Input should be a valid number, got {}",
            type_name(other)
        ))),
    }
}

/// `Optional[bool]`：布尔、0/1 数值与常见文本。
pub fn lax_bool(value: &Value) -> PyResult<Option<bool>> {
    let invalid = || {
        PyErr::validation(format!(
            "Input should be a valid boolean, got {}",
            py_repr(value)
        ))
    };
    match value {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(*b)),
        Value::Number(n) => match n.as_f64() {
            Some(0.0) => Ok(Some(false)),
            Some(1.0) => Ok(Some(true)),
            _ => Err(invalid()),
        },
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(Some(false)),
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(Some(true)),
            _ => Err(invalid()),
        },
        _ => Err(invalid()),
    }
}

/// `Optional[List[str]]`。
pub fn lax_str_list(value: &Value) -> PyResult<Option<Vec<String>>> {
    match value {
        Value::Null => Ok(None),
        Value::Array(items) => items
            .iter()
            .map(|item| lax_str(item)?.ok_or_else(|| PyErr::validation("列表元素不能为 None")))
            .collect::<PyResult<Vec<_>>>()
            .map(Some),
        other => Err(PyErr::validation(format!(
            "Input should be a valid list, got {}",
            type_name(other)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn python_semantics() {
        assert_eq!(py_str(&json!(null)), "None");
        assert_eq!(py_str(&json!(["a", 1, true])), "['a', 1, True]");
        assert_eq!(py_str(&json!(2.0)), "2.0");
        assert!(!truthy(&json!(0.0)));
        assert_eq!(py_int(&json!(" 7 ")).unwrap(), 7);
        assert_eq!(py_int(&json!(2.9)).unwrap(), 2);
        assert_eq!(py_int(&json!("x")).unwrap_err().class, "ValueError");
        assert_eq!(py_len(&json!("流浪地球")).unwrap(), 4);
        assert_eq!(take_chars("流浪地球", 2), "流浪");
        assert!(py_eq(&json!(1), &json!(1.0)));
        assert!(py_eq(&json!(true), &json!(1)));
        assert_eq!(lax_int(&json!("3")).unwrap(), Some(3));
        assert!(lax_int(&json!(2.5)).is_err());
        assert_eq!(lax_bool(&json!("yes")).unwrap(), Some(true));
        assert!(lax_bool(&json!("maybe")).is_err());
        assert_eq!(lax_float(&json!("12.5")).unwrap(), Some(12.5));
        assert!(lax_str(&json!(5)).is_err());
        assert_eq!(get(&json!({"a": 1}), "b").unwrap(), &Value::Null);
        assert_eq!(get(&json!([1]), "a").unwrap_err().class, "AttributeError");
    }
}
