//! pydantic 宽松模式（lax）下的标量转换，以及 Python `json.dumps`、`int()` 的相关细节。
//!
//! 令牌载荷（`TokenPayload`）与登录响应里的权限（`UserPermissions`）在 Python 版都经过 pydantic
//! 校验，这里只实现它们用到的几种字段类型。

use std::fmt::Write as _;

use serde_json::Value;

/// 小写十六进制（Python `bytes.hex()`）。
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 宽松转换失败时的 pydantic 错误类型名（`int_parsing`、`bool_parsing` 等）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaxError(pub &'static str);

/// pydantic `Optional[int]`：整数、整值浮点数、布尔、数字字符串（去首尾空白，可带下划线与 `.0`）。
///
/// 与 Python 不同：只支持 `i64` 范围（Python 整数无上限）。
pub fn optional_int(value: Option<&Value>) -> Result<Option<i64>, LaxError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(i64::from(*b))),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Ok(Some(i))
            } else if n.is_u64() {
                Err(LaxError("int_parsing"))
            } else {
                let f = n.as_f64().unwrap_or(f64::NAN);
                if f.fract() == 0.0 && f.is_finite() && f.abs() < 9.2e18 {
                    #[allow(clippy::cast_possible_truncation)]
                    Ok(Some(f as i64))
                } else {
                    Err(LaxError("int_from_float"))
                }
            }
        }
        Some(Value::String(s)) => int_from_str(s).map(Some).ok_or(LaxError("int_parsing")),
        Some(_) => Err(LaxError("int_type")),
    }
}

/// pydantic 从字符串解析整数：去空白后按 Python `int()`，另外接受小数部分全为 0 的写法（`"1.0"`）。
fn int_from_str(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    if let Some(v) = mp_config::parse_py_int(trimmed) {
        return i64::try_from(v).ok();
    }
    let (int_part, frac) = trimmed.split_once('.')?;
    if frac.is_empty() || !frac.bytes().all(|b| b == b'0') {
        return None;
    }
    i64::try_from(mp_config::parse_py_int(int_part)?).ok()
}

/// pydantic `Optional[bool]`：布尔、0/1（整数或浮点）、不区分大小写的 `true/false/yes/no/on/off/t/f/y/n/1/0`。
pub fn optional_bool(value: Option<&Value>) -> Result<Option<bool>, LaxError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => lax_bool(v).map(Some),
    }
}

/// pydantic 宽松布尔（不接受 `null`）。
pub fn lax_bool(value: &Value) -> Result<bool, LaxError> {
    match value {
        Value::Bool(b) => Ok(*b),
        Value::Number(n) => match n.as_f64() {
            Some(0.0) => Ok(false),
            Some(1.0) => Ok(true),
            _ => Err(LaxError("bool_parsing")),
        },
        Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
            _ => Err(LaxError("bool_parsing")),
        },
        _ => Err(LaxError("bool_type")),
    }
}

/// pydantic `Optional[str]`：只接受字符串（宽松模式也不把数字转成字符串）。
pub fn optional_str(value: Option<&Value>) -> Result<Option<String>, LaxError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(LaxError("string_type")),
    }
}

/// Python `int(x)`（`PyJWT` 校验 `exp`/`iat`/`nbf` 时使用）：数字截断取整，字符串按十进制解析，布尔为 0/1。
#[must_use]
pub fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| {
            let f = n.as_f64()?;
            if f.is_finite() && f.abs() < 9.2e18 {
                #[allow(clippy::cast_possible_truncation)]
                Some(f.trunc() as i64)
            } else {
                None
            }
        }),
        Value::String(s) => mp_config::parse_py_int(s).and_then(|v| i64::try_from(v).ok()),
        _ => None,
    }
}

/// Python 真值判断（JSON 值）。
#[must_use]
pub fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `json.dumps`（默认 `ensure_ascii=True`，`separators=(",", ":")`）的字符串转义。
pub fn push_json_str(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

/// 定长比较（Python `hmac.compare_digest`）：长度不同直接返回 `false`，否则不提前退出。
#[must_use]
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lax_int_matches_pydantic() {
        for (input, expected) in [
            (json!("1"), Ok(Some(1))),
            (json!(" 2 "), Ok(Some(2))),
            (json!("1_000"), Ok(Some(1000))),
            (json!("1.0"), Ok(Some(1))),
            (json!("1.5"), Err(LaxError("int_parsing"))),
            (json!("+3"), Ok(Some(3))),
            (json!("0x10"), Err(LaxError("int_parsing"))),
            (json!(1.0), Ok(Some(1))),
            (json!(1.5), Err(LaxError("int_from_float"))),
            (json!(true), Ok(Some(1))),
            (json!(""), Err(LaxError("int_parsing"))),
            (json!("007"), Ok(Some(7))),
        ] {
            assert_eq!(optional_int(Some(&input)), expected, "{input}");
        }
    }

    #[test]
    fn lax_bool_matches_pydantic() {
        for (input, expected) in [
            (json!("TRUE"), Ok(true)),
            (json!("t"), Ok(true)),
            (json!("off"), Ok(false)),
            (json!(1), Ok(true)),
            (json!(0.0), Ok(false)),
            (json!(2), Err(LaxError("bool_parsing"))),
            (json!(" true "), Err(LaxError("bool_parsing"))),
            (json!(""), Err(LaxError("bool_parsing"))),
        ] {
            assert_eq!(lax_bool(&input), expected, "{input}");
        }
    }

    #[test]
    fn json_escape_matches_python_ensure_ascii() {
        let mut out = String::new();
        push_json_str(&mut out, "a\"\\\n\u{7f}é😀");
        assert_eq!(out, r#""a\"\\\n\u007f\u00e9\ud83d\ude00""#);
    }
}
