//! Python `json.loads` / `json.dumps` 在协议所需范围内的逐字节移植。
//!
//! 解析器按 `CPython` `_json.c` 的扫描器实现：接受 `NaN`、`Infinity`、`-Infinity`，重复键以最后一个
//! 为准（保留首次出现的位置），`\u` 转义可以产生单独的代理项；错误文本与位置（按码点计）与
//! `json.JSONDecodeError` 相同，如 `Expecting value: line 1 column 8 (char 7)`。

use std::fmt::Write as _;

use mp_core::pyjson::{float_json, write_code_points};

use crate::pystr::PyStr;

/// 反斜杠。
const BACKSLASH: char = '\\';

/// Python 整数：`i64` 范围内直接保存，超出时保存十进制文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PyInt {
    /// `i64` 范围内。
    Small(i64),
    /// 超出 `i64` 的十进制文本（带符号）。
    Big(String),
}

impl PyInt {
    /// 饱和转换为 `i64`。
    #[must_use]
    pub fn saturating_i64(&self) -> i64 {
        match self {
            Self::Small(v) => *v,
            Self::Big(text) => {
                if text.starts_with('-') {
                    i64::MIN
                } else {
                    i64::MAX
                }
            }
        }
    }
}

/// JSON 解析得到的 Python 值。
#[derive(Debug, Clone, PartialEq)]
pub enum PyValue {
    /// `None`。
    None,
    /// `bool`。
    Bool(bool),
    /// `int`。
    Int(PyInt),
    /// `float`。
    Float(f64),
    /// `str`。
    Str(PyStr),
    /// `list`。
    List(Vec<PyValue>),
    /// `dict`（保持插入顺序）。
    Dict(Vec<(PyStr, PyValue)>),
}

impl PyValue {
    /// Python 类型名（`type(x).__name__`）。
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::None => "NoneType",
            Self::Bool(_) => "bool",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Str(_) => "str",
            Self::List(_) => "list",
            Self::Dict(_) => "dict",
        }
    }

    /// 字典取值（Python `dict.get`）。
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Dict(items) => items.iter().find(|(k, _)| k.eq_str(key)).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Python 真值。
    #[must_use]
    pub fn truthy(&self) -> bool {
        match self {
            Self::None => false,
            Self::Bool(b) => *b,
            Self::Int(PyInt::Small(v)) => *v != 0,
            Self::Int(PyInt::Big(_)) => true,
            Self::Float(f) => *f != 0.0,
            Self::Str(s) => !s.is_empty(),
            Self::List(items) => !items.is_empty(),
            Self::Dict(items) => !items.is_empty(),
        }
    }

    /// Python `str(x)`，仅用于错误文本（容器按 `repr` 近似输出）。
    #[must_use]
    pub fn py_str(&self) -> PyStr {
        match self {
            Self::Str(s) => s.clone(),
            other => PyStr::from_text(&other.py_repr()),
        }
    }

    /// Python `repr(x)` 的近似（字符串按单引号、代理项写成转义）。
    #[must_use]
    pub fn py_repr(&self) -> String {
        match self {
            Self::None => "None".into(),
            Self::Bool(true) => "True".into(),
            Self::Bool(false) => "False".into(),
            Self::Int(PyInt::Small(v)) => v.to_string(),
            Self::Int(PyInt::Big(text)) => text.clone(),
            Self::Float(f) => py_float_str(*f),
            Self::Str(s) => {
                let mut out = String::from("'");
                for cp in &s.0 {
                    match char::from_u32(*cp) {
                        Some('\'') => out.push_str("\\'"),
                        Some('\\') => out.push_str("\\\\"),
                        Some(ch) if !ch.is_control() => out.push(ch),
                        _ => {
                            let _ = write!(out, "{BACKSLASH}x{cp:02x}");
                        }
                    }
                }
                out.push('\'');
                out
            }
            Self::List(items) => {
                let parts: Vec<String> = items.iter().map(Self::py_repr).collect();
                format!("[{}]", parts.join(", "))
            }
            Self::Dict(items) => {
                let parts: Vec<String> = items
                    .iter()
                    .map(|(k, v)| format!("{}: {}", Self::Str(k.clone()).py_repr(), v.py_repr()))
                    .collect();
                format!("{{{}}}", parts.join(", "))
            }
        }
    }
}

