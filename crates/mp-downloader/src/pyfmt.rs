//! Python 语义的小工具：JSON 值的 `str()`/`repr()`/真值、`round()`、浮点 `divmod`，以及宿主的
//! `format_compact_size`、`format_duration`（`app/foundation/size.py`、`temporal.py`）。
//!
//! qBittorrent 返回的 JSON 在 Python 侧是原生 `dict`/`list`/`int`/`float`/`str`，封装层对它们做
//! `str(x)`、`x or 0`、`if x:` 等操作；这里按同样的规则处理 [`serde_json::Value`]。

use mp_config::{float_repr, str_repr};
use serde_json::Value;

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

/// 数值（含 `bool`）转为 `f64`；其他类型返回 `None`。
#[must_use]
pub fn as_number(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// Python `x or 0` 后按数值使用：假值视为 0，非数值返回 `None`。
#[must_use]
pub fn or_zero(value: Option<&Value>) -> Option<f64> {
    match value {
        None => Some(0.0),
        Some(v) if !truthy(v) => Some(0.0),
        Some(v) => as_number(v),
    }
}

/// Python `round(x, ndigits)`（`ndigits >= 0`）：按精确十进制值四舍六入五成双。
#[must_use]
pub fn py_round(x: f64, ndigits: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    // 双精度的精确十进制展开最多 1074 位小数，按足够长的位数格式化即为精确值。
    let exact = format!("{:.1100}", x.abs());
    let (int_part, frac_part) = exact.split_once('.').unwrap_or((&exact, ""));
    let keep = &frac_part[..ndigits.min(frac_part.len())];
    let rest = &frac_part[ndigits.min(frac_part.len())..];
    let mut digits: Vec<u8> = int_part
        .bytes()
        .chain(keep.bytes())
        .map(|b| b - b'0')
        .collect();
    let first = rest.bytes().next().map_or(0, |b| b - b'0');
    let tail_nonzero = rest.bytes().skip(1).any(|b| b != b'0');
    let round_up =
        first > 5 || (first == 5 && (tail_nonzero || digits.last().is_some_and(|d| d % 2 == 1)));
    if round_up {
        let mut i = digits.len();
        loop {
            if i == 0 {
                digits.insert(0, 1);
                break;
            }
            i -= 1;
            if digits[i] == 9 {
                digits[i] = 0;
            } else {
                digits[i] += 1;
                break;
            }
        }
    }
    let split = digits.len() - keep.len();
    let text: String = digits[..split]
        .iter()
        .map(|d| char::from(b'0' + d))
        .chain(std::iter::once('.'))
        .chain(digits[split..].iter().map(|d| char::from(b'0' + d)))
        .collect();
    let value: f64 = text.trim_end_matches('.').parse().unwrap_or(0.0);
    if x.is_sign_negative() { -value } else { value }
}

/// Python 浮点 `divmod(vx, wx)`（`Objects/floatobject.c` 的 `_float_div_mod`）。
#[must_use]
pub fn float_divmod(vx: f64, wx: f64) -> (f64, f64) {
    let mut modulo = vx % wx;
    let mut div = (vx - modulo) / wx;
    if modulo == 0.0 {
        modulo = 0.0_f64.copysign(wx);
    } else if (wx < 0.0) != (modulo < 0.0) {
        modulo += wx;
        div -= 1.0;
    }
    let floordiv = if div == 0.0 {
        0.0_f64.copysign(vx / wx)
    } else {
        let mut floordiv = div.floor();
        if div - floordiv > 0.5 {
            floordiv += 1.0;
        }
        floordiv
    };
    (floordiv, modulo)
}

/// 宿主 `format_duration`：把秒数格式化为「N时N分N秒」。
#[must_use]
pub fn format_duration(seconds: f64) -> String {
    let (hours, remainder) = float_divmod(seconds, 3600.0);
    let (minutes, seconds) = float_divmod(remainder, 60.0);
    #[allow(clippy::cast_possible_truncation)]
    let as_int = |v: f64| v.trunc() as i64;
    let mut result = format!("{}秒", as_int(seconds));
    if minutes != 0.0 {
        result = format!("{}分{result}", as_int(minutes));
    }
    if hours != 0.0 {
        result = format!("{}时{result}", as_int(hours));
    }
    result
}

/// 宿主 `format_compact_size` 的输入：`None`、数值或文本。
#[derive(Debug, Clone, PartialEq)]
pub enum SizeInput {
    /// `None`
    Null,
    /// 整数
    Int(i64),
    /// 浮点数
    Float(f64),
    /// 文本
    Text(String),
}

impl SizeInput {
    /// 由 JSON 值构造（布尔按 Python `str(True)` 处理为文本）。
    #[must_use]
    pub fn from_value(value: Option<&Value>) -> Self {
        match value {
            None | Some(Value::Null) => Self::Null,
            Some(Value::Number(n)) => n
                .as_i64()
                .map_or_else(|| Self::Float(n.as_f64().unwrap_or(0.0)), Self::Int),
            Some(other) => Self::Text(py_str(other)),
        }
    }

    fn py_str(&self) -> String {
        match self {
            Self::Null => "None".to_owned(),
            Self::Int(i) => i.to_string(),
            Self::Float(f) => float_repr(*f),
            Self::Text(s) => s.clone(),
        }
    }
}

const COMPACT_THRESHOLDS: [(f64, &str); 4] = [
    (1023.0, "K"),
    (1_048_575.0, "M"),
    (1_073_741_823.0, "G"),
    (1_099_511_627_775.0, "T"),
];

/// 宿主 `format_compact_size(size, precision=2)`：字节数格式化为 `1.5M` 这样的紧凑文本。
///
/// 照搬历史实现的怪异之处：`re.sub(r"\s|B|iB", "", str(size), count=re.IGNORECASE)` 实际是区分大小写、
/// 最多替换两处。
#[must_use]
pub fn format_compact_size(size: &SizeInput) -> String {
    if *size == SizeInput::Null {
        return String::new();
    }
    let normalized = strip_units(&size.py_str());
    let without_dots: String = normalized.chars().filter(|c| *c != '.').collect();
    if !without_dots.is_empty() && without_dots.chars().all(|c| c.is_ascii_digit()) {
        let Some(numeric) = mp_config::parse_py_float(&normalized) else {
            return String::new();
        };
        // bisect_left(thresholds, numeric) - 1
        let position = COMPACT_THRESHOLDS
            .iter()
            .take_while(|(t, _)| *t < numeric)
            .count();
        if position == 0 {
            return format!("{}B", float_repr(numeric));
        }
        let (threshold, unit) = COMPACT_THRESHOLDS[position - 1];
        return format!(
            "{}{unit}",
            float_repr(py_round(numeric / (threshold + 1.0), 2))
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

/// `re.sub(r"\s|B|iB", "", text, count=2)`。
fn strip_units(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut removed = 0;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if removed < 2 {
            if c.is_whitespace() || c == 'B' {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_half_even_on_exact_value() {
        assert!((py_round(0.125, 2) - 0.12).abs() < f64::EPSILON);
        assert!((py_round(0.375, 2) - 0.38).abs() < f64::EPSILON);
        assert!((py_round(2.675, 2) - 2.67).abs() < f64::EPSILON);
        assert!((py_round(1.256, 2) - 1.26).abs() < f64::EPSILON);
        assert!((py_round(9.999, 2) - 10.0).abs() < f64::EPSILON);
        assert!((py_round(-1.005, 2) + 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn divmod_matches_python() {
        assert_eq!(float_divmod(4521.999, 3600.0), (1.0, 921.998_999_999_999_8));
        assert_eq!(float_divmod(-5.0, 3600.0), (-1.0, 3595.0));
    }
}
