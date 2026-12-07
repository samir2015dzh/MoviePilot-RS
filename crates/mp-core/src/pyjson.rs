//! 与 Python 标准库 `json.dumps` 逐字节一致的序列化。
//!
//! Python 版多处把 JSON 文本直接落库或参与签名：Outbox 的 `payload` 列（SQLAlchemy `JSON` 类型，
//! 默认 `json.dumps`，`ensure_ascii=True`、分隔符 `", "`/`": "`）、出站 webhook 请求体
//! （`ensure_ascii=False`、紧凑分隔符、`sort_keys=True`）、文件系统代理的逐行协议。Rust 侧写出的文本
//! 必须与之相同，双方才能互读互写、签名一致。
//!
//! 与 `serde_json` 输出的差别：
//!
//! - 浮点数按 Python `repr` 规则：十进制指数在 `(-4, 16]` 之外用科学计数法，指数至少两位且带符号
//!   （`1e+16`、`1.5e-05`），整数值带 `.0`（`9007199254740992.0`）；`NaN`/`Infinity` 原样输出。
//! - `ensure_ascii=True` 时 `0x7f` 及以上字符写成 `\uXXXX`（小写十六进制，BMP 外写成代理对）；
//!   `ensure_ascii=False` 时只转义 `"`、`\` 与控制字符。
//! - 分隔符与键排序可配置；对象键保持插入顺序（工作区启用了 `serde_json/preserve_order`）。
//!
//! 解析侧：本 crate 为 `serde_json` 打开 `float_roundtrip`，浮点文本按正确舍入解析（与 Python `float()`
//! 相同），读回后再写出不会改变末位。
//!
//! 已知差异：超出 `i64`/`u64` 范围的整数在 `serde_json` 解析时已变成浮点数，无法还原 Python 的任意精度整数；
//! JSON 文本 `-0` 被 `serde_json` 解析为浮点 `-0.0`（Python 为整数 `0`）。

use std::fmt::Write as _;

use serde_json::Value;

/// `json.dumps` 的格式参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DumpOptions {
    /// 非 ASCII 字符是否转义为 `\uXXXX`。
    pub ensure_ascii: bool,
    /// 数组元素、对象成员之间的分隔符。
    pub item_separator: &'static str,
    /// 对象键与值之间的分隔符。
    pub key_separator: &'static str,
    /// 是否按键排序（Python 按码点比较，等价于 UTF-8 字节序）。
    pub sort_keys: bool,
}

impl DumpOptions {
    /// `json.dumps(value)` 的默认参数，也是 `SQLAlchemy` `JSON` 列的序列化方式。
    pub const PYTHON_DEFAULT: Self = Self {
        ensure_ascii: true,
        item_separator: ", ",
        key_separator: ": ",
        sort_keys: false,
    };

    /// `json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True)`，出站 webhook 请求体。
    pub const SORTED_COMPACT_UNICODE: Self = Self {
        ensure_ascii: false,
        item_separator: ",",
        key_separator: ":",
        sort_keys: true,
    };
}

impl Default for DumpOptions {
    fn default() -> Self {
        Self::PYTHON_DEFAULT
    }
}

/// 按 Python `json.dumps` 规则序列化。
#[must_use]
pub fn dumps(value: &Value, options: &DumpOptions) -> String {
    let mut out = String::new();
    write_value(&mut out, value, options);
    out
}

/// `json.dumps(value)`：Python 默认参数。
#[must_use]
pub fn dumps_default(value: &Value) -> String {
    dumps(value, &DumpOptions::PYTHON_DEFAULT)
}

/// 把一个值写入输出缓冲。
pub fn write_value(out: &mut String, value: &Value, options: &DumpOptions) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => {
            if let Some(i) = number.as_i64() {
                let _ = write!(out, "{i}");
            } else if let Some(u) = number.as_u64() {
                let _ = write!(out, "{u}");
            } else {
                out.push_str(&float_json(number.as_f64().unwrap_or(f64::NAN)));
            }
        }
        Value::String(s) => write_str(out, s, options.ensure_ascii),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(options.item_separator);
                }
                write_value(out, item, options);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            if options.sort_keys {
                entries.sort_by(|a, b| a.0.cmp(b.0));
            }
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push_str(options.item_separator);
                }
                write_str(out, key, options.ensure_ascii);
                out.push_str(options.key_separator);
                write_value(out, item, options);
            }
            out.push('}');
        }
    }
}

/// 写入带引号的 JSON 字符串。
pub fn write_str(out: &mut String, s: &str, ensure_ascii: bool) {
    write_code_points(out, s.chars().map(u32::from), ensure_ascii);
}

