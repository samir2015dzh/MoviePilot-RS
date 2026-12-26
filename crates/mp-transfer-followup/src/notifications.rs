//! 整理结果通知（Python `app/application/transfer/notifications.py` 的分组键、
//! `app/chain/transfer/history.py` 的成功通知合并、`app/chain/transfer/settlement.py` 的失败通知消息与
//! `app/chain/transfer/retry.py` 的按钮、回调解析和失败自动入队判断）。

use mp_history::feedback::{FailureStage, classify_transfer_failure};
use mp_history::projection::normalize_identity;
use mp_runtime::event::BoxFuture;
use serde_json::{Map, Value, json};

use crate::aiqueue::{EnqueueResult, TransferAiQueueService, is_active_status};
use crate::error::AiQueueResult;
use crate::execution::{STATE_FAILED, TransferExecutionPort};
use crate::feedback::{TransferFailureNotification, render_transfer_failure_notification};

/// 消息类型“手动处理”（`MessageType.Manual`）。
pub const MESSAGE_TYPE_MANUAL: &str = "手动处理";

/// 媒体身份（`media_source`、`media_id`；`media_id` 已转为文本）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaIdentity {
    /// 媒体来源。
    pub media_source: Option<String>,
    /// 来源原生标识。
    pub media_id: Option<String>,
}

/// 文件项的存储与路径。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileRef {
    /// 存储。
    pub storage: Option<String>,
    /// 路径。
    pub path: Option<String>,
}

/// 构造分组键所需的整理任务事实（`TransferTask` 的相关字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupTask {
    /// 已识别媒体的身份；未识别时为空。
    pub mediainfo: Option<MediaIdentity>,
    /// 任务上显式指定的媒体身份。
    pub task_media: MediaIdentity,
    /// `meta.begin_season`。
    pub begin_season: Option<i64>,
    /// 本地用户名。
    pub username: Option<String>,
    /// 下载器。
    pub downloader: Option<String>,
    /// 下载任务 hash。
    pub download_hash: Option<String>,
    /// 源文件项。
    pub fileitem: Option<FileRef>,
    /// 计划目标存储。
    pub target_storage: Option<String>,
    /// 计划目标路径。
    pub target_path: Option<String>,
}

fn resolve_identity(identity: &MediaIdentity) -> Option<(String, String)> {
    match normalize_identity(
        identity.media_source.as_deref(),
        identity.media_id.as_deref(),
    ) {
        (Some(source), Some(id)) => Some((source, id)),
        _ => None,
    }
}

/// `PurePosixPath(path).parent` 的文本。
#[must_use]
pub fn posix_parent(path: &str) -> String {
    let root = if path.starts_with("//") && !path.starts_with("///") {
        "//"
    } else if path.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.len() <= 1 {
        return if root.is_empty() {
            ".".to_owned()
        } else {
            root.to_owned()
        };
    }
    format!("{root}{}", parts[..parts.len() - 1].join("/"))
}

/// `str(PurePosixPath(path))` 的文本（`Path` 规范化，空路径为 `.`）。
#[must_use]
pub fn posix_normalize(path: &str) -> String {
    let root = if path.starts_with("//") && !path.starts_with("///") {
        "//"
    } else if path.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.is_empty() && root.is_empty() {
        return ".".to_owned();
    }
    format!("{root}{}", parts.join("/"))
}

