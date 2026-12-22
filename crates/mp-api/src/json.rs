//! 与 Python 版逐字节一致的 JSON 输出。
//!
//! - [`to_pydantic`]：`FastAPI` 响应（pydantic-core 的 `to_json`）：紧凑分隔符、非 ASCII 原样输出、
//!   浮点数用最短往返表示，`1e-5 <= |x| < 1e16` 用定点（整数值带 `.0`），否则写成 `1e-7`、
//!   `1.2345e+16`；无穷与 NaN 写作 `null`（`serde_json::Value` 本身不含这两种值）。
//! - [`to_python`]：`json.dumps(..., ensure_ascii=False, separators=(",", ":"))`（[`mp_core::pyjson`]），
//!   浮点数用 Python `repr`（`1e-05`、`1e+16`）。兼容分页重写响应体用它。
//! - [`setting_revision`]：设置版本号 `sha256:` + `json.dumps(sort_keys=True)` 的摘要。
//!
//! 字符串转义两边一致：只转义 `"`、`\`、`\n` 等与 U+0000–U+001F（小写十六进制），其余原样输出。

use std::fmt::Write as _;
use std::io;

use mp_core::pyjson::{self, DumpOptions};

use serde::Serialize as _;
use serde_json::Value;
use serde_json::ser::Formatter;

/// 浮点数输出风格。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatStyle {
    /// pydantic-core（`FastAPI` 响应）。
    Pydantic,
    /// Python `repr`（`json.dumps`）。
    PythonRepr,
}

/// 只改写浮点数的紧凑格式化器（其余方法的默认实现即紧凑格式）。
#[derive(Debug, Clone, Copy)]
struct PydanticFormatter;

impl Formatter for PydanticFormatter {
    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(pydantic_float(value).as_bytes())
    }

    fn write_f32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        self.write_f64(writer, f64::from(value))
    }
}

/// 按指定风格格式化浮点数。
#[must_use]
pub fn format_float(value: f64, style: FloatStyle) -> String {
    match style {
        FloatStyle::PythonRepr => pyjson::float_repr(value),
        FloatStyle::Pydantic => pydantic_float(value),
    }
}

fn pydantic_float(value: f64) -> String {
    if !value.is_finite() {
        return "null".to_owned();
    }
    // `{:e}` 给出最短往返的有效数字，例如 1.5e-7、-0e0、1e16。
    let sci = format!("{value:e}");
    let (mantissa, exponent) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let (sign, mantissa) = mantissa
        .strip_prefix('-')
        .map_or(("", mantissa), |rest| ("-", rest));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let mut out = String::from(sign);
    if (-5..16).contains(&exponent) {
        if exponent >= 0 {
            let point = usize::try_from(exponent).unwrap_or(0) + 1;
            if digits.len() <= point {
                out.push_str(&digits);
                out.extend(std::iter::repeat_n('0', point - digits.len()));
                out.push_str(".0");
            } else {
                out.push_str(&digits[..point]);
                out.push('.');
                out.push_str(&digits[point..]);
            }
        } else {
            out.push_str("0.");
            let zeros = usize::try_from(-exponent - 1).unwrap_or(0);
            out.extend(std::iter::repeat_n('0', zeros));
            out.push_str(&digits);
        }
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        if exponent >= 0 {
            out.push('+');
        }
        out.push_str(&exponent.to_string());
    }
    out
}

/// pydantic 响应字节。
#[must_use]
pub fn to_pydantic(value: &Value) -> Vec<u8> {
    let mut buffer = Vec::with_capacity(128);
    let mut serializer = serde_json::Serializer::with_formatter(&mut buffer, PydanticFormatter);
    // 写入内存缓冲区不会失败（`Value` 的键都是字符串）。
    let _ = value.serialize(&mut serializer);
    buffer
}

/// `json.dumps(value, ensure_ascii=False, separators=(",", ":"))` 字节。
#[must_use]
pub fn to_python(value: &Value) -> Vec<u8> {
    pyjson::dumps(value, &COMPACT_UNICODE).into_bytes()
}

const COMPACT_UNICODE: DumpOptions = DumpOptions {
    ensure_ascii: false,
    item_separator: ",",
    key_separator: ":",
    sort_keys: false,
};

/// Python `build_setting_revision`：`sha256:` + 排序键紧凑 JSON 的 SHA-256 十六进制摘要。
#[must_use]
pub fn setting_revision(value: &Value) -> String {
    let text = pyjson::dumps(value, &DumpOptions::SORTED_COMPACT_UNICODE);
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    let mut out = String::from("sha256:");
    for byte in digest.as_ref() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Python `type(value).__name__`（JSON 值只会是这几种类型）。
#[must_use]
pub fn py_type_name(value: &Value) -> &'static str {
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

/// Python 的 `==`：数值按大小比较（`1 == 1.0 == True`），容器逐项比较，对象不看键顺序。
#[must_use]
pub fn py_eq(left: &Value, right: &Value) -> bool {
    let number = |value: &Value| match value {
        Value::Bool(flag) => Some(serde_json::Number::from(u8::from(*flag))),
        Value::Number(number) => Some(number.clone()),
        _ => None,
    };
    match (left, right) {
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| py_eq(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| py_eq(a, b)))
        }
        _ => match (number(left), number(right)) {
            (Some(a), Some(b)) if a.is_f64() || b.is_f64() => a.as_f64() == b.as_f64(),
            (Some(a), Some(b)) => a == b,
            _ => left == right,
        },
    }
}

/// 解析数据库 `json` 列文本（`NULL` 与非法 JSON 视为 `None`）。
#[must_use]
pub fn parse_column(text: Option<&str>) -> Value {
    text.and_then(|t| serde_json::from_str(t).ok())
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Value {
        serde_json::from_str(include_str!("../../../contracts/api/static.json")).unwrap()
    }

    #[test]
    fn floats_match_python() {
        let fixture = fixture();
        for row in fixture["json_floats"].as_array().unwrap() {
            let input: f64 = row[0].as_str().unwrap().parse().unwrap();
            assert_eq!(
                format_float(input, FloatStyle::Pydantic),
                row[1].as_str().unwrap(),
                "pydantic {input}"
            );
            assert_eq!(
                format_float(input, FloatStyle::PythonRepr),
                row[2].as_str().unwrap(),
                "repr {input}"
            );
        }
    }

    #[test]
    fn revisions_match_python() {
        let fixture = fixture();
        for case in fixture["value_cases"].as_array().unwrap() {
            if let Some(revision) = case.get("revision") {
                assert_eq!(&Value::String(setting_revision(&case["value"])), revision);
            }
        }
    }

    #[test]
    fn writers_escape_like_python() {
        let value =
            serde_json::json!({"a": "中\u{1}\"\\\n\u{7f}\u{2028}", "b": [1, 2.5, null, true]});
        assert_eq!(
            String::from_utf8(to_pydantic(&value)).unwrap(),
            "{\"a\":\"中\\u0001\\\"\\\\\\n\u{7f}\u{2028}\",\"b\":[1,2.5,null,true]}"
        );
        assert_eq!(py_type_name(&serde_json::json!(1.0)), "float");
        assert_eq!(py_type_name(&serde_json::json!(1)), "int");
    }
}