/// 按码点写入带引号的 JSON 字符串；码点可以是单独的代理项（Python `str` 允许，如
/// `surrogateescape` 解码出的 `\udcff`），此时只能以 `\uXXXX` 形式输出。
pub fn write_code_points(
    out: &mut String,
    code_points: impl IntoIterator<Item = u32>,
    ensure_ascii: bool,
) {
    out.push('"');
    for cp in code_points {
        match cp {
            0x22 => out.push_str("\\\""),
            0x5c => out.push_str("\\\\"),
            0x0a => out.push_str("\\n"),
            0x0d => out.push_str("\\r"),
            0x09 => out.push_str("\\t"),
            0x08 => out.push_str("\\b"),
            0x0c => out.push_str("\\f"),
            0..0x20 => push_u_escape(out, cp),
            0x20..0x7f => out.push(char::from(u8::try_from(cp).unwrap_or(b'?'))),
            _ => match char::from_u32(cp) {
                Some(c) if !ensure_ascii => out.push(c),
                Some(_) if cp >= 0x1_0000 => {
                    let v = cp - 0x1_0000;
                    push_u_escape(out, 0xd800 | (v >> 10));
                    push_u_escape(out, 0xdc00 | (v & 0x3ff));
                }
                _ => push_u_escape(out, cp),
            },
        }
    }
    out.push('"');
}

fn push_u_escape(out: &mut String, unit: u32) {
    let _ = write!(out, "\\u{unit:04x}");
}

/// JSON 中的浮点数：`float.__repr__`，非有限值写成 `NaN`、`Infinity`、`-Infinity`。
#[must_use]
pub fn float_json(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_owned()
    } else if value.is_infinite() {
        if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned()
    } else {
        float_repr(value)
    }
}

/// Python `repr(float)`：最短往返的十进制数字，按 `CPython` `float_repr_style = 'short'` 的规则排版。
#[must_use]
pub fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    if value == 0.0 {
        return format!("{sign}0.0");
    }
    // Rust 的 `{:e}` 同样输出最短往返数字：形如 `1.2345e-7`。
    let formatted = format!("{:e}", value.abs());
    let (mantissa, exponent) = formatted.split_once('e').unwrap_or((&formatted, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent: i32 = exponent.parse().unwrap_or(0);
    // decpt：小数点相对数字串开头的位置（0.d1d2... × 10^decpt）。
    let decpt = exponent + 1;
    let len = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    let body = if decpt > -4 && decpt <= 16 {
        if decpt <= 0 {
            format!(
                "0.{}{digits}",
                "0".repeat(usize::try_from(-decpt).unwrap_or(0))
            )
        } else if decpt >= len {
            format!(
                "{digits}{}.0",
                "0".repeat(usize::try_from(decpt - len).unwrap_or(0))
            )
        } else {
            let split = usize::try_from(decpt).unwrap_or(0);
            format!("{}.{}", &digits[..split], &digits[split..])
        }
    } else {
        let (first, rest) = digits.split_at(1);
        let exp_sign = if exponent < 0 { '-' } else { '+' };
        let fraction = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        format!("{first}{fraction}e{exp_sign}{:02}", exponent.unsigned_abs())
    };
    format!("{sign}{body}")
}

/// 按 Python 规则截断字符串到最多 `max_chars` 个码点（`str[:n]`）。
#[must_use]
pub fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((index, _)) => &s[..index],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn float_repr_matches_python() {
        let cases = [
            (1e16, "1e+16"),
            (1.5e-5, "1.5e-05"),
            (0.0001, "0.0001"),
            (-0.0, "-0.0"),
            (0.0, "0.0"),
            (9_007_199_254_740_992.0, "9007199254740992.0"),
            (1.0, "1.0"),
            (123.456, "123.456"),
            (1e22, "1e+22"),
            (1.7e308, "1.7e+308"),
            (5e-324, "5e-324"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1_700_000_000.123_456_7, "1700000000.1234567"),
            (1_234_567_890_123_456.0, "1234567890123456.0"),
            (12_345_678_901_234_567.0, "1.2345678901234568e+16"),
        ];
        for (value, expected) in cases {
            assert_eq!(float_repr(value), expected, "{value}");
        }
    }

    #[test]
    fn dumps_default_matches_python() {
        let value = json!({"a": 1e16, "b": 1.5e-5, "c": 0.0001, "d": -0.0, "g": "中\u{7f}\u{2028}😀", "h": [1, "x", null, true]});
        assert_eq!(
            dumps_default(&value),
            r#"{"a": 1e+16, "b": 1.5e-05, "c": 0.0001, "d": -0.0, "g": "\u4e2d\u007f\u2028\ud83d\ude00", "h": [1, "x", null, true]}"#
        );
    }

    #[test]
    fn sorted_compact_unicode() {
        let value = json!({"b": "中\u{7f}\n", "a": {"z": 1, "y": [1.0]}});
        assert_eq!(
            dumps(&value, &DumpOptions::SORTED_COMPACT_UNICODE),
            "{\"a\":{\"y\":[1.0],\"z\":1},\"b\":\"中\u{7f}\\n\"}"
        );
    }

    #[test]
    fn code_points_with_lone_surrogate() {
        let mut out = String::new();
        write_code_points(&mut out, [0x61, 0xdcff, 0x4e2d], true);
        assert_eq!(out, r#""a\udcff\u4e2d""#);
    }

    #[test]
    fn truncate_by_code_points() {
        assert_eq!(truncate_chars("中文abc", 3), "中文a");
        assert_eq!(truncate_chars("ab", 3), "ab");
    }
}
