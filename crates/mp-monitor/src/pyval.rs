//! 快照 JSON 值上的 Python 语义：真值、相等、比较与 `json.dumps(indent=2, ensure_ascii=False)`。
//!
//! 快照文件里的值来自各存储模块，形状不受约束（旧版快照的条目甚至可以是裸数字），Python 版直接对
//! 原始值做 `!=`、`max()` 与真值判断；这里在 `serde_json::Value` 上复刻同样的规则，保证整数与浮点
//! 混用时（`100 == 100.0`、`max(100, 100.0)` 取前者）结果和写出的文本都一致。

use std::cmp::Ordering;

use mp_core::pyjson::{DumpOptions, write_value};
use serde_json::{Map, Value};

/// Python `bool(value)`。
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

/// 数值（含布尔）的比较键；整数保留精确值。
#[derive(Debug, Clone, Copy)]
enum Num {
    Int(i128),
    Float(f64),
}

fn num(value: &Value) -> Option<Num> {
    match value {
        Value::Bool(b) => Some(Num::Int(i128::from(*b))),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(Num::Int(i128::from(i)))
            } else if let Some(u) = n.as_u64() {
                Some(Num::Int(i128::from(u)))
            } else {
                n.as_f64().map(Num::Float)
            }
        }
        _ => None,
    }
}

#[allow(clippy::cast_precision_loss)]
fn cmp_num(a: Num, b: Num) -> Option<Ordering> {
    match (a, b) {
        (Num::Int(x), Num::Int(y)) => Some(x.cmp(&y)),
        (Num::Float(x), Num::Float(y)) => x.partial_cmp(&y),
        (Num::Int(x), Num::Float(y)) => cmp_int_float(x, y),
        (Num::Float(x), Num::Int(y)) => cmp_int_float(y, x).map(Ordering::reverse),
    }
}

/// 整数与浮点按数学值比较（Python 不经浮点舍入）。
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn cmp_int_float(int: i128, float: f64) -> Option<Ordering> {
    if float.is_nan() {
        return None;
    }
    if float.is_infinite() {
        return Some(if float > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    let floor = float.floor();
    // |float| < 2^127 时可以精确转成 i128 比较；更大的整数部分直接决定大小。
    if floor.abs() >= 1.7e38 {
        return Some(if float > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    let whole = floor as i128;
    match int.cmp(&whole) {
        Ordering::Equal if float > floor => Some(Ordering::Less),
        other => Some(other),
    }
}

/// Python `a == b`（数值跨整数、浮点与布尔比较，容器逐项比较）。
#[must_use]
pub fn eq(a: &Value, b: &Value) -> bool {
    if let (Some(x), Some(y)) = (num(a), num(b)) {
        return cmp_num(x, y) == Some(Ordering::Equal);
    }
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| eq(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| eq(v, w)))
        }
        _ => a == b,
    }
}

/// Python `a < b`；类型不可比较时为 `Err`（`TypeError`）。
pub fn lt(a: &Value, b: &Value) -> Result<bool, String> {
    if let (Some(x), Some(y)) = (num(a), num(b)) {
        return Ok(cmp_num(x, y) == Some(Ordering::Less));
    }
    if let (Value::String(x), Value::String(y)) = (a, b) {
        return Ok(x < y);
    }
    Err(format!(
        "'<' not supported between instances of '{}' and '{}'",
        type_name(a),
        type_name(b)
    ))
}

/// Python 内置 `max(a, b)`：相等时保留前者。
pub fn max2(a: &Value, b: &Value) -> Result<Value, String> {
    Ok(if lt(a, b)? { b.clone() } else { a.clone() })
}

/// Python 类型名（错误文案用）。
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

/// `dict.get(key, default)`：键不存在时取默认值（存在但为 `null` 时保留 `null`）。
#[must_use]
pub fn get_or<'a>(object: &'a Map<String, Value>, key: &str, default: &'a Value) -> &'a Value {
    object.get(key).unwrap_or(default)
}

/// `json.dumps(value, ensure_ascii=False, indent=2)`：键保持插入顺序，浮点按 Python `repr`。
#[must_use]
pub fn dumps_indent2(value: &Value) -> String {
    let mut out = String::new();
    write_indented(&mut out, value, 0);
    out
}

const SCALAR: DumpOptions = DumpOptions {
    ensure_ascii: false,
    item_separator: ",",
    key_separator: ": ",
    sort_keys: false,
};

fn newline(out: &mut String, level: usize) {
    out.push('\n');
    for _ in 0..level {
        out.push_str("  ");
    }
}

fn write_indented(out: &mut String, value: &Value, level: usize) {
    match value {
        Value::Array(items) if !items.is_empty() => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, level + 1);
                write_indented(out, item, level + 1);
            }
            newline(out, level);
            out.push(']');
        }
        Value::Object(map) if !map.is_empty() => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, level + 1);
                write_value(out, &Value::String(key.clone()), &SCALAR);
                out.push_str(": ");
                write_indented(out, item, level + 1);
            }
            newline(out, level);
            out.push('}');
        }
        other => write_value(out, other, &SCALAR),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numeric_semantics() {
        assert!(eq(&json!(100), &json!(100.0)));
        assert!(eq(&json!(true), &json!(1)));
        assert!(!eq(&json!(null), &json!(0)));
        assert_eq!(max2(&json!(100), &json!(100.0)).unwrap(), json!(100));
        assert_eq!(max2(&json!(100), &json!(100.5)).unwrap(), json!(100.5));
        assert!(max2(&json!(null), &json!(1)).is_err());
        assert!(
            lt(
                &json!(9_007_199_254_740_993_i64),
                &json!(9_007_199_254_740_994.0)
            )
            .unwrap()
        );
        assert!(!truthy(&json!(0.0)));
        assert!(truthy(&json!("x")));
    }

    #[test]
    fn indent_layout() {
        let value = json!({"a": [], "b": {}, "c": {"d": [1, 2.5, "é"]}});
        assert_eq!(
            dumps_indent2(&value),
            "{\n  \"a\": [],\n  \"b\": {},\n  \"c\": {\n    \"d\": [\n      1,\n      2.5,\n      \"é\"\n    ]\n  }\n}"
        );
    }
}
