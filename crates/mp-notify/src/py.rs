//! Python 语义辅助：真值、`str()`/`repr()`、`json.dumps`、`base64`、`urllib.parse.quote`、
//! `str.splitlines`/`str.strip` 与 `format_compact_size`，保证与 Python 版逐字节一致。

use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use mp_core::pyjson::{self, DumpOptions};
use serde_json::{Map, Value};

/// 小写十六进制编码（`bytes.hex()` / `hexdigest()`）。
#[must_use]
pub fn hex_lower(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// JSON 对象（Python `dict`），保持插入顺序。
pub type JsonMap = Map<String, Value>;

/// Python 真值判断（`bool(value)`）。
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

/// `value in (None, "")`。
#[must_use]
pub fn is_none_or_empty(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(_) => false,
    }
}

/// Python `str(value)`。
#[must_use]
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python `repr(value)`（字典、列表按 Python 字面量格式）。
#[must_use]
pub fn py_repr(value: &Value) -> String {
    let mut out = String::new();
    write_repr(&mut out, value);
    out
}

fn write_repr(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("None"),
        Value::Bool(true) => out.push_str("True"),
        Value::Bool(false) => out.push_str("False"),
        Value::Number(n) => {
            if n.is_f64() {
                out.push_str(&pyjson::float_repr(n.as_f64().unwrap_or(0.0)));
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => out.push_str(&repr_str(s)),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_repr(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                out.push_str(&repr_str(key));
                out.push_str(": ");
                write_repr(out, item);
            }
            out.push('}');
        }
    }
}

/// Python `repr(str)`：默认单引号，含单引号且不含双引号时改用双引号。
#[must_use]
pub fn repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if is_printable(c) => out.push(c),
            c => {
                let code = u32::from(c);
                if code < 0x100 {
                    let _ = write!(out, "\\x{code:02x}");
                } else if code < 0x1_0000 {
                    let _ = write!(out, "\\u{code:04x}");
                } else {
                    let _ = write!(out, "\\U{code:08x}");
                }
            }
        }
    }
    out.push(quote);
    out
}

/// 近似 Python `str.isprintable`：控制字符、分隔符与未分配私用区之外均视为可打印。
fn is_printable(c: char) -> bool {
    if c == ' ' {
        return true;
    }
    !(c.is_control()
        || c.is_whitespace()
        || matches!(u32::from(c), 0xAD | 0x200B..=0x200F | 0x2028..=0x202E | 0x2060..=0x2064 | 0xFEFF | 0xD800..=0xDFFF))
}

/// `json.dumps(value)`（默认分隔符），`ensure_ascii` 可选。
#[must_use]
pub fn dumps(value: &Value, ensure_ascii: bool) -> String {
    pyjson::dumps(
        value,
        &DumpOptions {
            ensure_ascii,
            ..DumpOptions::PYTHON_DEFAULT
        },
    )
}

/// Python `str.isspace()` 判定的空白字符（比 Rust 多 `\x1c`～`\x1f`）。
#[must_use]
pub fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python `str.strip()`。
#[must_use]
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// Python `str.lstrip()`。
#[must_use]
pub fn lstrip(s: &str) -> &str {
    s.trim_start_matches(is_py_space)
}

