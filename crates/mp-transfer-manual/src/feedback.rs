//! 手动整理接口的对外文案（Python `app/api/endpoints/transfer.py` 的 `_public_transfer_result`、
//! `_build_failure_preview_item`、`_format_manual_transfer_failure` 与 `_merge_transfer_messages`）。
//!
//! 多行失败文案（`format_transfer_failure_message`）复用 `mp_transfer_followup::feedback`。

use std::fmt::Write as _;

use mp_history::feedback::classify_transfer_failure;
use mp_storage::FileItem;
use mp_transfer_exec::feedback::public_transfer_message;
use mp_transfer_followup::feedback::{FailureMessageOptions, format_transfer_failure_message};
use serde_json::{Map, Value, json};

use crate::schema;

/// `_format_manual_transfer_failure`：公开文案（空时为“整理失败”）再格式化。
#[must_use]
pub fn format_manual_transfer_failure(
    message: Option<&str>,
    source_path: Option<&str>,
    target_path: Option<&str>,
) -> String {
    let public = public_transfer_message(message).unwrap_or_else(|| "整理失败".to_owned());
    format_transfer_failure_message(
        Some(&public),
        &FailureMessageOptions {
            source_path: source_path.map(str::to_owned),
            target_path: target_path.map(str::to_owned),
            ..FailureMessageOptions::default()
        },
    )
}

/// `_merge_transfer_messages`：公开化后取前两条以“、”连接，超过两条时追加总数。
#[must_use]
pub fn merge_transfer_messages<'a>(messages: impl IntoIterator<Item = &'a str>) -> String {
    let valid: Vec<String> = messages
        .into_iter()
        .filter(|m| !m.is_empty())
        .filter_map(|m| public_transfer_message(Some(m)))
        .collect();
    if valid.is_empty() {
        return String::new();
    }
    let mut out = valid.iter().take(2).cloned().collect::<Vec<_>>().join("、");
    if valid.len() > 2 {
        let _ = write!(out, "，等{}条消息", valid.len());
    }
    out
}

/// `_public_transfer_message` 的 JSON 形式（`None` 为 `null`）。
fn public_value(value: Option<&Value>) -> Value {
    public_transfer_message(text_of(value).as_deref()).map_or(Value::Null, Value::String)
}

/// `str(value)` 的近似：字符串原样，`null` 为 `None`，其余按 JSON 文本。
fn text_of(value: Option<&Value>) -> Option<String> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Bool(b)) => Some(if *b { "True" } else { "False" }.to_owned()),
        Some(other) => Some(other.to_string()),
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `_public_transfer_result`：公开化结果与逐项提示，失败项补齐失败阶段与恢复动作。
#[must_use]
pub fn public_transfer_result(data: &Map<String, Value>) -> Map<String, Value> {
    let mut result = data.clone();
    if truthy(result.get("message")) {
        let public = public_value(result.get("message"));
        result.insert("message".into(), public);
    }
    if let Some(Value::Array(items)) = result.get("items") {
        let items: Vec<Value> = items
            .iter()
            .map(|item| match item {
                Value::Object(item) => Value::Object(public_item(item)),
                other => other.clone(),
            })
            .collect();
        result.insert("items".into(), Value::Array(items));
    }
    result
}

fn public_item(item: &Map<String, Value>) -> Map<String, Value> {
    let mut out = item.clone();
    let message = public_value(item.get("message"));
    out.insert("message".into(), message.clone());
    if item.get("success") == Some(&Value::Bool(false)) {
        let feedback =
            classify_transfer_failure(message.as_str(), truthy(item.get("overwrite_skipped")));
        if !truthy(out.get("failure_stage")) {
            out.insert(
                "failure_stage".into(),
                Value::String(feedback.stage.as_str().to_owned()),
            );
        }
        if !truthy(out.get("recovery_action")) {
            out.insert(
                "recovery_action".into(),
                Value::String(feedback.action.to_owned()),
            );
        }
    }
    out
}

/// `_build_failure_preview_item`：手动整理预览失败项（`message` 已是公开文案）。
#[must_use]
pub fn failure_preview_item(item: &FileItem, message: Option<&str>) -> Map<String, Value> {
    let feedback = classify_transfer_failure(message, false);
    let mut source_item = schema::fileitem(item);
    for key in ["children", "url", "thumbnail"] {
        source_item.shift_remove(key);
    }
    let public = public_transfer_message(message);
    let mut out = Map::new();
    out.insert("source".into(), schema::opt_text(schema::path_of(item)));
    out.insert(
        "source_storage".into(),
        schema::opt_text(item.storage.clone()),
    );
    out.insert("source_item".into(), Value::Object(source_item));
    out.insert("target".into(), Value::Null);
    out.insert("target_dir".into(), Value::Null);
    out.insert("success".into(), Value::Bool(false));
    out.insert("message".into(), public.map_or(Value::Null, Value::String));
    out.insert(
        "failure_stage".into(),
        Value::String(feedback.stage.as_str().to_owned()),
    );
    out.insert(
        "recovery_action".into(),
        Value::String(feedback.action.to_owned()),
    );
    out.insert("overwrite_skipped".into(), Value::Bool(false));
    for key in [
        "type",
        "title",
        "season",
        "episode",
        "episode_end",
        "part",
        "org_string",
    ] {
        out.insert(key.into(), Value::Null);
    }
    out.insert("apply_words".into(), json!([]));
    out.insert("resource_team".into(), Value::Null);
    out.insert("customization".into(), Value::Null);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_manual_failure_like_python() {
        assert_eq!(
            format_manual_transfer_failure(Some("未识别到媒体信息"), Some("/a.mkv"), Some("/lib")),
            "源文件：/a.mkv\n目标路径：/lib\n失败阶段：媒体识别\n原因：未识别到媒体信息\n下一步：修改文件名，或指定正确的媒体来源和媒体 ID 后重新整理"
        );
        assert_eq!(
            format_manual_transfer_failure(None, None, Some("/lib")),
            "目标路径：/lib\n失败阶段：文件转移\n原因：整理失败\n下一步：检查源文件和目标存储，修复后重新整理"
        );
    }

    #[test]
    fn merges_messages() {
        assert_eq!(merge_transfer_messages(["", " a\nb "]), "a b");
        assert_eq!(merge_transfer_messages(["a", "b", "c"]), "a、b，等3条消息");
        assert_eq!(merge_transfer_messages([" "]), "");
    }
}