/// Python `str(float)`：`inf`、`-inf`、`nan`，其余同 `repr`。
#[must_use]
pub fn py_float_str(value: f64) -> String {
    if value.is_nan() {
        "nan".into()
    } else if value.is_infinite() {
        if value > 0.0 {
            "inf".into()
        } else {
            "-inf".into()
        }
    } else {
        mp_core::pyjson::float_repr(value)
    }
}

/// Python `int` 字符串转换的位数上限（`sys.get_int_max_str_digits()` 默认值）。
const INT_MAX_STR_DIGITS: usize = 4300;
/// 嵌套深度上限（CPython 由递归保护报 `RecursionError`）。
const MAX_DEPTH: usize = 2000;

/// 解析错误（完整的 Python 异常文本）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError(pub String);

struct Scanner<'a> {
    s: &'a [u32],
}

enum ScanError {
    /// `StopIteration(idx)`：由外层转换为 `Expecting value`。
    Stop(usize),
    /// 带位置的 `JSONDecodeError`。
    Msg(&'static str, usize),
    /// 其他异常文本。
    Other(String),
}

fn is_ws(c: u32) -> bool {
    matches!(c, 0x20 | 0x09 | 0x0a | 0x0d)
}

fn is_digit(c: u32) -> bool {
    (0x30..=0x39).contains(&c)
}

impl Scanner<'_> {
    fn at(&self, idx: usize) -> u32 {
        self.s.get(idx).copied().unwrap_or(0)
    }

    fn matches(&self, idx: usize, text: &str) -> bool {
        text.chars()
            .enumerate()
            .all(|(i, ch)| self.s.get(idx + i).copied() == Some(u32::from(ch)))
    }

    fn skip_ws(&self, mut idx: usize) -> usize {
        while idx < self.s.len() && is_ws(self.s[idx]) {
            idx += 1;
        }
        idx
    }

    fn scan_once(&self, idx: usize, depth: usize) -> Result<(PyValue, usize), ScanError> {
        let len = self.s.len();
        if idx >= len {
            return Err(ScanError::Stop(idx));
        }
        match char::from_u32(self.s[idx]) {
            Some('"') => {
                let (s, end) = self.scanstring(idx + 1)?;
                return Ok((PyValue::Str(s), end));
            }
            Some('{') => return Self::with_depth(depth, || self.parse_object(idx + 1, depth + 1)),
            Some('[') => return Self::with_depth(depth, || self.parse_array(idx + 1, depth + 1)),
            Some('n') if idx + 3 < len && self.matches(idx + 1, "ull") => {
                return Ok((PyValue::None, idx + 4));
            }
            Some('t') if idx + 3 < len && self.matches(idx + 1, "rue") => {
                return Ok((PyValue::Bool(true), idx + 4));
            }
            Some('f') if idx + 4 < len && self.matches(idx + 1, "alse") => {
                return Ok((PyValue::Bool(false), idx + 5));
            }
            Some('N') if idx + 2 < len && self.matches(idx + 1, "aN") => {
                return Ok((PyValue::Float(f64::NAN), idx + 3));
            }
            Some('I') if idx + 7 < len && self.matches(idx + 1, "nfinity") => {
                return Ok((PyValue::Float(f64::INFINITY), idx + 8));
            }
            Some('-') if idx + 8 < len && self.matches(idx + 1, "Infinity") => {
                return Ok((PyValue::Float(f64::NEG_INFINITY), idx + 9));
            }
            _ => {}
        }
        self.match_number(idx)
    }

    fn with_depth(
        depth: usize,
        f: impl FnOnce() -> Result<(PyValue, usize), ScanError>,
    ) -> Result<(PyValue, usize), ScanError> {
        if depth >= MAX_DEPTH {
            return Err(ScanError::Other(
                "maximum recursion depth exceeded while decoding a JSON object from a unicode string".into(),
            ));
        }
        f()
    }

