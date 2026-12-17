//! 手动整理的请求整理与响应组装（Python `app/api/endpoints/transfer.py` 的 `_execute_manual_transfer`、
//! `_manual_submission_items`、`_manual_submission_response`、`_selected_media_fileitems` 与
//! `app/api/endpoints/transferhistory.py` 的历史还原）。
//!
//! 历史查询与 HTTP 校验在 `mp-api` 中完成；这里是与存储、数据库无关的纯逻辑。

use std::collections::HashSet;

use mp_meta::MediaType;
use mp_storage::FileItem;
use mp_transfer_exec::feedback::public_transfer_message;
use mp_transfer_flow::files::{FileRules, path_text, posix};
use mp_transfer_flow::format::{EpisodeFormat, py_int};
use mp_transfer_flow::submission::WorkflowResult;
use serde_json::{Map, Value, json};

use crate::feedback::{
    failure_preview_item, format_manual_transfer_failure, merge_transfer_messages,
    public_transfer_result,
};
use crate::schema;

/// 接口响应（`schemas.Response`）：`data` 为 `None` 时为 `null`。
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    /// 是否成功。
    pub success: bool,
    /// 提示。
    pub message: String,
    /// 数据。
    pub data: Value,
}

impl Reply {
    /// 失败且没有数据的响应。
    #[must_use]
    pub fn fail(message: impl Into<String>) -> Self {
        Self {
            success: false,
            message: message.into(),
            data: Value::Null,
        }
    }
}

/// `Path(text).as_posix()`；空文本按未提供处理（`Path(x) if x else None`）。
#[must_use]
pub fn target_path(text: Option<&str>) -> Option<String> {
    text.filter(|t| !t.is_empty()).map(posix)
}

/// 文件项的存储（空为 `local`）。
fn storage_of(item: &FileItem) -> String {
    item.storage
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_owned())
}

/// `_deduplicate_fileitems`：按（存储，路径）去重并跳过空路径。
#[must_use]
pub fn deduplicate(items: Vec<FileItem>) -> Vec<FileItem> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| {
            path_text(item)
                .filter(|p| !p.is_empty())
                .is_some_and(|path| seen.insert((storage_of(item), path)))
        })
        .collect()
}

/// 解析请求中的媒体类型（“自动/auto/none”按未指定处理；先按 `movie`/`tv` 再按中文枚举值）。
///
/// # Errors
///
/// 不支持的类型返回提示文案。
pub fn media_type(type_name: Option<&str>) -> Result<Option<MediaType>, String> {
    let name = type_name.map(mp_history::py::strip).unwrap_or_default();
    if name.is_empty() || ["自动", "auto", "none"].contains(&name.to_lowercase().as_str()) {
        return Ok(None);
    }
    let agent = match name.to_lowercase().as_str() {
        "movie" => Some(MediaType::Movie),
        "tv" => Some(MediaType::Tv),
        _ => None,
    };
    agent
        .or_else(|| MediaType::from_zh(name))
        .map(Some)
        .ok_or_else(|| format!("不支持的媒体类型：{name}"))
}

/// 请求中的集数定位（任一字段非空时构造）。
#[must_use]
pub fn episode_format(
    format: Option<&str>,
    detail: Option<&str>,
    part: Option<&str>,
    offset: Option<&str>,
) -> Option<EpisodeFormat> {
    let any = [offset, part, detail, format]
        .iter()
        .any(|v| v.is_some_and(|s| !s.is_empty()));
    any.then(|| EpisodeFormat {
        format: format.map(str::to_owned),
        detail: detail.map(str::to_owned),
        part: part.map(str::to_owned),
        offset: offset.map(str::to_owned),
    })
}

/// `restore_manual_transfer_history_metadata` 中的季：`int(seasons.replace("S", ""))`。
///
/// # Errors
///
/// 季文本不是整数（Python 抛出 `ValueError`）。
pub fn history_season(seasons: &str) -> Result<i64, String> {
    py_int(&seasons.replace('S', "")).ok_or_else(|| format!("整理记录季信息无效：{seasons}"))
}

