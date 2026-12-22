//! 日志与回执使用的递归脱敏（Python `app/agent/policy/sanitizer.py`）。
//!
//! 只处理 JSON 值：Python 版对异常、`pydantic` 模型、字节串与数据类的分支在 Rust 里没有对应的输入。有深度（8 层）、
//! 单个容器条目（100 个）、单段文本（16 KiB 字符）与总工作量（1000 项）四个上限。

mod assign;
mod key;
mod text;
mod uri;

use mp_config::py_strip;
use serde_json::{Map, Value};

pub use key::{is_secret_key, is_secret_setting_key};

use crate::py;
use key::normalize;

/// 脱敏后的占位文字。
pub const REDACTED: &str = "***";
const MAX_DEPTH: usize = 8;
const MAX_ITEMS: usize = 100;
const MAX_TEXT_CHARS: usize = 16 * 1024;
const MAX_WORK_ITEMS: usize = 1000;

const IDENTITY_FIELDS: [&str; 6] = [
    "config_key",
    "field_name",
    "key",
    "name",
    "property_name",
    "setting_key",
];
const IDENTITY_VALUE_FIELDS: [&str; 11] = [
    "current",
    "current_value",
    "default",
    "default_value",
    "new_value",
    "old_value",
    "previous",
    "previous_value",
    "saved_value",
    "value",
    "value_preview",
];
const IMAGE_PAYLOAD_FIELDS: [&str; 7] = [
    "base64",
    "data",
    "url",
    "image_url",
    "source",
    "image",
    "file_id",
];
const IMAGE_METADATA_FIELDS: [&str; 6] = [
    "type",
    "mime_type",
    "media_type",
    "width",
    "height",
    "detail",
];

/// 递归清理日志与回执使用的数据（Python `sanitize_for_host`）。
#[must_use]
pub fn sanitize(value: &Value) -> Value {
    let mut budget = MAX_WORK_ITEMS;
    walk(value, 0, &mut budget)
}

fn consume(budget: &mut usize) -> bool {
    let available = *budget > 0;
    *budget = budget.saturating_sub(1);
    available
}

fn redacted() -> Value {
    Value::from(REDACTED)
}

/// 已声明的图像块只保留类型、尺寸与文字信息。
fn without_image_payload(map: &Map<String, Value>) -> Option<Map<String, Value>> {
    let kind = map.get("type")?.as_str()?;
    if !matches!(kind, "image" | "image_url" | "input_image") {
        return None;
    }
    let mut out = Map::new();
    for (index, (key, item)) in map.iter().enumerate() {
        if index >= MAX_ITEMS {
            out.insert("<truncated>".to_owned(), "more items".into());
            break;
        }
        let item = if !IMAGE_PAYLOAD_FIELDS.contains(&key.as_str()) {
            item.clone()
        } else if let Value::Object(item) = item {
            let mut kept: Map<String, Value> = IMAGE_METADATA_FIELDS
                .iter()
                .filter_map(|name| Some(((*name).to_owned(), item.get(*name)?.clone())))
                .collect();
            kept.insert("data".to_owned(), redacted());
            Value::Object(kept)
        } else {
            redacted()
        };
        out.insert(key.clone(), item);
    }
    Some(out)
}

fn walk(value: &Value, depth: usize, budget: &mut usize) -> Value {
    if !consume(budget) {
        return "<work-limit>".into();
    }
    if depth >= MAX_DEPTH {
        return "<max-depth>".into();
    }
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::String(text) => {
            let truncated = text.chars().nth(MAX_TEXT_CHARS).is_some();
            if !truncated
                && py_strip(text).starts_with(['{', '['])
                && let Ok(parsed) = serde_json::from_str::<Value>(text)
            {
                return py::dumps(&walk(&parsed, depth + 1, budget)).into();
            }
            text::sanitize(text, false).into()
        }
        Value::Object(map) => {
            let projected = without_image_payload(map);
            Value::Object(object(projected.as_ref().unwrap_or(map), depth, budget))
        }
        Value::Array(items) => {
            let mut out = Vec::new();
            for index in 0..=MAX_ITEMS {
                if !consume(budget) {
                    out.push("<work-limit>".into());
                    break;
                }
                let Some(item) = items.get(index) else { break };
                if index >= MAX_ITEMS {
                    out.push("<more items>".into());
                    break;
                }
                out.push(walk(item, depth + 1, budget));
            }
            Value::Array(out)
        }
    }
}