    fn match_number(&self, start: usize) -> Result<(PyValue, usize), ScanError> {
        let len = self.s.len();
        let end_idx = len - 1;
        let mut idx = start;
        if self.at(idx) == u32::from('-') {
            idx += 1;
            if idx > end_idx {
                return Err(ScanError::Stop(start));
            }
        }
        let c = self.at(idx);
        if (0x31..=0x39).contains(&c) {
            idx += 1;
            while idx <= end_idx && is_digit(self.s[idx]) {
                idx += 1;
            }
        } else if c == u32::from('0') {
            idx += 1;
        } else {
            return Err(ScanError::Stop(start));
        }
        let mut is_float = false;
        if idx < end_idx && self.s[idx] == u32::from('.') && is_digit(self.s[idx + 1]) {
            is_float = true;
            idx += 2;
            while idx <= end_idx && is_digit(self.s[idx]) {
                idx += 1;
            }
        }
        if idx < end_idx && (self.s[idx] == u32::from('e') || self.s[idx] == u32::from('E')) {
            let e_start = idx;
            idx += 1;
            if idx < end_idx && (self.s[idx] == u32::from('-') || self.s[idx] == u32::from('+')) {
                idx += 1;
            }
            while idx <= end_idx && is_digit(self.s[idx]) {
                idx += 1;
            }
            if is_digit(self.s[idx - 1]) {
                is_float = true;
            } else {
                idx = e_start;
            }
        }
        let text: String = self.s[start..idx]
            .iter()
            .filter_map(|c| char::from_u32(*c))
            .collect();
        if is_float {
            let value: f64 = text.parse().unwrap_or(f64::NAN);
            return Ok((PyValue::Float(value), idx));
        }
        let digits = text.trim_start_matches('-').len();
        if digits > INT_MAX_STR_DIGITS {
            return Err(ScanError::Other(format!(
                "Exceeds the limit ({INT_MAX_STR_DIGITS} digits) for integer string conversion: value has {digits} digits; use sys.set_int_max_str_digits() to increase the limit"
            )));
        }
        let value = text
            .parse::<i64>()
            .map_or_else(|_| PyInt::Big(text.clone()), PyInt::Small);
        Ok((PyValue::Int(value), idx))
    }

    fn hex4(&self, from: usize) -> Option<u32> {
        let mut value = 0u32;
        for i in from..from + 4 {
            let digit = char::from_u32(self.at(i))?.to_digit(16)?;
            value = (value << 4) | digit;
        }
        Some(value)
    }

    fn scanstring(&self, start: usize) -> Result<(PyStr, usize), ScanError> {
        let len = self.s.len();
        let begin = start - 1;
        let mut end = start;
        let mut out = Vec::new();
        loop {
            let mut next = end;
            let mut c = 0;
            while next < len {
                c = self.s[next];
                if c == u32::from('"') || c == u32::from('\\') {
                    break;
                } else if c <= 0x1f {
                    return Err(ScanError::Msg("Invalid control character at", next));
                }
                next += 1;
            }
            if next >= len || !(c == u32::from('"') || c == u32::from('\\')) {
                return Err(ScanError::Msg("Unterminated string starting at", begin));
            }
            out.extend_from_slice(&self.s[end..next]);
            next += 1;
            if c == u32::from('"') {
                end = next;
                break;
            }
            if next == len {
                return Err(ScanError::Msg("Unterminated string starting at", begin));
            }
            let esc = self.s[next];
            if esc == u32::from('u') {
                next += 1;
                end = next + 4;
                if end >= len {
                    return Err(ScanError::Msg("Invalid \\uXXXX escape", next - 1));
                }
                let Some(mut value) = self.hex4(next) else {
                    return Err(ScanError::Msg("Invalid \\uXXXX escape", end - 5));
                };
                next = end;
                if (0xd800..=0xdbff).contains(&value)
                    && end + 6 < len
                    && self.s[next] == u32::from('\\')
                    && self.s[next + 1] == u32::from('u')
                {
                    end += 6;
                    let Some(low) = self.hex4(next + 2) else {
                        return Err(ScanError::Msg("Invalid \\uXXXX escape", end - 5));
                    };
                    if (0xdc00..=0xdfff).contains(&low) {
                        value = 0x10000 + ((value - 0xd800) << 10) + (low - 0xdc00);
                    } else {
                        end -= 6;
                    }
                }
                out.push(value);
            } else {
                end = next + 1;
                let decoded = match char::from_u32(esc) {
                    Some('"') => '"',
                    Some('\\') => '\\',
                    Some('/') => '/',
                    Some('b') => '\u{8}',
                    Some('f') => '\u{c}',
                    Some('n') => '\n',
                    Some('r') => '\r',
                    Some('t') => '\t',
                    _ => return Err(ScanError::Msg("Invalid \\escape", end - 2)),
                };
                out.push(u32::from(decoded));
            }
        }
        Ok((PyStr(out), end))
    }