/// `restore_manual_transfer_history_metadata` 中的集：`E01-E03` 展开为 `1,2,3`，单集去掉 `E`。
///
/// # Errors
///
/// 集范围不是两个整数（Python 抛出 `ValueError`）。
pub fn history_episode_detail(episodes: &str) -> Result<String, String> {
    if !episodes.contains('-') {
        return Ok(episodes.replace('E', ""));
    }
    let invalid = || format!("整理记录集信息无效：{episodes}");
    let parts: Vec<&str> = episodes.split('-').collect();
    let [start, end] = parts.as_slice() else {
        return Err(invalid());
    };
    let start = py_int(&start.replace('E', "")).ok_or_else(invalid)?;
    let end = py_int(&end.replace('E', "")).ok_or_else(invalid)?;
    Ok((start..=end)
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join(","))
}

/// `_common_history_value`：全部非空且相同的值。
#[must_use]
pub fn common_value<'a>(values: impl IntoIterator<Item = Option<&'a str>>) -> Option<&'a str> {
    let mut first: Option<&str> = None;
    let mut any = false;
    for value in values {
        any = true;
        let value = value.filter(|v| !v.is_empty())?;
        match first {
            None => first = Some(value),
            Some(f) if f != value => return None,
            Some(_) => {}
        }
    }
    if any { first } else { None }
}

const MEDIA_IMAGE_SUFFIXES: [&str; 4] = [".jpg", ".jpeg", ".png", ".webp"];

fn suffix_lower(item: &FileItem) -> String {
    let text = path_text(item)
        .filter(|p| !p.is_empty())
        .or_else(|| {
            item.name
                .as_ref()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
        })
        .unwrap_or_default();
    mp_naming::pypath::suffix(&text).to_lowercase()
}

fn has(list: &[String], suffix: &str) -> bool {
    list.iter().any(|ext| ext == suffix)
}

/// `_selected_media_fileitems`：显式选中的影视主文件与字幕、外挂音轨、封面整体作为一个批次。
///
/// `video_exts` 是判定主视频的扩展名表，字幕与外挂音轨取 `rules`。Python 按 API 运行配置快照的
/// `video_extensions` 属性判定主视频，而快照只有 `media_extensions`，`getattr` 回退为空表，批次在 Python 版中
/// 从不成立（显式选择总是逐个整理）；接口与之保持一致，传入空表。
#[must_use]
pub fn selected_media_fileitems(
    items: &[FileItem],
    explicitly_selected: bool,
    mtype: Option<MediaType>,
    video_exts: &[String],
    rules: &FileRules,
) -> Option<Vec<FileItem>> {
    if !explicitly_selected || !matches!(mtype, Some(MediaType::Movie | MediaType::Tv)) {
        return None;
    }
    if items.len() < 2 || items.iter().any(|i| i.kind.as_deref() != Some("file")) {
        return None;
    }
    let mut videos = 0;
    for item in items {
        let suffix = suffix_lower(item);
        if has(video_exts, &suffix) {
            videos += 1;
            continue;
        }
        let companion = has(&rules.subtitle_exts, &suffix)
            || has(&rules.audio_exts, &suffix)
            || MEDIA_IMAGE_SUFFIXES.contains(&suffix.as_str());
        if !companion {
            return None;
        }
    }
    (videos > 0).then(|| items.to_vec())
}

