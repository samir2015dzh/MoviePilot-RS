//! JSON 值上的 Python 语义：`==`、`<`、`in`、`str()`、`casefold()` 与 `json.dumps(sort_keys=True)`。

use std::cmp::Ordering;
use std::fmt::Write as _;

use serde_json::{Map, Number, Value};

pub use mp_media::text::{py_repr, py_str, py_strip};

/// Python `a == b`（`int`/`float`/`bool` 按数值相等，列表逐项，字典按键集合与值）。
#[must_use]
pub fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(key, value)| y.get(key).is_some_and(|other| py_eq(value, other)))
        }
        _ => match (numeric(a), numeric(b)) {
            (Some(x), Some(y)) => numbers_equal(&x, &y),
            _ => false,
        },
    }
}

/// Python 数值（`bool` 视为 0/1）。
#[derive(Debug, Clone, Copy)]
enum Num {
    Int(i128),
    Float(f64),
}

fn numeric(value: &Value) -> Option<Num> {
    match value {
        Value::Bool(flag) => Some(Num::Int(i128::from(*flag))),
        Value::Number(number) => Some(number_value(number)),
        _ => None,
    }
}

fn number_value(number: &Number) -> Num {
    if let Some(i) = number.as_i64() {
        Num::Int(i128::from(i))
    } else if let Some(u) = number.as_u64() {
        Num::Int(i128::from(u))
    } else {
        Num::Float(number.as_f64().unwrap_or(f64::NAN))
    }
}

#[allow(clippy::cast_precision_loss)]
fn as_f64(num: Num) -> f64 {
    match num {
        Num::Int(i) => i as f64,
        Num::Float(f) => f,
    }
}

// Python 的数值 `==` 是精确比较。
#[allow(clippy::float_cmp)]
fn numbers_equal(a: &Num, b: &Num) -> bool {
    match (a, b) {
        (Num::Int(x), Num::Int(y)) => x == y,
        _ => as_f64(*a) == as_f64(*b),
    }
}

fn numbers_cmp(a: Num, b: Num) -> Option<Ordering> {
    match (a, b) {
        (Num::Int(x), Num::Int(y)) => Some(x.cmp(&y)),
        _ => as_f64(a).partial_cmp(&as_f64(b)),
    }
}

/// Python 富比较 `a < b` 等的顺序；类型不可比（Python 抛 `TypeError`）时为 `None`。
///
/// 数值（含 `bool`）按数值，字符串按码点，列表按字典序（先找第一处不相等的元素）。
#[must_use]
pub fn py_cmp(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::String(x), Value::String(y)) => Some(x.cmp(y)),
        (Value::Array(x), Value::Array(y)) => {
            for (p, q) in x.iter().zip(y) {
                if !py_eq(p, q) {
                    return py_cmp(p, q);
                }
            }
            Some(x.len().cmp(&y.len()))
        }
        _ => numbers_cmp(numeric(a)?, numeric(b)?),
    }
}

/// Python `value in container`（列表成员按 `==`）。
#[must_use]
pub fn py_in(value: &Value, items: &[Value]) -> bool {
    items.iter().any(|item| py_eq(item, value))
}

/// Python `isinstance(value, int) and not isinstance(value, bool)`。
#[must_use]
pub fn is_int(value: &Value) -> bool {
    matches!(value, Value::Number(n) if n.is_i64() || n.is_u64())
}

/// Python `isinstance(value, (int, float)) and not isinstance(value, bool)`。
#[must_use]
pub fn is_number(value: &Value) -> bool {
    matches!(value, Value::Number(_))
}

/// Python 标量（`str`/`int`/`float`/`bool`）。
#[must_use]
pub fn is_scalar(value: &Value) -> bool {
    matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
}

/// Python `str.casefold()` 的近似：Unicode 小写映射，`ß` 折叠为 `ss`。
#[must_use]
pub fn casefold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            'ß' | 'ẞ' => out.push_str("ss"),
            'ς' => out.push('σ'),
            _ => out.extend(ch.to_lowercase()),
        }
    }
    out
}

/// Python `str.upper()`（完整大写映射）。
#[must_use]
pub fn upper(text: &str) -> String {
    text.to_uppercase()
}

/// Python `str.capitalize()`：首字符标题大写，其余小写。
#[must_use]
pub fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out: String = title_case(first);
    out.push_str(&chars.as_str().to_lowercase());
    out
}