    fn parse_object(&self, start: usize, depth: usize) -> Result<(PyValue, usize), ScanError> {
        let len = self.s.len();
        let mut items: Vec<(PyStr, PyValue)> = Vec::new();
        let mut idx = self.skip_ws(start);
        if idx >= len || self.s[idx] != u32::from('}') {
            loop {
                if idx >= len || self.s[idx] != u32::from('"') {
                    return Err(ScanError::Msg(
                        "Expecting property name enclosed in double quotes",
                        idx,
                    ));
                }
                let (key, next) = self.scanstring(idx + 1)?;
                idx = self.skip_ws(next);
                if idx >= len || self.s[idx] != u32::from(':') {
                    return Err(ScanError::Msg("Expecting ':' delimiter", idx));
                }
                idx = self.skip_ws(idx + 1);
                let (value, next) = self.scan_once(idx, depth)?;
                match items.iter_mut().find(|(k, _)| *k == key) {
                    Some(slot) => slot.1 = value,
                    None => items.push((key, value)),
                }
                idx = self.skip_ws(next);
                if idx < len && self.s[idx] == u32::from('}') {
                    break;
                }
                if idx >= len || self.s[idx] != u32::from(',') {
                    return Err(ScanError::Msg("Expecting ',' delimiter", idx));
                }
                let comma = idx;
                idx = self.skip_ws(idx + 1);
                if idx < len && self.s[idx] == u32::from('}') {
                    return Err(ScanError::Msg(
                        "Illegal trailing comma before end of object",
                        comma,
                    ));
                }
            }
        }
        Ok((PyValue::Dict(items), idx + 1))
    }

    fn parse_array(&self, start: usize, depth: usize) -> Result<(PyValue, usize), ScanError> {
        let len = self.s.len();
        let mut items = Vec::new();
        let mut idx = self.skip_ws(start);
        if idx >= len || self.s[idx] != u32::from(']') {
            loop {
                let (value, next) = self.scan_once(idx, depth)?;
                items.push(value);
                idx = self.skip_ws(next);
                if idx < len && self.s[idx] == u32::from(']') {
                    break;
                }
                if idx >= len || self.s[idx] != u32::from(',') {
                    return Err(ScanError::Msg("Expecting ',' delimiter", idx));
                }
                let comma = idx;
                idx = self.skip_ws(idx + 1);
                if idx < len && self.s[idx] == u32::from(']') {
                    return Err(ScanError::Msg(
                        "Illegal trailing comma before end of array",
                        comma,
                    ));
                }
            }
        }
        Ok((PyValue::List(items), idx + 1))
    }
}

fn decode_error(doc: &[u32], msg: &str, pos: usize) -> DecodeError {
    let newline = u32::from('\n');
    let lineno = doc[..pos.min(doc.len())]
        .iter()
        .filter(|c| **c == newline)
        .count()
        + 1;
    let colno = match doc[..pos.min(doc.len())]
        .iter()
        .rposition(|c| *c == newline)
    {
        Some(i) => pos - i,
        None => pos + 1,
    };
    DecodeError(format!("{msg}: line {lineno} column {colno} (char {pos})"))
}

/// Python `json.loads(text)`。
///
/// # Errors
///
/// 返回 `str(exception)`：`JSONDecodeError` 带行列与位置。
pub fn loads(doc: &[u32]) -> Result<PyValue, DecodeError> {
    if doc.first() == Some(&0xfeff) {
        return Err(decode_error(
            doc,
            "Unexpected UTF-8 BOM (decode using utf-8-sig)",
            0,
        ));
    }
    let scanner = Scanner { s: doc };
    let start = scanner.skip_ws(0);
    let (value, end) = match scanner.scan_once(start, 0) {
        Ok(found) => found,
        Err(ScanError::Stop(pos)) => return Err(decode_error(doc, "Expecting value", pos)),
        Err(ScanError::Msg(msg, pos)) => return Err(decode_error(doc, msg, pos)),
        Err(ScanError::Other(text)) => return Err(DecodeError(text)),
    };
    let end = scanner.skip_ws(end);
    if end != doc.len() {
        return Err(decode_error(doc, "Extra data", end));
    }
    Ok(value)
}

