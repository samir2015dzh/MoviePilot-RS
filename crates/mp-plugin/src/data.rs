//! 插件数据的只读查询：按上限预览原值，以及不含原值的摘要（Python `application/plugin/data.py`）。

use indexmap::IndexMap;
use mp_core::pyjson::{self, DumpOptions};
use serde_json::{Map, Value, json};

use crate::runtime::PluginRuntime;

const DEFAULT_PREVIEW_CHARS: i64 = 12_000;
const MIN_PREVIEW_CHARS: i64 = 512;
const MAX_PREVIEW_CHARS: i64 = 50_000;
const KEY_LIMIT: usize = 50;
const TRUNCATED: &str = "\n...(插件数据内容过长，已截断)";
const COMPACT: DumpOptions = DumpOptions {
    ensure_ascii: false,
    item_separator: ",",
    key_separator: ":",
    sort_keys: false,
};

/// 数据查询失败。
#[derive(Debug, thiserror::Error)]
pub enum DataError {
    /// 插件不存在，文字给用户看。
    #[error("{0}")]
    NotFound(String),
    /// 读取数据库失败。
    #[error("{0}")]
    Store(#[from] sqlx::Error),
}

/// `json.dumps(value, ensure_ascii=False, indent=2)`。
fn pretty(out: &mut String, value: &Value, depth: usize) {
    let line = |out: &mut String, depth: usize| {
        out.push('\n');
        out.extend(std::iter::repeat_n("  ", depth));
    };
    match value {
        Value::Array(items) if !items.is_empty() => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                line(out, depth + 1);
                pretty(out, item, depth + 1);
            }
            line(out, depth);
            out.push(']');
        }
        Value::Object(items) if !items.is_empty() => {
            out.push('{');
            for (index, (key, item)) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                line(out, depth + 1);
                pyjson::write_str(out, key, false);
                out.push_str(": ");
                pretty(out, item, depth + 1);
            }
            line(out, depth);
            out.push('}');
        }
        scalar => pyjson::write_value(out, scalar, &COMPACT),
    }
}

/// 把原值或截断后的预览写进结果；`name` 是字段名，预览时加 `_preview`。
fn preview(result: &mut Map<String, Value>, name: &str, value: Value, max_chars: Option<i64>) {
    let limit = max_chars.map_or(DEFAULT_PREVIEW_CHARS, |chars| {
        chars.clamp(MIN_PREVIEW_CHARS, MAX_PREVIEW_CHARS)
    });
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut text = String::new();
    pretty(&mut text, &value, 0);
    let total = text.chars().count();
    let truncated = total > limit;
    result.insert("truncated".into(), json!(truncated));
    result.insert("total_chars".into(), json!(total));
    if truncated {
        let text = format!("{}{TRUNCATED}", pyjson::truncate_chars(&text, limit));
        result.insert("returned_chars".into(), json!(text.chars().count()));
        result.insert(format!("{name}_preview"), json!(text));
    } else {
        result.insert("returned_chars".into(), json!(total));
        result.insert(name.into(), value);
    }
}

fn value_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn summarize(
    result: &mut Map<String, Value>,
    data: &IndexMap<String, Value>,
    sensitive: fn(&str) -> bool,
) {
    let sizes: Vec<usize> = data
        .values()
        .map(|value| pyjson::dumps(value, &COMPACT).chars().count())
        .collect();
    let keys: Vec<Value> = data
        .iter()
        .zip(&sizes)
        .take(KEY_LIMIT)
        .map(|((key, value), chars)| {
            json!({
                "key": key,
                "value_type": value_type(value),
                "serialized_chars": chars,
                "sensitive": sensitive(key),
            })
        })
        .collect();
    result.insert("count".into(), json!(data.len()));
    result.insert("total_chars".into(), json!(sizes.iter().sum::<usize>()));
    result.insert("keys".into(), json!(keys));
    result.insert("keys_truncated".into(), json!(data.len() > KEY_LIMIT));
}

impl PluginRuntime {
    fn described(&self, id: &str) -> Result<Map<String, Value>, DataError> {
        self.snapshot(id)
            .ok_or_else(|| DataError::NotFound(format!("插件 {id} 不存在")))
    }

    /// 查询一项或全部数据；超过 `max_chars` 时只返回截断的预览。
    pub async fn query_data(
        &self,
        id: &str,
        key: Option<&str>,
        max_chars: Option<i64>,
    ) -> Result<Value, DataError> {
        let mut result = self.described(id)?;
        if let Some(key) = key.filter(|key| !key.is_empty()) {
            let value = self.store().data(id, key).await?;
            result.insert("key".into(), json!(key));
            result.insert("found".into(), json!(value.is_some()));
            if let Some(value) = value {
                preview(&mut result, "value", value, max_chars);
            } else {
                let message = format!("插件 {id} 没有数据项 {key}");
                result.insert("message".into(), json!(message));
            }
            return Ok(Value::Object(result));
        }
        let data = self.store().all_data(id).await?;
        let keys: Vec<&String> = data.keys().take(KEY_LIMIT).collect();
        result.insert("count".into(), json!(data.len()));
        result.insert("keys".into(), json!(keys));
        result.insert("keys_truncated".into(), json!(data.len() > KEY_LIMIT));
        let data = Value::Object(data.into_iter().collect());
        preview(&mut result, "data", data, max_chars);
        Ok(Value::Object(result))
    }

    /// 数据摘要，不含原值；`sensitive` 判断键名是不是凭据。
    pub async fn data_summary(
        &self,
        id: &str,
        sensitive: fn(&str) -> bool,
    ) -> Result<Value, DataError> {
        let mut result = self.described(id)?;
        let data = self.store().all_data(id).await?;
        summarize(&mut result, &data, sensitive);
        Ok(Value::Object(result))
    }
}