/// Python `str.splitlines()`（不保留行尾）。
#[must_use]
pub fn splitlines(s: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut iter = s.char_indices().peekable();
    while let Some((index, c)) = iter.next() {
        let is_break = matches!(
            c,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        lines.push(&s[start..index]);
        let mut end = index + c.len_utf8();
        if c == '\r'
            && let Some(&(next_index, '\n')) = iter.peek()
        {
            end = next_index + 1;
            iter.next();
        }
        start = end;
    }
    if start < s.len() {
        lines.push(&s[start..]);
    }
    lines
}

/// 把连续空白（Python `\s+`）折叠为单个空格。
#[must_use]
pub fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_space = false;
    for c in s.chars() {
        if is_py_space(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out
}

/// 字符串的 UTF-16 码元数。
#[must_use]
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// Python `str[:n]`（按码点）。
#[must_use]
pub fn char_prefix(s: &str, n: usize) -> &str {
    pyjson::truncate_chars(s, n)
}

/// 码点数。
#[must_use]
pub fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// `urllib.parse.quote(s, safe=safe)`：UTF-8 百分号编码，字母数字与 `_.-~` 恒不编码。
#[must_use]
pub fn quote(s: &str, safe: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        let c = char::from(byte);
        if byte.is_ascii_alphanumeric()
            || matches!(c, '_' | '.' | '-' | '~')
            || (byte.is_ascii() && safe.contains(c))
        {
            out.push(c);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// `urllib.parse.quote_plus(s)`：空格编码为 `+`。
#[must_use]
pub fn quote_plus(s: &str) -> String {
    quote(s, " ").replace(' ', "+")
}

/// `urllib.parse.urlencode(pairs)`（requests 表单正文）。
#[must_use]
pub fn urlencode(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", quote_plus(k), quote_plus(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// `base64.b64encode(data).decode()`。
#[must_use]
pub fn b64encode(data: &[u8]) -> String {
    STANDARD.encode(data)
}

/// `base64.urlsafe_b64encode(data).decode().rstrip("=")`。
#[must_use]
pub fn urlsafe_b64encode_nopad(data: &[u8]) -> String {
    URL_SAFE.encode(data).trim_end_matches('=').to_owned()
}

/// `base64` 解码失败（`binascii.Error`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base64Error(pub String);

impl std::fmt::Display for Base64Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Base64Error {}

fn b64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// `base64.b64decode(data)`（非严格模式，CPython 3.14 `binascii.a2b_base64` 规则）：
/// 忽略字母表外字符；`=` 只在一组已有至少两个数据字符时计为填充，填充后仍可继续读数据；
/// 结束时一组未满且填充不足时报错。
pub fn b64decode_lenient(data: &[u8]) -> Result<Vec<u8>, Base64Error> {
    let mut out = Vec::with_capacity(data.len() / 4 * 3);
    let mut quad_pos = 0u8;
    let mut left = 0u8;
    let mut pads = 0u8;
    let mut data_chars = 0usize;
    for &byte in data {
        if byte == b'=' {
            if quad_pos >= 2 {
                pads = pads.saturating_add(1);
            }
            continue;
        }
        let Some(v) = b64_value(byte) else {
            continue;
        };
        pads = 0;
        data_chars += 1;
        match quad_pos {
            0 => {
                quad_pos = 1;
                left = v;
            }
            1 => {
                quad_pos = 2;
                out.push((left << 2) | (v >> 4));
                left = v & 0x0f;
            }
            2 => {
                quad_pos = 3;
                out.push((left << 4) | (v >> 2));
                left = v & 0x03;
            }
            _ => {
                quad_pos = 0;
                out.push((left << 6) | v);
                left = 0;
            }
        }
    }
    if quad_pos == 0 || u16::from(quad_pos) + u16::from(pads) >= 4 {
        return Ok(out);
    }
    if quad_pos == 1 {
        return Err(Base64Error(format!(
            "Invalid base64-encoded string: number of data characters ({data_chars}) cannot be 1 more than a multiple of 4"
        )));
    }
    Err(Base64Error("Incorrect padding".to_owned()))
}

/// `base64.urlsafe_b64decode(data)`：先把 `-`、`_` 换成 `+`、`/` 再按非严格模式解码。
pub fn urlsafe_b64decode(data: &[u8]) -> Result<Vec<u8>, Base64Error> {
    let translated: Vec<u8> = data
        .iter()
        .map(|&b| match b {
            b'-' => b'+',
            b'_' => b'/',
            other => other,
        })
        .collect();
    b64decode_lenient(&translated)
}

/// `base64.b64decode(data, validate=True)`：先要求全为字母表字符且末尾至多两个 `=`
/// （`re.fullmatch(b"[A-Za-z0-9+/]*={0,2}")`），再按非严格规则解码（填充不足仍报错）。
pub fn b64decode_strict(data: &str) -> Result<Vec<u8>, Base64Error> {
    let body = data.trim_end_matches('=');
    if data.len() - body.len() > 2 || !body.bytes().all(|b| b64_value(b).is_some()) {
        return Err(Base64Error("Non-base64 digit found".to_owned()));
    }
    b64decode_lenient(data.as_bytes())
}

/// Python `int(str(value))`：去首尾空白、可带符号、数字间允许单个下划线。
#[must_use]
pub fn py_int(text: &str) -> Option<i64> {
    let s = strip(text);
    let (negative, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
    {
        return None;
    }
    let cleaned: String = digits.chars().filter(|&c| c != '_').collect();
    if !cleaned.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let magnitude: i64 = cleaned.parse().ok()?;
    Some(if negative { -magnitude } else { magnitude })
}

/// `int(str(code)) == 0` 失败时回退到 `str(code).strip().lower() in {...}` 的状态码判定。
#[must_use]
pub fn code_is_zero(code: &Value) -> bool {
    match py_int(&py_str(code)) {
        Some(n) => n == 0,
        None => matches!(
            strip(&py_str(code)).to_lowercase().as_str(),
            "0" | "ok" | "success" | "succeed"
        ),
    }
}

/// Python `value == n`（`True == 1`、`0.0 == 0` 均成立）。
#[must_use]
pub fn eq_int(value: Option<&Value>, n: i64) -> bool {
    match value {
        Some(Value::Bool(b)) => i64::from(*b) == n,
        Some(Value::Number(num)) => num.as_i64().map_or_else(
            || {
                #[allow(clippy::cast_precision_loss)]
                let target = n as f64;
                num.as_f64() == Some(target)
            },
            |i| i == n,
        ),
        _ => false,
    }
}

/// Python 类型名（用于复现 `AttributeError` 等消息）。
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

/// `obj.get(key)` 的 Python 语义：非字典时抛 `AttributeError`。
pub fn dict_get<'a>(value: &'a Value, key: &str) -> Result<Option<&'a Value>, String> {
    match value {
        Value::Object(map) => Ok(map.get(key)),
        other => Err(format!(
            "'{}' object has no attribute 'get'",
            type_name(other)
        )),
    }
}

/// `(value or {})`：假值视为空字典，字典原样返回，其他真值在后续 `.get` 时抛 `AttributeError`。
pub fn or_dict(value: Option<&Value>) -> Result<Option<&JsonMap>, String> {
    match value {
        None => Ok(None),
        Some(v) if !truthy(v) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(other) => Err(format!(
            "'{}' object has no attribute 'get'",
            type_name(other)
        )),
    }
}

/// `(value or {}).get(key)`。
pub fn or_dict_get<'a>(value: Option<&'a Value>, key: &str) -> Result<Option<&'a Value>, String> {
    Ok(or_dict(value)?.and_then(|m| m.get(key)))
}

/// `(value or '').strip()`：非字符串真值抛 `AttributeError`。
pub fn or_str_strip(value: Option<&Value>) -> Result<String, String> {
    match value {
        None => Ok(String::new()),
        Some(v) if !truthy(v) => Ok(String::new()),
        Some(Value::String(s)) => Ok(strip(s).to_owned()),
        Some(other) => Err(format!(
            "'{}' object has no attribute 'strip'",
            type_name(other)
        )),
    }
}

/// Python `a or b or c`：返回第一个真值，全为假值时返回最后一个（缺失视为 `None`）。
#[must_use]
pub fn or_chain(values: &[Option<&Value>]) -> Value {
    for value in values {
        if let Some(v) = value.filter(|v| truthy(v)) {
            return v.clone();
        }
    }
    values
        .last()
        .copied()
        .flatten()
        .cloned()
        .unwrap_or(Value::Null)
}

/// 取字符串值（非字符串为 `None`）。
#[must_use]
pub fn as_opt_string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// 配置项：真值时取 `str(value)`。
#[must_use]
pub fn config_str(config: &JsonMap, key: &str) -> Option<String> {
    config.get(key).filter(|v| truthy(v)).map(py_str)
}

/// Python `round(value, ndigits)` 后的浮点值：按精确二进制值四舍六入五成双。
#[must_use]
pub fn py_round(value: f64, ndigits: usize) -> f64 {
    format!("{value:.ndigits$}").parse().unwrap_or(value)
}

/// `app.foundation.size.format_compact_size(size)`（精度 2）。
#[must_use]
pub fn format_compact_size(size: &Value) -> String {
    if size.is_null() {
        return String::new();
    }
    let raw = py_str(size);
    let normalized = remove_size_units(&raw);
    let digits_only = normalized.replace('.', "");
    if !digits_only.is_empty() && digits_only.chars().all(|c| c.is_ascii_digit()) {
        let Ok(number) = normalized.parse::<f64>() else {
            return String::new();
        };
        let thresholds: [(f64, &str); 4] = [
            (1023.0, "K"),
            (1_048_575.0, "M"),
            (1_073_741_823.0, "G"),
            (1_099_511_627_775.0, "T"),
        ];
        let position = thresholds.iter().take_while(|(t, _)| *t < number).count();
        let Some(index) = position.checked_sub(1) else {
            return format!("{}B", pyjson::float_repr(number));
        };
        let (threshold, unit) = thresholds[index];
        return format!(
            "{}{unit}",
            pyjson::float_repr(py_round(number / (threshold + 1.0), 2))
        );
    }
    if normalized
        .chars()
        .any(|c| matches!(c.to_ascii_uppercase(), 'K' | 'M' | 'G' | 'T' | 'P'))
    {
        return normalized;
    }
    format!("{normalized}B")
}

/// `re.sub(r"\s|B|iB", "", s, count=2)`。
fn remove_size_units(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut removed = 0;
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if removed < 2 {
            if is_py_space(c) || c == 'B' {
                removed += 1;
                rest = &rest[c.len_utf8()..];
                continue;
            }
            if rest.starts_with("iB") {
                removed += 1;
                rest = &rest[2..];
                continue;
            }
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// `bytes.decode("utf-8", errors="replace")`。
#[must_use]
pub fn decode_replace(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// 读取对象字段：`obj.get(key)`，缺失与非对象返回 `None`。
#[must_use]
pub fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object().and_then(|m| m.get(key))
}

/// `(obj.get(key) or {})` 的对象视图；非真值或非对象时为 `None`。
#[must_use]
pub fn get_obj<'a>(value: &'a Value, key: &str) -> Option<&'a JsonMap> {
    get(value, key)
        .filter(|v| truthy(v))
        .and_then(Value::as_object)
}

/// 字段为非空字符串时返回其内容（`obj.get(key) or ...` 中字符串分支）。
#[must_use]
pub fn get_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    get(value, key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Python `a or b` 的取值链：返回第一个真值字段。
#[must_use]
pub fn first_truthy<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|k| get(value, k))
        .find(|v| truthy(v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lenient_base64_matches_cpython_314() {
        let ok = |s: &str| b64decode_lenient(s.as_bytes()).ok();
        assert_eq!(ok("QUJD").as_deref(), Some(&b"ABC"[..]));
        assert_eq!(ok("QUI=").as_deref(), Some(&b"AB"[..]));
        assert_eq!(ok("QUI==").as_deref(), Some(&b"AB"[..]));
        assert_eq!(ok("QUI"), None);
        assert_eq!(ok("QQ="), None);
        assert_eq!(ok("QQ==QQ==").as_deref(), Some(&b"A\x04\x10"[..]));
        assert_eq!(ok("QUI=Q").as_deref(), Some(&b"AB\x10"[..]));
        assert_eq!(ok("QUI=QUJD"), None);
        assert_eq!(ok("=QUJD").as_deref(), Some(&b"ABC"[..]));
        assert_eq!(ok("Q=UJD").as_deref(), Some(&b"ABC"[..]));
        assert_eq!(ok("@@@@").as_deref(), Some(&b""[..]));
        assert_eq!(ok("QUJDRA==QUJD"), None);
        assert_eq!(ok("QQ===").as_deref(), Some(&b"A"[..]));
        assert!(b64decode_lenient(b"QUJDR").unwrap_err().0.contains("(5)"));
    }

    #[test]
    fn compact_size_matches_python() {
        assert_eq!(format_compact_size(&json!(23_622_320_128.0)), "22.0G");
        assert_eq!(format_compact_size(&json!(1023)), "1023.0B");
        assert_eq!(format_compact_size(&json!(524_288.5)), "512.0K");
        assert_eq!(format_compact_size(&json!("1.5 GB")), "1.5G");
        assert_eq!(format_compact_size(&json!("abc")), "abcB");
        assert_eq!(format_compact_size(&json!(1536)), "1.5K");
    }

    #[test]
    fn splitlines_and_quote() {
        assert_eq!(
            splitlines("a\r\nb\rc\n\nd\u{2028}e\n"),
            vec!["a", "b", "c", "", "d", "e"]
        );
        assert_eq!(quote("a b/中?&=", ""), "a%20b%2F%E4%B8%AD%3F%26%3D");
        assert_eq!(quote_plus("a b~*"), "a+b~%2A");
        assert_eq!(
            py_repr(&json!({"errcode": 1, "errmsg": "it's"})),
            "{'errcode': 1, 'errmsg': \"it's\"}"
        );
        assert_eq!(py_int(" 0 "), Some(0));
        assert_eq!(py_int("1_0"), Some(10));
        assert_eq!(py_int("0.0"), None);
    }
}