/// `build_transfer_failure_group_key`：主程序和第三方整理路径共用的失败通知分组键。
#[must_use]
pub fn build_transfer_failure_group_key(task: &GroupTask) -> String {
    let identity = task
        .mediainfo
        .as_ref()
        .and_then(resolve_identity)
        .or_else(|| resolve_identity(&task.task_media));
    let season = task
        .begin_season
        .map_or_else(|| "None".to_owned(), |s| s.to_string());
    let username = task.username.as_deref().unwrap_or_default();
    if let Some((source, id)) = identity {
        return format!("media:{source}:{id}:season:{season}:user:{username}");
    }
    if let Some(hash) = task.download_hash.as_deref().filter(|h| !h.is_empty()) {
        return format!("download:{hash}:user:{username}");
    }
    let source_path = task
        .fileitem
        .as_ref()
        .map(|f| f.path.clone().unwrap_or_else(|| "None".to_owned()))
        .unwrap_or_default();
    let parent = if source_path.is_empty() {
        String::new()
    } else {
        posix_parent(&source_path)
    };
    let path = if parent.is_empty() {
        source_path
    } else {
        parent
    };
    format!("path:{path}:user:{username}")
}

fn repr_opt(value: Option<&str>) -> String {
    value.map_or_else(|| "None".to_owned(), mp_config::str_repr)
}

/// `build_transfer_success_group_key`：按媒体身份、媒体目录、季和用户聚合成功通知，同一季的不同种子合并成一条；
/// 没有媒体身份时按种子或源目录隔离。
#[must_use]
pub fn build_transfer_success_group_key(task: &GroupTask, target_dir: Option<&FileRef>) -> String {
    let destination = match target_dir {
        Some(dir) => format!(
            "({}, {})",
            repr_opt(dir.storage.as_deref()),
            repr_opt(dir.path.as_deref())
        ),
        None => format!(
            "({}, {})",
            repr_opt(task.target_storage.as_deref()),
            mp_config::str_repr(
                &task
                    .target_path
                    .as_deref()
                    .map_or_else(|| "None".to_owned(), posix_normalize)
            )
        ),
    };
    let season = task
        .begin_season
        .map_or_else(|| "None".to_owned(), |s| s.to_string());
    let username = task.username.as_deref().unwrap_or_default();
    let identity = task
        .mediainfo
        .as_ref()
        .and_then(resolve_identity)
        .or_else(|| resolve_identity(&task.task_media));
    if let Some((source, id)) = identity {
        return format!("media:{source}:{id}:season:{season}:dest:{destination}:user:{username}");
    }
    let scope = format!("dest:{destination}:season:{season}:user:{username}");
    if let Some(hash) = task.download_hash.as_deref().filter(|h| !h.is_empty()) {
        return format!(
            "download:{}:{hash}:{scope}",
            task.downloader.as_deref().unwrap_or("None")
        );
    }
    let source_path = task
        .fileitem
        .as_ref()
        .map(|file| file.path.clone().unwrap_or_else(|| "None".to_owned()))
        .unwrap_or_default();
    let parent = if source_path.is_empty() {
        String::new()
    } else {
        posix_parent(&source_path)
    };
    format!(
        "path:{}:{parent}:{scope}",
        task.fileitem
            .as_ref()
            .and_then(|file| file.storage.as_deref())
            .unwrap_or("None")
    )
}

/// `episode.format_ranges`：带 `E` 前缀与顿号的连续区间。
#[must_use]
pub fn format_ranges(numbers: &[i64]) -> String {
    match numbers {
        [] => String::new(),
        [single] => format!("E{single:02}"),
        _ => {
            let mut sorted = numbers.to_vec();
            sorted.sort_unstable();
            let mut ranges = Vec::new();
            let mut start = sorted[0];
            let mut end = sorted[0];
            let push = |ranges: &mut Vec<String>, start: i64, end: i64| {
                ranges.push(if start == end {
                    format!("E{start:02}")
                } else {
                    format!("E{start:02}-E{end:02}")
                });
            };
            for &number in &sorted[1..] {
                if number == end + 1 {
                    end = number;
                    continue;
                }
                push(&mut ranges, start, end);
                start = number;
                end = number;
            }
            push(&mut ranges, start, end);
            ranges.join("、")
        }
    }
}

