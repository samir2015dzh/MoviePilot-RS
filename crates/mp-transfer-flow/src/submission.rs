//! 整理请求回执（Python `app/chain/transfer/request.py` 的 `_TransferSubmissionCollector` 与
//! `build_transfer_preview_item`）。

use std::collections::HashMap;

use indexmap::IndexMap;
use mp_history::feedback::classify_transfer_failure;
use mp_meta::MetaInfo;
use mp_recognize::MediaInfo;
use mp_storage::FileItem;
use mp_transfer_exec::transferinfo::TransferInfo;
use serde_json::{Map, Value, json};

use crate::candidates::Candidate;
use crate::files::{display_name, path_text};

/// 回执状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptState {
    /// 已加入整理队列。
    Accepted,
    /// 已完成。
    Completed,
    /// 失败。
    Failed,
    /// 等待重试。
    RetryWait,
    /// 跳过。
    Skipped,
    /// 人工复核。
    ManualReview,
}

impl ReceiptState {
    /// 公开值。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::RetryWait => "retry_wait",
            Self::Skipped => "skipped",
            Self::ManualReview => "manual_review",
        }
    }

    fn success(self) -> bool {
        matches!(self, Self::Accepted | Self::Completed | Self::RetryWait)
    }
}

fn opt_text(value: Option<&str>) -> Value {
    value.map_or(Value::Null, |v| Value::String(v.to_owned()))
}

/// 文件项的 JSON 形状（非 UTF-8 字节按替换字符输出）。
#[must_use]
pub fn item_json(item: &FileItem) -> Value {
    item.to_json_with(&mut |text| Value::String(text.to_string_lossy().into_owned()))
}

/// 预览投影所需的任务字段。
#[derive(Debug, Clone, Copy)]
pub struct PreviewSource<'a> {
    /// 源文件。
    pub fileitem: &'a FileItem,
    /// 元数据。
    pub meta: Option<&'a MetaInfo>,
    /// 媒体信息。
    pub media: Option<&'a MediaInfo>,
}

/// `build_transfer_preview_item`：按实际整理结果投影预览项。
#[must_use]
pub fn build_preview_item(source: PreviewSource<'_>, info: &TransferInfo) -> Map<String, Value> {
    let overwrite_skipped = info.overwrite_skipped.unwrap_or(false);
    let feedback = classify_transfer_failure(info.message.as_deref(), overwrite_skipped);
    let mut source_item = item_json(source.fileitem);
    if let Value::Object(map) = &mut source_item {
        for key in ["children", "url", "thumbnail"] {
            map.shift_remove(key);
        }
    }
    let failed = !info.success;
    let pick = |explicit: Option<&String>, fallback: &str| {
        if !failed {
            return Value::Null;
        }
        Value::String(
            explicit
                .filter(|v| !v.is_empty())
                .cloned()
                .unwrap_or_else(|| fallback.to_owned()),
        )
    };
    let meta = source.meta;
    let media = source.media;
    let media_type = media
        .and_then(|m| m.get("type"))
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or(Value::Null);
    let title = media.map_or(Value::Null, MediaInfo::title_year);
    let int = |v: Option<i64>| v.map_or(Value::Null, Value::from);
    let mut out = Map::new();
    out.insert(
        "source".into(),
        opt_text(path_text(source.fileitem).as_deref()),
    );
    out.insert(
        "source_storage".into(),
        opt_text(source.fileitem.storage.as_deref()),
    );
    out.insert("source_item".into(), source_item);
    out.insert(
        "target".into(),
        opt_text(info.target_item.as_ref().and_then(path_text).as_deref()),
    );
    out.insert(
        "target_dir".into(),
        opt_text(info.target_diritem.as_ref().and_then(path_text).as_deref()),
    );
    out.insert("success".into(), Value::Bool(info.success));
    out.insert("message".into(), opt_text(info.message.as_deref()));
    out.insert(
        "failure_stage".into(),
        pick(info.failure_stage.as_ref(), feedback.stage.as_str()),
    );
    out.insert(
        "recovery_action".into(),
        pick(info.recovery_action.as_ref(), feedback.action),
    );
    out.insert("overwrite_skipped".into(), Value::Bool(overwrite_skipped));
    out.insert("type".into(), media_type);
    out.insert("title".into(), title);
    out.insert("season".into(), int(meta.and_then(|m| m.begin_season)));
    out.insert("episode".into(), int(meta.and_then(|m| m.begin_episode)));
    out.insert("episode_end".into(), int(meta.and_then(|m| m.end_episode)));
    out.insert(
        "part".into(),
        opt_text(meta.and_then(|m| m.part.as_deref())),
    );
    out.insert(
        "org_string".into(),
        opt_text(meta.and_then(|m| m.org_string.as_deref())),
    );
    out.insert(
        "apply_words".into(),
        json!(meta.map(|m| m.apply_words.clone()).unwrap_or_default()),
    );
    out.insert(
        "resource_team".into(),
        opt_text(meta.and_then(|m| m.resource_team.as_deref())),
    );
    out.insert(
        "customization".into(),
        opt_text(meta.and_then(|m| m.customization.as_deref())),
    );
    out
}

