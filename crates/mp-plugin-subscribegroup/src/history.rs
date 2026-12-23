//! 操作历史与数据页。历史的格式与原插件相同，Python 版写下的可以接着用。

use std::cmp::Reverse;

use mp_media::text::py_str;
use serde_json::{Map, Value, json};

/// 一条历史（`time` 为本地时间）。
#[must_use]
pub fn entry(name: &str, kind: &str, update: &Map<String, Value>, time: &str) -> Value {
    json!({
        "name": name,
        "type": kind,
        "content": mp_core::pyjson::dumps_default(&Value::Object(update.clone())),
        "time": time,
    })
}

/// 历史列表；旧数据可能只有单独一条。
#[must_use]
pub fn list(saved: Option<Value>) -> Vec<Value> {
    match saved {
        Some(Value::Array(items)) => items,
        Some(item @ Value::Object(_)) => vec![item],
        _ => Vec::new(),
    }
}

fn hex(chars: &str, length: usize) -> Option<u32> {
    let digits = chars.get(..length)?;
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

/// 还原文字里的转义（Python `encode("utf-8").decode("unicode_escape")`）；认不出的转义原样保留。
///
/// 与 Python 的差异：代理对合成一个字符，直接写着的中文不变成乱码，写坏的转义不报错。
#[must_use]
pub fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let Some(kind) = rest.chars().next() else {
            out.push('\\');
            break;
        };
        let after = &rest[kind.len_utf8()..];
        let simple = match kind {
            '\\' | '\'' | '"' => Some(kind),
            'a' => Some('\u{7}'),
            'b' => Some('\u{8}'),
            'f' => Some('\u{c}'),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            'v' => Some('\u{b}'),
            _ => None,
        };
        if let Some(c) = simple {
            out.push(c);
            rest = after;
            continue;
        }
        let length = match kind {
            'x' => 2,
            'u' => 4,
            'U' => 8,
            _ => 0,
        };
        let mut used = length;
        let mut code = (length > 0).then(|| hex(after, length)).flatten();
        if let Some(high @ 0xD800..=0xDBFF) = code
            && let Some(low @ 0xDC00..=0xDFFF) = after[length..]
                .strip_prefix("\\u")
                .and_then(|low| hex(low, 4))
        {
            code = Some(0x1_0000 + ((high - 0xD800) << 10) + (low - 0xDC00));
            used += 6;
        }
        if let Some(c) = code.and_then(char::from_u32) {
            out.push(c);
            rest = &after[used..];
        } else {
            out.push('\\');
        }
    }
    out.push_str(rest);
    out
}

fn cell(text: &Value) -> Value {
    json!({"component": "td", "text": text})
}

fn heading(text: &str) -> Value {
    json!({"component": "th", "props": {"class": "text-start ps-4"}, "text": text})
}

/// 数据页（Python `get_page`）：按时间倒序。
#[must_use]
pub fn page(saved: Option<Value>) -> Vec<Value> {
    let mut items = list(saved);
    items.retain(Value::is_object);
    if items.is_empty() {
        return vec![json!({
            "component": "div", "text": "暂无数据", "props": {"class": "text-center"},
        })];
    }
    items.sort_by_key(|item| Reverse(item["time"].as_str().unwrap_or_default().to_owned()));
    let rows: Vec<Value> = items
        .iter()
        .map(|item| {
            let content = match &item["content"] {
                Value::Null => String::new(),
                content => unescape(&py_str(content)),
            };
            json!({
                "component": "tr",
                "props": {"class": "text-sm"},
                "content": [
                    {
                        "component": "td",
                        "props": {"class": "whitespace-nowrap break-keep text-high-emphasis"},
                        "text": item["time"],
                    },
                    cell(&item["name"]),
                    cell(&item["type"]),
                    cell(&json!(content)),
                ],
            })
        })
        .collect();
    let headings: Vec<Value> = ["执行时间", "订阅名称", "更新类型", "更新内容"]
        .into_iter()
        .map(heading)
        .collect();
    vec![json!({
        "component": "VRow",
        "content": [{
            "component": "VCol",
            "props": {"cols": 12},
            "content": [{
                "component": "VTable",
                "props": {"hover": true},
                "content": [
                    {"component": "thead", "content": headings},
                    {"component": "tbody", "content": rows},
                ],
            }],
        }],
    })]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_become_text() {
        for (text, wanted) in [
            (r"plain", "plain"),
            (r#"{"include": "\u7b80\u7e41"}"#, r#"{"include": "简繁"}"#),
            (r"[\\s.]+HDR", r"[\s.]+HDR"),
            (r"\ud83d\ude00!", "😀!"),
            (r"\ud83d!", r"\ud83d!"),
            (r"\x41\n", "A\n"),
            (r"\u12", r"\u12"),
            (r"\u中文", r"\u中文"),
            ("直接写的中文\\", "直接写的中文\\"),
            (r"\w\d", r"\w\d"),
        ] {
            assert_eq!(unescape(text), wanted, "{text}");
        }
    }

    #[test]
    fn odd_records_do_not_break_the_page() {
        let saved = json!([
            {"name": "甲", "time": "2024-01-01 00:00:00", "content": {"include": "x"}},
            "不是记录", {"name": "乙"}, {"name": "丙", "time": "2025-01-01 00:00:00", "content": ""},
        ]);
        let page = page(Some(saved));
        let rows = &page[0]["content"][0]["content"][0]["content"][1]["content"];
        let names: Vec<&Value> = rows
            .as_array()
            .into_iter()
            .flatten()
            .map(|row| &row["content"][1]["text"])
            .collect();
        assert_eq!(names, ["丙", "甲", "乙"]);
        assert_eq!(rows[2]["content"][0]["text"], Value::Null);
    }
}