fn title_case(ch: char) -> String {
    // 只有少数双字母字符（如 `ǆ`）的标题形式不同于大写；与 Python 的差异限于这些字符。
    match ch {
        'ǆ' | 'ǅ' | 'Ǆ' => "ǅ".into(),
        'ǉ' | 'ǈ' | 'Ǉ' => "ǈ".into(),
        'ǌ' | 'ǋ' | 'Ǌ' => "ǋ".into(),
        'ǳ' | 'ǲ' | 'Ǳ' => "ǲ".into(),
        _ => ch.to_uppercase().collect(),
    }
}

/// Python `str.isdigit()`（只认 ASCII 数字；非空）。
#[must_use]
pub fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// `_enum_text(value)`：`None` 为空串，其余 `str(value).strip()`。
#[must_use]
pub fn enum_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(value) => py_strip(&py_str(value)).to_owned(),
    }
}

/// `str(value or "").strip()`：假值为空串。
#[must_use]
pub fn text_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(value) if truthy(value) => py_strip(&py_str(value)).to_owned(),
        _ => String::new(),
    }
}

/// Python 真值。
#[must_use]
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|f| f != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python 切片 `text[:n]`（按字符）。
#[must_use]
pub fn prefix(text: &str, n: usize) -> &str {
    text.char_indices()
        .nth(n)
        .map_or(text, |(index, _)| &text[..index])
}

/// `json.dumps(value, sort_keys=True, ensure_ascii=..., separators=...)`。
#[must_use]
pub fn dumps_sorted(value: &Value, ensure_ascii: bool, compact: bool) -> String {
    let mut out = String::new();
    write_sorted(&mut out, value, ensure_ascii, compact);
    out
}

fn write_sorted(out: &mut String, value: &Value, ensure_ascii: bool, compact: bool) {
    let (item_sep, key_sep) = if compact { (",", ":") } else { (", ", ": ") };
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => match number_value(number) {
            Num::Int(i) => {
                let _ = write!(out, "{i}");
            }
            Num::Float(f) => out.push_str(&mp_config::float_repr(f)),
        },
        Value::String(text) => write_string(out, text, ensure_ascii),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(item_sep);
                }
                write_sorted(out, item, ensure_ascii, compact);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push_str(item_sep);
                }
                write_string(out, key, ensure_ascii);
                out.push_str(key_sep);
                write_sorted(out, &map[key], ensure_ascii, compact);
            }
            out.push('}');
        }
    }
}

fn write_string(out: &mut String, text: &str, ensure_ascii: bool) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if ensure_ascii && !c.is_ascii() => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// 小写十六进制（Python `hexdigest()`）。
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// 复制对象并只保留给定键（不存在的键跳过）。
#[must_use]
pub fn pick(map: &Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|key| {
            map.get(*key)
                .map(|value| ((*key).to_owned(), value.clone()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn equality_and_order() {
        assert!(py_eq(&json!(1), &json!(1.0)));
        assert!(py_eq(&json!(true), &json!(1)));
        assert!(!py_eq(&json!("1"), &json!(1)));
        assert_eq!(py_cmp(&json!(1), &json!(2.5)), Some(Ordering::Less));
        assert_eq!(py_cmp(&json!("a"), &json!(1)), None);
        assert_eq!(py_cmp(&json!([1, 2]), &json!([1, 3])), Some(Ordering::Less));
        assert_eq!(py_cmp(&json!([1]), &json!([1, 0])), Some(Ordering::Less));
        assert_eq!(py_cmp(&json!([1, "a"]), &json!([1, 2])), None);
    }

    #[test]
    fn dumps() {
        let value = json!({"b": [1, 2.5, "中"], "a": null});
        assert_eq!(
            dumps_sorted(&value, true, true),
            r#"{"a":null,"b":[1,2.5,"\u4e2d"]}"#
        );
        assert_eq!(
            dumps_sorted(&value, false, false),
            r#"{"a": null, "b": [1, 2.5, "中"]}"#
        );
    }

    #[test]
    fn text_helpers() {
        assert_eq!(capitalize("yUE"), "Yue");
        assert_eq!(casefold("Straße"), "strasse");
        assert_eq!(prefix("2001-01-01", 4), "2001");
        assert_eq!(prefix("中文", 4), "中文");
    }
}