/// 一条逐任务成功结果的快照（`TransferSuccessNotification` 中合并用到的字段）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TransferSuccessNotification {
    /// `meta.episode_list`。
    pub episodes: Vec<i64>,
    /// `meta.season`。
    pub season: String,
    /// 是否为电视剧（`mediainfo.type == MediaType.TV`）。
    pub is_tv: bool,
    /// `transferinfo.file_list_new`。
    pub file_list_new: Option<Vec<String>>,
    /// `transferinfo.target_item.path`。
    pub target_path: Option<String>,
    /// `transferinfo.total_size`。
    pub total_size: Option<i64>,
    /// 剧集详情。
    pub episodes_info: Option<Value>,
    /// 本地用户名。
    pub username: Option<String>,
}

/// 合并后的成功通知（`send_transfer_message` 的参数；`meta`、`mediainfo` 取第一条）。
#[derive(Debug, Clone, PartialEq)]
pub struct SuccessMessage {
    /// 合并后的目标文件（保持首次出现顺序）。
    pub file_list_new: Vec<String>,
    /// 文件数。
    pub file_count: usize,
    /// 合并后的总大小。
    pub total_size: i64,
    /// 季集文本；电影为 `None`。
    pub season_episode: Option<String>,
    /// 第一条的剧集详情。
    pub episodes_info: Option<Value>,
    /// 第一条的用户名。
    pub username: Option<String>,
    /// 多个文件且配置了访问域名时的“查看整理记录”按钮。
    pub buttons: Option<Value>,
}

/// `_send_transfer_success_notifications` 的合并部分：真实目标文件与大小去重合并，季集按区间格式化。
#[must_use]
pub fn merge_success_notifications(
    notifications: &[TransferSuccessNotification],
    history_url: Option<&str>,
) -> Option<SuccessMessage> {
    let first = notifications.first()?;
    let mut files: Vec<(String, i64)> = Vec::new();
    for notice in notifications {
        let paths: Vec<String> = match notice.file_list_new.as_ref().filter(|l| !l.is_empty()) {
            Some(list) => list.clone(),
            None => notice
                .target_path
                .iter()
                .filter(|p| !p.is_empty())
                .cloned()
                .collect(),
        };
        let total = notice.total_size.unwrap_or(0);
        let divisor = i64::try_from(paths.len().max(1)).unwrap_or(i64::MAX);
        let (size, remainder) = (total.div_euclid(divisor), total.rem_euclid(divisor));
        for (index, path) in paths.into_iter().enumerate() {
            let value = size + i64::from(i64::try_from(index).unwrap_or(i64::MAX) < remainder);
            match files.iter_mut().find(|(p, _)| *p == path) {
                Some(entry) => entry.1 = value,
                None => files.push((path, value)),
            }
        }
    }
    let mut episodes: Vec<i64> = notifications
        .iter()
        .flat_map(|n| n.episodes.iter().copied())
        .collect();
    episodes.sort_unstable();
    episodes.dedup();
    let mut season_episode = first.is_tv.then(|| first.season.clone());
    if let Some(season) = season_episode.as_mut().filter(|s| !s.is_empty())
        && !episodes.is_empty()
    {
        *season = format!("{season} {}", format_ranges(&episodes));
    }
    let buttons = match history_url.filter(|u| !u.is_empty()) {
        Some(url) if files.len() > 1 => Some(json!([[{"text": "查看整理记录", "url": url}]])),
        _ => None,
    };
    Some(SuccessMessage {
        file_count: files.len(),
        total_size: files.iter().map(|(_, size)| size).sum(),
        file_list_new: files.into_iter().map(|(path, _)| path).collect(),
        season_episode,
        episodes_info: first.episodes_info.clone(),
        username: first.username.clone(),
        buttons,
    })
}

