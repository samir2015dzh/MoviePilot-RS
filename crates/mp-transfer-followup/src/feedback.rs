//! 整理失败的用户反馈文案（Python `app/application/transfer/feedback.py` 的阶段标签、失败文案、
//! `TransferFailureNotification` 与 `render_transfer_failure_notification`，以及
//! `app/chain/transfer/format.py` 的 `build_failure_notification`）。
//!
//! 公开错误文案（`public_error_message(context="transfer")`）复用 `mp_transfer_exec::feedback`，
//! 失败阶段分类与默认动作复用 `mp_history::feedback`。

use mp_history::feedback::{FailureStage, classify_transfer_failure};
use mp_history::py::collapse_whitespace;
use mp_transfer_exec::feedback::public_error_message;
use serde_json::{Map, Value};

/// 自动整理已暂停时追加的状态说明。
pub const AUTO_PAUSED_HINT: &str =
    "当前状态：自动整理已暂停，请修复原因后点击“重新整理”，或删除失败记录后重新扫描";

/// 阶段的中文标签（`_STAGE_LABELS`）。
#[must_use]
pub fn stage_label_of(stage: FailureStage) -> &'static str {
    match stage {
        FailureStage::SourceAccess => "源文件访问",
        FailureStage::Recognition => "媒体识别",
        FailureStage::Planning => "整理计划",
        FailureStage::DestinationAccess => "目标存储访问",
        FailureStage::Transfer => "文件转移",
        FailureStage::Overwrite => "覆盖策略",
        FailureStage::DownloaderCleanup => "下载器清理",
        FailureStage::Execution => "任务执行",
        FailureStage::Unknown => "未知阶段",
    }
}

/// `transfer_failure_stage_label`：空值按未知阶段，未知编码原样返回。
#[must_use]
pub fn transfer_failure_stage_label(stage: Option<&str>) -> String {
    match stage.filter(|s| !s.is_empty()) {
        None => stage_label_of(FailureStage::Unknown).to_owned(),
        Some(code) => FailureStage::parse(code)
            .map_or_else(|| code.to_owned(), |s| stage_label_of(s).to_owned()),
    }
}

/// `format_transfer_failure_message` 的可选参数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailureMessageOptions {
    /// 已知阶段编码；为空时按原因分类。
    pub stage: Option<String>,
    /// 下一步动作；为空时用阶段默认动作。
    pub action: Option<String>,
    /// 源文件路径。
    pub source_path: Option<String>,
    /// 目标路径。
    pub target_path: Option<String>,
    /// 已尝试次数。
    pub retry_count: Option<i64>,
    /// 最大重试次数。
    pub max_retries: Option<i64>,
    /// 是否已暂停自动整理。
    pub auto_paused: bool,
}

fn non_empty(value: Option<&String>) -> Option<&str> {
    value.map(String::as_str).filter(|s| !s.is_empty())
}

/// `format_transfer_failure_message`：包含原因、阶段和下一步动作的公开文案。
#[must_use]
pub fn format_transfer_failure_message(
    error: Option<&str>,
    options: &FailureMessageOptions,
) -> String {
    let feedback = classify_transfer_failure(error, false);
    let reason = collapse_whitespace(error.filter(|e| !e.is_empty()).unwrap_or("整理失败"));
    let stage = non_empty(options.stage.as_ref()).unwrap_or(feedback.stage.as_str());
    let mut lines = vec![
        format!("失败阶段：{}", transfer_failure_stage_label(Some(stage))),
        format!("原因：{reason}"),
        format!(
            "下一步：{}",
            non_empty(options.action.as_ref()).unwrap_or(feedback.action)
        ),
    ];
    let source = non_empty(options.source_path.as_ref());
    if let Some(source) = source {
        lines.insert(0, format!("源文件：{source}"));
    }
    if let Some(target) = non_empty(options.target_path.as_ref()) {
        lines.insert(usize::from(source.is_some()), format!("目标路径：{target}"));
    }
    if let (Some(count), Some(max)) = (options.retry_count, options.max_retries) {
        lines.push(format!("重试状态：已尝试 {count}/{max} 次"));
    }
    if options.auto_paused {
        lines.push(AUTO_PAUSED_HINT.to_owned());
    }
    lines.join("\n")
}