/// `_manual_submission_items`：把执行回执映射为提交回执（旧返回值只确认接收）。
///
/// # Errors
///
/// 回执状态不合法（Python 模型校验失败）。
pub fn submission_items(
    item: &FileItem,
    success: bool,
    result: &Value,
    target_path: Option<&str>,
) -> Result<Vec<Map<String, Value>>, String> {
    if let Value::Object(map) = result {
        let public = public_transfer_result(map);
        if let Some(Value::Array(items)) = public.get("items") {
            return items
                .iter()
                .map(|item| match item {
                    Value::Object(item) => schema::submission_item(item),
                    _ => Err("整理回执无效".to_owned()),
                })
                .collect();
        }
    }
    let message = public_transfer_message(result_text(result).as_deref());
    let single = json!({
        "source": path_text(item),
        "success": success,
        "state": if success { "accepted" } else { "failed" },
        "message": message,
        "target_dir": target_path,
    });
    let data = public_transfer_result(&Map::from_iter([("items".to_owned(), json!([single]))]));
    let Some(Value::Array(items)) = data.get("items") else {
        return Ok(Vec::new());
    };
    items
        .iter()
        .filter_map(Value::as_object)
        .map(schema::submission_item)
        .collect()
}

/// `str(result)` 中本模块可能遇到的形式。
fn result_text(result: &Value) -> Option<String> {
    match result {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

fn text<'a>(item: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    item.get(key).and_then(Value::as_str)
}

/// `_manual_submission_response`：保留部分成功的文件，并给出包含失败路径的总提示。
#[must_use]
pub fn submission_reply(success: bool, items: Vec<Map<String, Value>>) -> Reply {
    let errors: Vec<String> = items
        .iter()
        .filter(|item| {
            matches!(
                text(item, "state"),
                Some("failed" | "retry_wait" | "manual_review")
            ) && text(item, "message").is_some_and(|m| !m.is_empty())
        })
        .map(|item| {
            format_manual_transfer_failure(
                text(item, "message"),
                text(item, "source"),
                text(item, "target")
                    .filter(|t| !t.is_empty())
                    .or_else(|| text(item, "target_dir")),
            )
        })
        .collect();
    let message = if errors.is_empty() {
        merge_transfer_messages(
            items
                .iter()
                .filter(|_| !success)
                .filter_map(|item| text(item, "message")),
        )
    } else {
        merge_transfer_messages(errors.iter().map(String::as_str))
    };
    Reply {
        success,
        message: message.clone(),
        data: json!({
            "items": items.into_iter().map(Value::Object).collect::<Vec<_>>(),
            "message": message,
        }),
    }
}

/// `ManualTransferResultData` 的转储：`summary`、逐项预览与提示。
fn result_data(data: &Map<String, Value>) -> Value {
    let summary = match data.get("summary") {
        Some(Value::Object(summary)) => json!({
            "total": summary.get("total").cloned().unwrap_or(json!(0)),
            "success": summary.get("success").cloned().unwrap_or(json!(0)),
            "failed": summary.get("failed").cloned().unwrap_or(json!(0)),
        }),
        _ => Value::Null,
    };
    let items: Vec<Value> = match data.get("items") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_object)
            .map(|item| Value::Object(schema::preview_item(item)))
            .collect(),
        _ => Vec::new(),
    };
    json!({
        "summary": summary,
        "items": items,
        "message": data.get("message").cloned().unwrap_or(Value::Null),
    })
}

/// 单个文件或目录的预览响应。
///
/// # Errors
///
/// 成功但返回非空文本时（Python 响应模型校验失败）。
pub fn single_preview_reply(
    item: &FileItem,
    result: &WorkflowResult,
    target_path: Option<&str>,
) -> Result<Reply, String> {
    if let Value::Object(map) = &result.payload {
        let public = public_transfer_result(map);
        let message = text(&public, "message").unwrap_or_default().to_owned();
        return Ok(Reply {
            success: true,
            message,
            data: result_data(&public),
        });
    }
    if result.success {
        if result_text(&result.payload).is_some_and(|t| !t.is_empty()) {
            return Err("整理预览结果无效".to_owned());
        }
        return Ok(Reply {
            success: true,
            message: String::new(),
            data: json!({"items": [], "message": null}),
        });
    }
    Ok(Reply::fail(format_manual_transfer_failure(
        result_text(&result.payload).as_deref(),
        path_text(item).as_deref(),
        target_path,
    )))
}