/// `build_failed_transfer_buttons`：失败通知的操作按钮。
///
/// `queue_status` 为历史在 AI 队列中的条目状态（未入队或读取失败时为 `None`）；已入队时第三个按钮
/// 提示“已进入 AI 队列”，否则在启用 AI 队列时提供“加入 AI 队列”。
#[must_use]
pub fn build_failed_transfer_buttons(
    history_id: Option<i64>,
    queue_status: Option<&str>,
    ai_queue_enabled: bool,
) -> Option<Value> {
    let history_id = history_id.filter(|id| *id != 0)?;
    let mut buttons = vec![
        json!({"text": "重试", "callback_data": format!("transfer_retry_{history_id}")}),
        json!({"text": "重新生成计划", "callback_data": format!("transfer_regenerate_{history_id}")}),
    ];
    let callback = format!("transfer_ai_queue_{history_id}");
    if queue_status.is_some_and(is_active_status) {
        buttons.push(json!({"text": "已进入 AI 队列", "callback_data": callback}));
    } else if ai_queue_enabled {
        buttons.push(json!({"text": "加入 AI 队列", "callback_data": callback}));
    }
    Some(Value::Array(vec![Value::Array(buttons)]))
}

/// 失败通知按钮的回调动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailedTransferAction {
    /// 重新整理。
    Retry,
    /// 重新生成计划。
    Regenerate,
    /// 加入 AI 队列（含旧通知的“智能助手接管”）。
    AiQueue,
}

impl FailedTransferAction {
    /// Python 动作名。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retry => "retry",
            Self::Regenerate => "regenerate",
            Self::AiQueue => "ai_queue",
        }
    }
}

/// `parse_failed_transfer_callback`：解析失败通知按钮回调；历史标识只接受 ASCII 十进制数字。
#[must_use]
pub fn parse_failed_transfer_callback(data: &str) -> Option<(FailedTransferAction, i64)> {
    const PREFIXES: [(&str, FailedTransferAction); 4] = [
        ("transfer_retry_", FailedTransferAction::Retry),
        ("transfer_regenerate_", FailedTransferAction::Regenerate),
        ("transfer_ai_queue_", FailedTransferAction::AiQueue),
        ("transfer_ai_retry_", FailedTransferAction::AiQueue),
    ];
    for (prefix, action) in PREFIXES {
        if let Some(rest) = data.strip_prefix(prefix)
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            return rest.parse().ok().map(|id| (action, id));
        }
    }
    None
}

/// 整理失败通知消息（`Message(mtype=MessageType.Manual, ...)` 的字段）。
#[derive(Debug, Clone, PartialEq)]
pub struct FailureMessage {
    /// 消息类型（“手动处理”）。
    pub mtype: &'static str,
    /// 标题。
    pub title: String,
    /// 正文。
    pub text: String,
    /// 图片。
    pub image: Option<String>,
    /// 接收用户。
    pub username: Option<String>,
    /// 链接（整理历史页）。
    pub link: Option<String>,
    /// 按钮。
    pub buttons: Option<Value>,
}

impl FailureMessage {
    /// 字段映射（契约与日志用）。
    #[must_use]
    pub fn to_map(&self) -> Map<String, Value> {
        let text = |value: &Option<String>| value.clone().map_or(Value::Null, Value::String);
        let mut out = Map::new();
        out.insert("mtype".into(), Value::String(self.mtype.to_owned()));
        out.insert("title".into(), Value::String(self.title.clone()));
        out.insert("text".into(), Value::String(self.text.clone()));
        out.insert("image".into(), text(&self.image));
        out.insert("username".into(), text(&self.username));
        out.insert("link".into(), text(&self.link));
        out.insert(
            "buttons".into(),
            self.buttons.clone().unwrap_or(Value::Null),
        );
        out
    }
}

