//! 与 Python 值语义一致的小工具（只覆盖 JSON 值）。

use mp_config::{float_repr, str_repr};
use mp_core::pyjson::{DumpOptions, dumps as dump};
use serde_json::{Map, Value};

/// `json.dumps(value, ensure_ascii=False)`。
#[must_use]
pub fn dumps(value: &Value) -> String {
    dump(
        value,
        &DumpOptions {
            ensure_ascii: false,
            ..DumpOptions::PYTHON_DEFAULT
        },
    )
}

/// `json.dumps(value, ensure_ascii=False, indent=2)`。
#[must_use]
pub fn dumps_indent(value: &Value) -> String {
    let mut out = String::new();
    write_indent(&mut out, value, 0);
    out
}

fn new_line(out: &mut String, depth: usize) {
    out.push('\n');
    out.extend(std::iter::repeat_n(' ', depth * 2));
}

fn write_indent(out: &mut String, value: &Value, depth: usize) {
    match value {
        Value::Array(items) if !items.is_empty() => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                new_line(out, depth + 1);
                write_indent(out, item, depth + 1);
            }
            new_line(out, depth);
            out.push(']');
        }
        Value::Object(map) if !map.is_empty() => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                new_line(out, depth + 1);
                mp_core::pyjson::write_str(out, key, false);
                out.push_str(": ");
                write_indent(out, item, depth + 1);
            }
            new_line(out, depth);
            out.push('}');
        }
        other => out.push_str(&dumps(other)),
    }
}

/// `str(value)`。
#[must_use]
pub fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => repr(other),
    }
}

/// `repr(value)`。
#[must_use]
pub fn repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => match (number.as_i64(), number.as_u64()) {
            (Some(number), _) => number.to_string(),
            (None, Some(number)) => number.to_string(),
            (None, None) => float_repr(number.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(text) => str_repr(text),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(map) => {
            let items: Vec<String> = map
                .iter()
                .map(|(key, value)| format!("{}: {}", str_repr(key), repr(value)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

/// `type(value).__name__`。
#[must_use]
pub fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `left == right`：布尔与数字、整数与浮点按数值比较。
#[must_use]
pub fn equal(left: &Value, right: &Value) -> bool {
    let number = |value: &Value| match value {
        Value::Bool(value) => Some(f64::from(u8::from(*value))),
        Value::Number(value) => value.as_f64(),
        _ => None,
    };
    match (left, right) {
        (Value::Number(a), Value::Number(b)) if a == b => true,
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| equal(a, b))
        }
        (Value::Object(a), Value::Object(b)) => same_entries(a, b),
        _ => match (number(left), number(right)) {
            #[expect(clippy::float_cmp, reason = "Python 的数值相等就是精确比较")]
            (Some(a), Some(b)) => a == b,
            _ => left == right,
        },
    }
}

fn same_entries(left: &Map<String, Value>, right: &Map<String, Value>) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .all(|(key, value)| right.get(key).is_some_and(|other| equal(value, other)))
}

/// 前 `count` 个字符。
#[must_use]
pub fn head(text: &str, count: usize) -> &str {
    text.char_indices()
        .nth(count)
        .map_or(text, |(index, _)| &text[..index])
}

/// 紧凑回执对象。
#[macro_export]
#[doc(hidden)]
macro_rules! receipt {
    ($($body:tt)+) => { $crate::py::dumps(&serde_json::json!($($body)+)) };
}