/// 整理请求结果（`Tuple[bool, Union[str, dict]]`）。
#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowResult {
    /// 是否全部成功。
    pub success: bool,
    /// 文本消息（未开启回执的非预览调用）或回执/预览字典。
    pub payload: Value,
}

impl WorkflowResult {
    /// 失败文本结果。
    #[must_use]
    pub fn failure(message: impl Into<String>) -> Self {
        Self {
            success: false,
            payload: Value::String(message.into()),
        }
    }

    /// 文本消息（字典结果取其 `message`）。
    #[must_use]
    pub fn message(&self) -> String {
        match &self.payload {
            Value::String(text) => text.clone(),
            Value::Object(map) => map
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            _ => String::new(),
        }
    }
}

/// 执行回执的输入（`_TransferSubmissionCollector.execution`）。
#[derive(Debug, Clone, Copy)]
pub struct ExecutionReceipt<'a> {
    /// 任务在本批中的序号（`id(task)`）。
    pub task_index: usize,
    /// 任务字段。
    pub source: PreviewSource<'a>,
    /// 终态是否已原子结算。
    pub terminal_settled: bool,
    /// 执行是否成功。
    pub success: bool,
    /// 执行提示。
    pub message: &'a str,
    /// 失败后读取的持久状态。
    pub durable_state: Option<&'a str>,
    /// 请求的目标路径。
    pub target_dir: Option<&'a str>,
}

/// 回执收集器（`_TransferSubmissionCollector`）。
#[derive(Debug)]
pub struct SubmissionCollector {
    /// 是否收集回执。
    pub enabled: bool,
    source: Option<FileItem>,
    items: Vec<Map<String, Value>>,
    skipped_history_count: usize,
    results: HashMap<usize, TransferInfo>,
    pending: IndexMap<(Option<String>, Option<String>), FileItem>,
}

fn pending_key(item: &FileItem) -> (Option<String>, Option<String>) {
    (item.storage.clone(), path_text(item))
}

impl SubmissionCollector {
    /// 新建收集器。
    #[must_use]
    pub fn new(enabled: bool, source: Option<FileItem>) -> Self {
        Self {
            enabled,
            source,
            items: Vec::new(),
            skipped_history_count: 0,
            results: HashMap::new(),
            pending: IndexMap::new(),
        }
    }

    /// `expect`：保留候选快照。
    pub fn expect(&mut self, items: &[Candidate]) {
        if self.enabled {
            for (item, _) in items {
                self.pending.insert(pending_key(item), item.clone());
            }
        }
    }

    /// `record`：记录一条阶段回执。
    pub fn record(
        &mut self,
        item: &FileItem,
        state: ReceiptState,
        message: Option<&str>,
        target_dir: Option<&str>,
    ) {
        if !self.enabled {
            return;
        }
        self.pending.shift_remove(&pending_key(item));
        let mut out = Map::new();
        out.insert("source".into(), opt_text(path_text(item).as_deref()));
        out.insert("state".into(), Value::String(state.as_str().into()));
        out.insert("success".into(), Value::Bool(state.success()));
        out.insert("message".into(), opt_text(message));
        out.insert(
            "target_dir".into(),
            opt_text(target_dir.map(crate::files::posix).as_deref()),
        );
        self.items.push(out);
    }

    /// `record_history_skip`。
    pub fn record_history_skip(&mut self, item: &FileItem) {
        self.skipped_history_count += 1;
        let message = format!("已跳过成功整理记录：{}", display_name(item));
        self.record(item, ReceiptState::Skipped, Some(&message), None);
    }