/// 整理失败聚合器保存的单条通知快照（`TransferFailureNotification`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransferFailureNotification {
    /// 媒体标题。
    pub media_title: String,
    /// 季集范围。
    pub season_episode: String,
    /// 可读原因。
    pub reason: String,
    /// 关联整理历史主键。
    pub history_id: Option<i64>,
    /// 通知图片。
    pub image: Option<String>,
    /// 本地用户名。
    pub username: Option<String>,
    /// 媒体身份是否由用户手动指定。
    pub manual_identity: bool,
    /// 持久整理任务标识。
    pub task_id: Option<String>,
    /// 源路径。
    pub source_path: Option<String>,
    /// 计划目标路径。
    pub target_path: Option<String>,
    /// 失败阶段编码。
    pub failure_stage: Option<String>,
    /// 推荐恢复动作。
    pub recovery_action: Option<String>,
    /// 已消耗的重试次数。
    pub retry_count: Option<i64>,
    /// 最大重试次数。
    pub max_retries: Option<i64>,
    /// 是否已暂停自动恢复。
    pub auto_paused: bool,
    /// 下载器清理状态。
    pub cleanup_status: Option<String>,
    /// 下载器清理失败原因。
    pub cleanup_error: Option<String>,
}

impl TransferFailureNotification {
    /// `dataclasses.asdict` 的字段与顺序。
    #[must_use]
    pub fn to_map(&self) -> Map<String, Value> {
        let text = |value: &Option<String>| value.clone().map_or(Value::Null, Value::String);
        let int = |value: Option<i64>| value.map_or(Value::Null, Value::from);
        let mut out = Map::new();
        out.insert(
            "media_title".into(),
            Value::String(self.media_title.clone()),
        );
        out.insert(
            "season_episode".into(),
            Value::String(self.season_episode.clone()),
        );
        out.insert("reason".into(), Value::String(self.reason.clone()));
        out.insert("history_id".into(), int(self.history_id));
        out.insert("image".into(), text(&self.image));
        out.insert("username".into(), text(&self.username));
        out.insert("manual_identity".into(), Value::Bool(self.manual_identity));
        out.insert("task_id".into(), text(&self.task_id));
        out.insert("source_path".into(), text(&self.source_path));
        out.insert("target_path".into(), text(&self.target_path));
        out.insert("failure_stage".into(), text(&self.failure_stage));
        out.insert("recovery_action".into(), text(&self.recovery_action));
        out.insert("retry_count".into(), int(self.retry_count));
        out.insert("max_retries".into(), int(self.max_retries));
        out.insert("auto_paused".into(), Value::Bool(self.auto_paused));
        out.insert("cleanup_status".into(), text(&self.cleanup_status));
        out.insert("cleanup_error".into(), text(&self.cleanup_error));
        out
    }
}

fn single_text(first: &TransferFailureNotification, history_id: Option<i64>) -> String {
    let history_hint = match history_id {
        Some(id) if first.manual_identity => format!(
            "如果按钮不可用，可回复：\n```\n/redo {id}\n/redo {id} [media_source]|[media_id]|[类型]\n```\n自动重试或手动识别整理。"
        ),
        Some(id) => format!("如果按钮不可用，可回复：\n```\n/redo {id}\n```"),
        None => String::new(),
    };
    let lines = [
        Some(format!(
            "失败阶段：{}",
            transfer_failure_stage_label(first.failure_stage.as_deref())
        )),
        non_empty(first.source_path.as_ref()).map(|p| format!("源文件：{p}")),
        non_empty(first.target_path.as_ref()).map(|p| format!("目标路径：{p}")),
        Some(format!("原因：{}", first.reason)),
        non_empty(first.recovery_action.as_ref()).map(|a| format!("下一步：{a}")),
        match (first.retry_count, first.max_retries) {
            (Some(count), Some(max)) => Some(format!("重试状态：已尝试 {count}/{max} 次")),
            _ => None,
        },
        first.auto_paused.then(|| AUTO_PAUSED_HINT.to_owned()),
        Some(history_hint),
    ];
    let text = lines
        .into_iter()
        .flatten()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    mp_history::py::strip(&text).to_owned()
}