/// 显式多选文件逐个预览后的合并结果。
#[derive(Debug, Default)]
pub struct PreviewBatch {
    items: Vec<Map<String, Value>>,
    messages: Vec<String>,
}

impl PreviewBatch {
    /// 记录一个文件的预览结果。
    pub fn push(&mut self, item: &FileItem, result: &WorkflowResult) {
        if let Value::Object(map) = &result.payload {
            let public = public_transfer_result(map);
            if let Some(Value::Array(items)) = public.get("items") {
                self.items
                    .extend(items.iter().filter_map(Value::as_object).cloned());
            }
            if map.get("message").is_some_and(mp_auth::lax::py_truthy) {
                let message = public_transfer_message(result_text(&map["message"]).as_deref());
                self.messages.push(message.unwrap_or_default());
            }
            return;
        }
        let text = result_text(&result.payload);
        let public = public_transfer_message(text.as_deref());
        if text.is_some_and(|t| !t.is_empty())
            && let Some(public) = &public
        {
            self.messages.push(public.clone());
        }
        self.items
            .push(failure_preview_item(item, public.as_deref()));
    }

    /// 按（源存储，源路径）去重并汇总。
    #[must_use]
    pub fn finish(self) -> Reply {
        let mut seen = HashSet::new();
        let items: Vec<Map<String, Value>> = self
            .items
            .into_iter()
            .filter(|item| {
                seen.insert((
                    item.get("source_storage")
                        .cloned()
                        .unwrap_or(Value::Null)
                        .to_string(),
                    item.get("source")
                        .cloned()
                        .unwrap_or(Value::Null)
                        .to_string(),
                ))
            })
            .map(|mut item| {
                // `_public_transfer_result(item)`：单项只公开化自身的 `message`。
                if item.get("message").is_some_and(mp_auth::lax::py_truthy) {
                    let public = public_transfer_message(result_text(&item["message"]).as_deref());
                    item.insert("message".into(), public.map_or(Value::Null, Value::String));
                }
                item
            })
            .collect();
        let message = merge_transfer_messages(self.messages.iter().map(String::as_str));
        let total = items.len();
        let ok = items
            .iter()
            .filter(|item| item.get("success").is_some_and(mp_auth::lax::py_truthy))
            .count();
        let mut data = Map::new();
        data.insert(
            "summary".into(),
            json!({"total": total, "success": ok, "failed": total - ok}),
        );
        data.insert(
            "items".into(),
            Value::Array(items.into_iter().map(Value::Object).collect()),
        );
        data.insert("message".into(), Value::String(message.clone()));
        Reply {
            success: true,
            message,
            data: result_data(&data),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_media_types() {
        assert_eq!(media_type(None), Ok(None));
        assert_eq!(media_type(Some(" AUTO ")), Ok(None));
        assert_eq!(media_type(Some(" Movie")), Ok(Some(MediaType::Movie)));
        assert_eq!(media_type(Some("电视剧")), Ok(Some(MediaType::Tv)));
        assert_eq!(
            media_type(Some(" 动漫 ")),
            Err("不支持的媒体类型：动漫".to_owned())
        );
    }

    #[test]
    fn restores_history_episodes() {
        assert_eq!(history_episode_detail("E01-E03").unwrap(), "1,2,3");
        assert_eq!(history_episode_detail("E07").unwrap(), "07");
        assert_eq!(history_episode_detail("E03-E01").unwrap(), "");
        assert!(history_episode_detail("E01-E02-E03").is_err());
        assert_eq!(history_season("S02"), Ok(2));
    }

    #[test]
    fn common_values_require_all_equal() {
        assert_eq!(common_value([Some("a"), Some("a")]), Some("a"));
        assert_eq!(common_value([Some("a"), None]), None);
        assert_eq!(common_value([Some("a"), Some("b")]), None);
        assert_eq!(common_value(std::iter::empty()), None);
    }
}