/// `_send_transfer_failure_notifications` 的消息构造：单条使用失败按钮，多条使用“批量处理”链接。
///
/// `single_buttons` 为单条通知时 [`build_failed_transfer_buttons`] 的结果。
#[must_use]
pub fn build_failure_message(
    notifications: &[TransferFailureNotification],
    single_buttons: Option<Value>,
    history_url: Option<&str>,
) -> Option<FailureMessage> {
    let first = notifications.first()?;
    let (title, text) = render_transfer_failure_notification(notifications);
    let buttons = if notifications.len() == 1 {
        single_buttons
    } else {
        Some(json!([[{"text": "批量处理", "url": history_url}]]))
    };
    Some(FailureMessage {
        mtype: MESSAGE_TYPE_MANUAL,
        title,
        text,
        image: first.image.clone(),
        username: first.username.clone(),
        link: history_url.map(str::to_owned),
        buttons,
    })
}

/// 自动入队端口（`TransferAiQueueService.enqueue`）。
pub trait AiQueueEnqueue: Send + Sync {
    /// 把失败历史加入 AI 队列。
    fn enqueue<'a>(
        &'a self,
        history_id: i64,
        origin: &'a str,
    ) -> BoxFuture<'a, AiQueueResult<EnqueueResult>>;
}

impl AiQueueEnqueue for TransferAiQueueService {
    fn enqueue<'a>(
        &'a self,
        history_id: i64,
        origin: &'a str,
    ) -> BoxFuture<'a, AiQueueResult<EnqueueResult>> {
        Box::pin(TransferAiQueueService::enqueue(self, history_id, origin))
    }
}

/// 失败自动入队判断的输入（`_maybe_take_over_failed_transfer` 的参数）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TakeoverRequest {
    /// 刚提交的失败历史。
    pub history_id: i64,
    /// 对应持久任务。
    pub task_id: Option<String>,
    /// 本次失败原因。
    pub error: String,
    /// 已知失败阶段。
    pub failure_stage: Option<String>,
    /// 当前失败周期已消耗的次数。
    pub retry_count: i64,
}

/// `_maybe_take_over_failed_transfer`：新失败结算后把可修正的识别拒绝加入 AI 队列。
///
/// 只处理识别或规划阶段、且任务只有一个成功的规划拒绝步骤的失败；未启用、预算耗尽或没有持久任务时
/// 不读快照。返回是否已调用入队。
pub async fn maybe_take_over_failed_transfer(
    request: &TakeoverRequest,
    ai_queue_enabled: bool,
    max_failed_retries: i64,
    port: &dyn TransferExecutionPort,
    service: Option<&dyn AiQueueEnqueue>,
) -> AiQueueResult<bool> {
    let Some(task_id) = request.task_id.as_deref().filter(|t| !t.is_empty()) else {
        return Ok(false);
    };
    if !ai_queue_enabled || request.retry_count >= max_failed_retries {
        return Ok(false);
    }
    let stage = match request.failure_stage.as_deref().filter(|s| !s.is_empty()) {
        Some(stage) => stage.to_owned(),
        None => classify_transfer_failure(Some(&request.error), false)
            .stage
            .as_str()
            .to_owned(),
    };
    if stage != FailureStage::Recognition.as_str() && stage != FailureStage::Planning.as_str() {
        return Ok(false);
    }
    let Some(snapshot) = port.get_snapshot(task_id).await? else {
        return Ok(false);
    };
    let eligible = snapshot.state == STATE_FAILED
        && snapshot.terminal_history_id.map(i64::from) == Some(request.history_id)
        && i64::from(snapshot.retry_count) < max_failed_retries
        && matches!(
            snapshot.steps.as_slice(),
            [step] if step["phase"] == "planning"
                && step["kind"] == "reject"
                && step["state"] == "succeeded"
        );
    if !eligible {
        return Ok(false);
    }
    let Some(service) = service else {
        return Ok(false);
    };
    let result = service.enqueue(request.history_id, "auto").await?;
    tracing::info!(
        "整理失败自动入 AI 队列：history_id={} {}",
        request.history_id,
        result.message
    );
    Ok(true)
}