    /// `capture`：暂存执行结果。
    pub fn capture(&mut self, task_index: usize, info: &TransferInfo) {
        if self.enabled {
            self.results.insert(task_index, info.clone());
        }
    }

    /// `execution`：按终态结算与持久状态写入执行回执。
    pub fn execution(&mut self, receipt: ExecutionReceipt<'_>) {
        if !self.enabled {
            return;
        }
        let info = self.results.remove(&receipt.task_index);
        let mut message = receipt.message.to_owned();
        let state = if receipt.terminal_settled {
            let ok = info.as_ref().map_or(receipt.success, |i| i.success);
            if info
                .as_ref()
                .is_some_and(|i| i.overwrite_skipped.unwrap_or(false))
            {
                ReceiptState::Skipped
            } else if ok {
                ReceiptState::Completed
            } else {
                ReceiptState::Failed
            }
        } else {
            match receipt.durable_state {
                Some("manual_review") => ReceiptState::ManualReview,
                Some("not_started" | "running" | "retry_wait" | "settling") => {
                    ReceiptState::RetryWait
                }
                Some("unknown") => {
                    message = format!("{message}；任务状态暂未确认，请刷新整理历史");
                    ReceiptState::Accepted
                }
                _ if receipt.success => ReceiptState::Accepted,
                _ => ReceiptState::Failed,
            }
        };
        if state == ReceiptState::Completed && !receipt.success {
            "文件已完成整理，但后续处理失败，请检查整理日志，无需重复整理".clone_into(&mut message);
        }
        self.record(
            receipt.source.fileitem,
            state,
            Some(&message),
            receipt.target_dir,
        );
        if let Some(info) = info {
            let projected = build_preview_item(receipt.source, &info);
            if let Some(last) = self.items.last_mut() {
                for key in [
                    "target",
                    "target_dir",
                    "failure_stage",
                    "recovery_action",
                    "overwrite_skipped",
                ] {
                    last.insert(key.into(), projected[key].clone());
                }
            }
        }
        if state == ReceiptState::ManualReview
            && let Some(last) = self.items.last_mut()
        {
            last.insert(
                "recovery_action".into(),
                Value::String("打开整理队列，先完成人工复核，再决定是否重试".into()),
            );
        }
    }

    /// `result`：汇总返回值。
    #[must_use]
    pub fn result(
        mut self,
        success: bool,
        errors: &[String],
        preview: bool,
        preview_items: Vec<Map<String, Value>>,
    ) -> WorkflowResult {
        let mut message = errors
            .iter()
            .take(2)
            .cloned()
            .collect::<Vec<_>>()
            .join("、");
        if errors.len() > 2 {
            {
                use std::fmt::Write as _;
                let _ = write!(message, "，等{}个文件错误！", errors.len());
            }
        }
        if self.skipped_history_count > 0 {
            let head = format!("已跳过 {} 条成功整理记录", self.skipped_history_count);
            message = [head, message]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("；");
        }
        if preview {
            let total = preview_items.len();
            let ok = preview_items
                .iter()
                .filter(|item| item.get("success").and_then(Value::as_bool) == Some(true))
                .count();
            return WorkflowResult {
                success,
                payload: json!({
                    "summary": {"total": total, "success": ok, "failed": total - ok},
                    "items": Value::Array(preview_items.into_iter().map(Value::Object).collect()),
                    "message": message,
                }),
            };
        }
        let state = if success {
            ReceiptState::Skipped
        } else {
            ReceiptState::Failed
        };
        let pending: Vec<FileItem> = self.pending.values().cloned().collect();
        let fallback = if message.is_empty() {
            "本次整理未执行".to_owned()
        } else {
            message.clone()
        };
        for item in pending {
            self.record(&item, state, Some(&fallback), None);
        }
        if self.enabled
            && self.items.is_empty()
            && let Some(source) = self.source.clone()
        {
            let fallback = if message.is_empty() {
                "没有需要执行的整理任务".to_owned()
            } else {
                message.clone()
            };
            self.record(&source, state, Some(&fallback), None);
        }
        WorkflowResult {
            success,
            payload: if self.enabled {
                json!({"items": self.items, "message": message})
            } else {
                Value::String(message)
            },
        }
    }
}