/// `render_transfer_failure_notification`：把非空失败分组投影为标题和正文。
///
/// # Panics
///
/// `notifications` 为空时 panic（Python 同样要求非空分组）。
#[must_use]
pub fn render_transfer_failure_notification(
    notifications: &[TransferFailureNotification],
) -> (String, String) {
    let first = &notifications[0];
    let history_ids: Vec<i64> = notifications
        .iter()
        .filter_map(|item| item.history_id.filter(|id| *id != 0))
        .collect();
    if notifications.len() == 1 {
        let text = single_text(first, history_ids.first().copied());
        let title = if first.manual_identity {
            format!("{} 未识别到媒体信息，无法入库！", first.media_title)
        } else {
            format!("{} {} 入库失败！", first.media_title, first.season_episode)
        };
        return (title, text);
    }
    // Counter.most_common：按次数降序，次数相同保持首次出现顺序。
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for item in notifications {
        match counts.iter_mut().find(|(reason, _)| *reason == item.reason) {
            Some((_, count)) => *count += 1,
            None => counts.push((&item.reason, 1)),
        }
    }
    counts.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let mut parts = vec![
        format!("失败文件：{} 个", notifications.len()),
        "原因统计：".to_owned(),
    ];
    parts.extend(
        counts
            .iter()
            .map(|(reason, count)| format!("- {reason} × {count}")),
    );
    let sources: Vec<&str> = notifications
        .iter()
        .filter_map(|item| non_empty(item.source_path.as_ref()))
        .collect();
    if !sources.is_empty() {
        parts.push(format!(
            "源文件：{}",
            sources
                .iter()
                .take(3)
                .copied()
                .collect::<Vec<_>>()
                .join("、")
        ));
    }
    if notifications.iter().any(|item| item.auto_paused) {
        parts.push("部分文件已达到自动重试上限，自动整理已暂停，请在整理历史中处理。".to_owned());
    }
    if !history_ids.is_empty() {
        let history_text = history_ids
            .iter()
            .map(|id| format!("#{id}"))
            .collect::<Vec<_>>()
            .join("、");
        parts.push(format!("整理记录：{history_text}"));
        parts.push("可在整理历史中批量处理。".to_owned());
    }
    let title = format!(
        "{} 入库失败（{} 个文件）",
        first.media_title,
        notifications.len()
    );
    (title, parts.join("\n"))
}

/// 失败通知所需的媒体信息（`MediaInfo.title_year` 与 `get_message_image()`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailureMedia {
    /// `title_year`。
    pub title_year: Option<String>,
    /// 通知图片。
    pub image: Option<String>,
}

/// 失败通知所需的源文件项字段。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailureFile {
    /// 文件名。
    pub name: Option<String>,
    /// 路径。
    pub path: Option<String>,
}

/// 构造失败通知所需的整理任务与结果事实（`TransferTask`、`TransferInfo` 的相关字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailureFacts {
    /// 已识别的媒体；未识别时为空。
    pub media: Option<FailureMedia>,
    /// 源文件项。
    pub fileitem: Option<FailureFile>,
    /// `meta.season_episode`。
    pub season_episode: Option<String>,
    /// 本地用户名。
    pub username: Option<String>,
    /// 持久整理任务标识。
    pub task_id: Option<String>,
    /// 整理结果消息。
    pub message: Option<String>,
    /// 计划目标路径。
    pub target_path: Option<String>,
    /// 已知失败阶段。
    pub failure_stage: Option<String>,
    /// 已知恢复动作。
    pub recovery_action: Option<String>,
    /// 下载器清理状态。
    pub cleanup_status: Option<String>,
    /// 下载器清理失败原因。
    pub cleanup_error: Option<String>,
}

/// `build_failure_notification`：从整理工作项构造失败通知快照，不触发聚合或发送。
#[must_use]
pub fn build_failure_notification(
    facts: &FailureFacts,
    history_id: Option<i64>,
    manual_identity: bool,
    retry_count: Option<i64>,
    auto_paused: bool,
    max_retries: i64,
) -> TransferFailureNotification {
    let feedback = classify_transfer_failure(facts.message.as_deref(), false);
    let title = match (&facts.media, &facts.fileitem) {
        (Some(media), _) => media.title_year.clone(),
        (None, Some(file)) => file.name.clone(),
        (None, None) => None,
    };
    TransferFailureNotification {
        media_title: title
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "未知媒体".to_owned()),
        season_episode: facts.season_episode.clone().unwrap_or_default(),
        reason: public_error_message(facts.message.as_deref()),
        history_id,
        image: facts.media.as_ref().and_then(|m| m.image.clone()),
        username: facts.username.clone(),
        manual_identity,
        task_id: facts.task_id.clone(),
        source_path: facts.fileitem.as_ref().and_then(|f| f.path.clone()),
        target_path: facts.target_path.clone(),
        failure_stage: Some(
            non_empty(facts.failure_stage.as_ref())
                .unwrap_or(feedback.stage.as_str())
                .to_owned(),
        ),
        recovery_action: Some(
            non_empty(facts.recovery_action.as_ref())
                .unwrap_or(feedback.action)
                .to_owned(),
        ),
        retry_count,
        max_retries: Some(max_retries),
        auto_paused,
        cleanup_status: facts.cleanup_status.clone(),
        cleanup_error: facts.cleanup_error.clone(),
    }
}