/// Python `json.dumps(value)`（默认参数）。
#[must_use]
pub fn dumps(value: &PyValue) -> String {
    let mut out = String::new();
    write(&mut out, value);
    out
}

fn write(out: &mut String, value: &PyValue) {
    match value {
        PyValue::None => out.push_str("null"),
        PyValue::Bool(true) => out.push_str("true"),
        PyValue::Bool(false) => out.push_str("false"),
        PyValue::Int(PyInt::Small(v)) => out.push_str(&v.to_string()),
        PyValue::Int(PyInt::Big(text)) => out.push_str(text),
        PyValue::Float(f) => out.push_str(&float_json(*f)),
        PyValue::Str(s) => write_code_points(out, s.0.iter().copied(), true),
        PyValue::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write(out, item);
            }
            out.push(']');
        }
        PyValue::Dict(items) => {
            out.push('{');
            for (i, (key, item)) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_code_points(out, key.0.iter().copied(), true);
                out.push_str(": ");
                write(out, item);
            }
            out.push('}');
        }
    }
}

/// 构造字典的便捷函数。
#[must_use]
pub fn dict(items: Vec<(&str, PyValue)>) -> PyValue {
    PyValue::Dict(
        items
            .into_iter()
            .map(|(k, v)| (PyStr::from_text(k), v))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<PyValue, String> {
        loads(&PyStr::from_text(text).0).map_err(|e| e.0)
    }

    #[test]
    fn error_messages_match_python() {
        assert_eq!(
            parse("{\"op\": }").unwrap_err(),
            "Expecting value: line 1 column 8 (char 7)"
        );
        assert_eq!(
            parse("").unwrap_err(),
            "Expecting value: line 1 column 1 (char 0)"
        );
        assert_eq!(
            parse("{\"a\" 1}").unwrap_err(),
            "Expecting ':' delimiter: line 1 column 6 (char 5)"
        );
        assert_eq!(
            parse("{\"a\": 1 \"b\"}").unwrap_err(),
            "Expecting ',' delimiter: line 1 column 9 (char 8)"
        );
        assert_eq!(
            parse("{\"a\": 1,}").unwrap_err(),
            "Illegal trailing comma before end of object: line 1 column 8 (char 7)"
        );
        assert_eq!(
            parse("[1,]").unwrap_err(),
            "Illegal trailing comma before end of array: line 1 column 3 (char 2)"
        );
        assert_eq!(
            parse("{} x").unwrap_err(),
            "Extra data: line 1 column 4 (char 3)"
        );
        assert_eq!(
            parse("{'a': 1}").unwrap_err(),
            "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)"
        );
        assert_eq!(
            parse("\"a\\x\"").unwrap_err(),
            "Invalid \\escape: line 1 column 3 (char 2)"
        );
        assert_eq!(
            parse("\"abc").unwrap_err(),
            "Unterminated string starting at: line 1 column 1 (char 0)"
        );
    }

    #[test]
    fn values_and_dumps() {
        let value =
            parse("{\"a\": [1, 2.50, -0, 1e2, NaN, -Infinity, true, null], \"a\": \"x\"}").unwrap();
        assert_eq!(dumps(&value), "{\"a\": \"x\"}");
        let value = parse("[1, 2.50, -0, 1e2, 12345678901234567890123]").unwrap();
        assert_eq!(dumps(&value), "[1, 2.5, 0, 100.0, 12345678901234567890123]");
        let escaped = format!("[\"{}udc80{}ud83d{}ude00\"]", '\\', '\\', '\\');
        let value = parse(&escaped).unwrap();
        assert_eq!(
            value,
            PyValue::List(vec![PyValue::Str(PyStr(vec![0xdc80, 0x1f600]))])
        );
        assert_eq!(
            dumps(&value),
            format!("[\"{}udc80{}ud83d{}ude00\"]", '\\', '\\', '\\')
        );
    }
}
