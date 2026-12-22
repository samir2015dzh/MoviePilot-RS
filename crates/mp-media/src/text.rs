//! 文本与 Python 取值辅助：标点清理、中文检测、`repr`/`str` 格式化、切片与整数解析。
//!
//! 这些函数复刻 `app.foundation.text` 与 Python 内建行为中匹配链路实际用到的部分。

use std::fmt::Write as _;

use serde_json::Value;

/// JSON 对象（Python `dict`），保持插入顺序。
pub type Record = serde_json::Map<String, Value>;

/// 历史匹配规则移除的标点（`remove_punctuation` 的字符类）。
const PUNCTUATION: &[char] = &[
    '、', '.', '。', ',', '，', '·', ':', '：', ';', '；', '!', '！', '?', '？', '\'', '’', '"',
    '“', '”', '(', ')', '（', '）', '[', ']', '【', '】', '「', '」', '-', '—', '―', '+', '|',
    '\\', '_', '/', '&', '#', '～', '~',
];

/// Python `str.isspace()`（亦即 `re` 的 Unicode `\s`）判定的空白字符。
#[must_use]
pub fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `app.foundation.text.remove_punctuation(value)`（默认参数）：移除标点与零宽字符，再删除全部空白。
#[must_use]
pub fn remove_punctuation(value: &str) -> String {
    value
        .chars()
        .filter(|c| {
            !PUNCTUATION.contains(c)
                && !matches!(c, '\u{200B}'..='\u{200D}' | '\u{FEFF}')
                && !is_py_space(*c)
        })
        .collect()
}

/// `contains_chinese`：是否含有 `[一-鿿]` 范围内的汉字。
#[must_use]
pub fn contains_chinese(value: &str) -> bool {
    value
        .chars()
        .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

/// Python `str.strip()`。
#[must_use]
pub fn py_strip(value: &str) -> &str {
    value.trim_matches(is_py_space)
}

/// Python `s[:n]`（按码点截取）。
#[must_use]
pub fn prefix_chars(value: &str, n: usize) -> &str {
    match value.char_indices().nth(n) {
        Some((index, _)) => &value[..index],
        None => value,
    }
}

/// Python 的真值判断（`bool(value)`）。
#[must_use]
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// 取字符串字段；缺失或不是字符串时为 `None`。
#[must_use]
pub fn get_str<'a>(record: &'a Record, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

/// Python `record.get(key) or default` 对字符串字段的取值：缺失、空串或非字符串都回落到默认值。
#[must_use]
pub fn str_or<'a>(record: &'a Record, key: &str, default: &'a str) -> &'a str {
    get_str(record, key)
        .filter(|s| !s.is_empty())
        .unwrap_or(default)
}

/// 取 JSON 整数（排除布尔值与浮点）。
#[must_use]
pub fn as_int(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_i64)
}

/// Python 类型名（`type(value).__name__`）。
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

/// Python `repr(value)`。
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
            if let Some(i) = n.as_i64() {
                let _ = write!(out, "{i}");
            } else if let Some(u) = n.as_u64() {
                let _ = write!(out, "{u}");
            } else {
                out.push_str(&mp_config::float_repr(n.as_f64().unwrap_or(f64::NAN)));
            }
        }
        Value::String(s) => out.push_str(&mp_config::str_repr(s)),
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
                out.push_str(&mp_config::str_repr(key));
                out.push_str(": ");
                write_repr(out, item);
            }
            out.push('}');
        }
    }
}

/// Python `str(value)`：字符串原样，其余同 `repr`。
#[must_use]
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python 切片 `items[start:stop]`（步长 1，支持负数下标）。
#[must_use]
pub fn py_slice<T: Clone>(items: &[T], start: i64, stop: i64) -> Vec<T> {
    let len = i64::try_from(items.len()).unwrap_or(i64::MAX);
    let clamp = |index: i64| {
        let index = if index < 0 { index + len } else { index };
        usize::try_from(index.clamp(0, len)).unwrap_or(0)
    };
    let (start, stop) = (clamp(start), clamp(stop));
    if start >= stop {
        return Vec::new();
    }
    items[start..stop].to_vec()
}

/// Python `int(text)`（十进制字符串）。
#[must_use]
pub fn parse_py_int(text: &str) -> Option<i64> {
    mp_config::parse_py_int(text).and_then(|value| i64::try_from(value).ok())
}

/// Python `ValueError: invalid literal for int() with base 10: ...` 的消息。
#[must_use]
pub fn invalid_int_message(text: &str) -> String {
    format!(
        "invalid literal for int() with base 10: {}",
        mp_config::str_repr(text)
    )
}

/// Python `urllib.parse.quote(text)`（`safe="/"`，UTF-8）。
#[must_use]
pub fn url_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// 把来自请求或上游的标识编码成地址里的一个路径段（`quote(text, safe="")`）。
///
/// 空串与 `.`、`..` 编码后仍会被当作目录跳转，没有对应的资源，返回 `None`，调用方按没有结果处理。
#[must_use]
pub fn path_segment(text: &str) -> Option<String> {
    (!matches!(text, "" | "." | "..")).then(|| url_quote(text).replace('/', "%2F"))
}

/// Python `str.capitalize()`：首字符大写，其余小写。
#[must_use]
pub fn capitalize(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first
            .to_uppercase()
            .chain(chars.flat_map(char::to_lowercase))
            .collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn punctuation_and_spaces_removed() {
        assert_eq!(
            remove_punctuation("Spider-Man: No\u{200b}Way  Home"),
            "SpiderManNoWayHome"
        );
        assert_eq!(
            remove_punctuation("名侦探柯南：绯色的子弹"),
            "名侦探柯南绯色的子弹"
        );
    }

    #[test]
    fn repr_matches_python() {
        assert_eq!(
            py_repr(&json!(["a", 1, 1.5, true, null])),
            "['a', 1, 1.5, True, None]"
        );
        assert_eq!(py_repr(&json!({"k": "it's"})), "{'k': \"it's\"}");
    }

    #[test]
    fn slice_matches_python() {
        let items = [1, 2, 3, 4, 5];
        assert_eq!(py_slice(&items, 0, 2), vec![1, 2]);
        assert_eq!(py_slice(&items, -24, 0), Vec::<i32>::new());
        assert_eq!(py_slice(&items, 3, 99), vec![4, 5]);
        assert_eq!(py_slice(&items, -2, -1), vec![4]);
    }

    #[test]
    fn quote_matches_python() {
        assert_eq!(
            path_segment("../a?b#c&d%2F中").as_deref(),
            Some("..%2Fa%3Fb%23c%26d%252F%E4%B8%AD")
        );
        assert_eq!(path_segment("26816519").as_deref(), Some("26816519"));
        for text in ["", ".", ".."] {
            assert_eq!(path_segment(text), None);
        }
        assert_eq!(
            url_quote("Tom & Jerry/阿凡达 ~x+y?"),
            "Tom%20%26%20Jerry/%E9%98%BF%E5%87%A1%E8%BE%BE%20~x%2By%3F"
        );
    }

    #[test]
    fn capitalize_matches_python() {
        assert_eq!(capitalize("THE"), "The");
        assert_eq!(capitalize("an"), "An");
    }
}