fn object(map: &Map<String, Value>, depth: usize, budget: &mut usize) -> Map<String, Value> {
    // 名称后面跟着“值”字段的写法（`{"name": "api_token", "value": …}`）要看完全部键才能判定。
    let marker = Value::from("more items");
    let mut entries: Vec<(&str, String, bool, &Value)> = Vec::new();
    let mut complete = true;
    let mut items = map.iter();
    for index in 0..=MAX_ITEMS {
        if !consume(budget) {
            complete = false;
            entries.push(("<work-limit>", "<work-limit>".to_owned(), false, &marker));
            break;
        }
        let Some((key, item)) = items.next() else {
            break;
        };
        if index >= MAX_ITEMS {
            complete = false;
            entries.push(("<truncated>", "<truncated>".to_owned(), false, &marker));
            break;
        }
        entries.push((key, text::sanitize(key, false), is_secret_key(key), item));
    }
    let named_secret = entries.iter().any(|(key, _, _, item)| {
        IDENTITY_FIELDS.contains(&normalize(key).as_str())
            && item.as_str().is_some_and(is_secret_setting_key)
    });
    let mut out = Map::new();
    for (key, output, secret, item) in entries {
        let hidden = secret
            || (IDENTITY_VALUE_FIELDS.contains(&normalize(key).as_str())
                && (named_secret || !complete));
        let item = if hidden {
            redacted()
        } else {
            walk(item, depth + 1, budget)
        };
        out.insert(output, item);
    }
    out
}

/// 文本里的占位是否说明有凭据被遮住：把占位换成探针再脱敏一次，探针变少说明它处在凭据位置。
fn redacted_text(text: &str, secret_field: bool) -> bool {
    if !text.contains(REDACTED) {
        return false;
    }
    if text == REDACTED || secret_field {
        return true;
    }
    let mut probe = "__moviepilot_redaction_probe__".to_owned();
    while text.contains(&probe) {
        probe.push('_');
    }
    let candidate = text.replace(REDACTED, &probe);
    sanitize(&Value::from(candidate.as_str()))
        .as_str()
        .is_some_and(|cleaned| cleaned.matches(&probe).count() < candidate.matches(&probe).count())
}

/// 结构里是否含有不能作为原值写回的脱敏标识（Python `contains_redacted_placeholder`）。
#[must_use]
pub fn contains_redacted(value: &Value) -> bool {
    fn scan(value: &Value, secret: bool) -> bool {
        match value {
            Value::String(text) => redacted_text(text, secret),
            Value::Array(items) => items.iter().any(|item| scan(item, secret)),
            Value::Object(map) => map.iter().any(|(key, item)| {
                redacted_text(key, false) || scan(item, secret || is_secret_key(key))
            }),
            _ => false,
        }
    }
    scan(value, false)
}

/// 脱敏并截短的一行摘要（Python `summarize_input`、`summarize_result`）。
#[must_use]
pub fn summarize(value: &Value, max_chars: usize) -> String {
    let text = match sanitize(value) {
        Value::String(text) => text,
        other => py::dumps(&other),
    };
    if text.chars().nth(max_chars).is_none() {
        return text;
    }
    let suffix = "...";
    if max_chars <= suffix.len() {
        return suffix[..max_chars].to_owned();
    }
    format!("{}{suffix}", py::head(&text, max_chars - suffix.len()))
}

/// 错误的摘要（Python `summarize_error`）：错误类型名与脱敏后的文案。
#[must_use]
pub fn summarize_error(kind: &str, message: &str) -> String {
    // Python 先脱敏异常的参数元组，再转成文字。
    let cleaned = sanitize(&Value::from(vec![message]));
    summarize(&Value::from(format!("{kind}: {}", py::repr(&cleaned))), 500)
}
