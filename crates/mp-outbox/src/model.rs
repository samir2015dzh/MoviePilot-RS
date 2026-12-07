//! 主题常量、意图与已认领消息（Python `app/application/outbox.py` 的契约部分）。

use mp_runtime::event::EventType;
use serde_json::{Map, Value};

/// 订阅新增。
pub const SUBSCRIBE_ADDED_TOPIC: &str = "subscribe.added";
/// 订阅修改。
pub const SUBSCRIBE_MODIFIED_TOPIC: &str = "subscribe.modified";
/// 订阅删除。
pub const SUBSCRIBE_DELETED_TOPIC: &str = "subscribe.deleted";
/// 订阅完成。
pub const SUBSCRIBE_COMPLETED_TOPIC: &str = "subscribe.complete";
/// 下载添加。
pub const DOWNLOAD_ADDED_TOPIC: &str = "download.added";
/// 下载通知。
pub const DOWNLOAD_NOTIFICATION_TOPIC: &str = "download.added.notification";
/// 下载模块后处理。
pub const DOWNLOAD_MODULE_TOPIC: &str = "download.added.module";
/// 整理完成。
pub const TRANSFER_COMPLETED_TOPIC: &str = "transfer.completed";
/// 整理失败。
pub const TRANSFER_FAILED_TOPIC: &str = "transfer.failed";
/// 字幕整理完成。
pub const SUBTITLE_TRANSFER_COMPLETED_TOPIC: &str = "transfer.subtitle.completed";
/// 字幕整理失败。
pub const SUBTITLE_TRANSFER_FAILED_TOPIC: &str = "transfer.subtitle.failed";
/// 音频整理完成。
pub const AUDIO_TRANSFER_COMPLETED_TOPIC: &str = "transfer.audio.completed";
/// 音频整理失败。
pub const AUDIO_TRANSFER_FAILED_TOPIC: &str = "transfer.audio.failed";
/// 订阅新增通知。
pub const SUBSCRIBE_ADDED_NOTIFICATION_TOPIC: &str = "subscribe.added.notification";
/// 订阅完成通知。
pub const SUBSCRIBE_COMPLETED_NOTIFICATION_TOPIC: &str = "subscribe.complete.notification";
/// 出站 webhook 投递（Python `WEBHOOK_DELIVERY_TOPIC`）。
pub const WEBHOOK_DELIVERY_TOPIC: &str = "webhook.delivery";
/// 逐处理器投递记录的主题前缀。
pub const EVENT_HANDLER_TOPIC_PREFIX: &str = "event.handler.";
/// 父消息已展开的标记字段。
pub const EVENT_FANOUT_COMPLETE_FIELD: &str = "__mp_event_fanout_complete";
/// 租约秒数。
pub const OUTBOX_LEASE_SECONDS: i64 = 60;
/// 跨主题并行上限。
pub const OUTBOX_MAX_INFLIGHT_TOPICS: usize = 20;
/// 默认最大尝试次数（第 5 次失败进入死信）。
pub const OUTBOX_MAX_ATTEMPTS: i32 = 5;
/// `last_error` 保留的字符数。
pub const LAST_ERROR_MAX_CHARS: usize = 4000;

/// 必须持久化的事件及其主题（Python `DURABLE_EVENT_TOPICS`，顺序一致）。
pub const DURABLE_EVENT_TOPICS: &[(EventType, &str)] = &[
    (EventType::SubscribeAdded, SUBSCRIBE_ADDED_TOPIC),
    (EventType::SubscribeModified, SUBSCRIBE_MODIFIED_TOPIC),
    (EventType::SubscribeDeleted, SUBSCRIBE_DELETED_TOPIC),
    (EventType::SubscribeComplete, SUBSCRIBE_COMPLETED_TOPIC),
    (EventType::DownloadAdded, DOWNLOAD_ADDED_TOPIC),
    (EventType::TransferComplete, TRANSFER_COMPLETED_TOPIC),
    (EventType::TransferFailed, TRANSFER_FAILED_TOPIC),
    (
        EventType::SubtitleTransferComplete,
        SUBTITLE_TRANSFER_COMPLETED_TOPIC,
    ),
    (
        EventType::SubtitleTransferFailed,
        SUBTITLE_TRANSFER_FAILED_TOPIC,
    ),
    (
        EventType::AudioTransferComplete,
        AUDIO_TRANSFER_COMPLETED_TOPIC,
    ),
    (EventType::AudioTransferFailed, AUDIO_TRANSFER_FAILED_TOPIC),
];

/// 派发器必须具备处理器的主题（Python `REQUIRED_OUTBOX_TOPICS`），按字母序。
#[must_use]
pub fn required_outbox_topics() -> Vec<&'static str> {
    let mut topics: Vec<&'static str> = DURABLE_EVENT_TOPICS.iter().map(|(_, t)| *t).collect();
    topics.push(DOWNLOAD_NOTIFICATION_TOPIC);
    topics.push(DOWNLOAD_MODULE_TOPIC);
    topics.sort_unstable();
    topics
}

/// 事件的持久化主题（Python `durable_event_topic`）。
///
/// # Errors
///
/// 事件未登记时返回 `事件 X 未登记 durable topic`。
pub fn durable_event_topic(event_type: EventType) -> Result<&'static str, String> {
    DURABLE_EVENT_TOPICS
        .iter()
        .find(|(t, _)| *t == event_type)
        .map(|(_, topic)| *topic)
        .ok_or_else(|| format!("事件 {} 未登记 durable topic", event_type.name()))
}

/// 与业务事务一起暂存的副作用意图（Python `OutboxIntent`）。
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxIntent {
    /// 稳定幂等键（表内唯一）。
    pub event_key: String,
    /// 主题。
    pub topic: String,
    /// 载荷（对象）。
    pub payload: Map<String, Value>,
    /// 载荷版本。
    pub payload_version: i32,
}

impl OutboxIntent {
    /// 版本 1 的意图。
    #[must_use]
    pub fn new(
        event_key: impl Into<String>,
        topic: impl Into<String>,
        payload: Map<String, Value>,
    ) -> Self {
        Self {
            event_key: event_key.into(),
            topic: topic.into(),
            payload,
            payload_version: 1,
        }
    }
}

/// 已取得租约的消息（Python `ClaimedOutboxMessage`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedOutboxMessage {
    /// 主键。
    pub message_id: i64,
    /// 幂等键。
    pub event_key: String,
    /// 主题。
    pub topic: String,
    /// 载荷。
    pub payload: Map<String, Value>,
    /// 载荷版本。
    pub payload_version: i32,
    /// 本次认领序号；续租与结算必须携带。
    pub attempt: i32,
}

/// Outbox 错误。
#[derive(Debug, thiserror::Error)]
pub enum OutboxError {
    /// 认领序号已失效（Python `OutboxLeaseLostError`）。
    #[error("{0}")]
    LeaseLost(String),
    /// 数据库错误。
    #[error("{0}")]
    Db(#[from] sqlx::Error),
    /// 库中载荷不是 JSON 对象。
    #[error("Outbox {id} 载荷不是 JSON 对象")]
    InvalidPayload {
        /// 消息主键。
        id: i64,
    },
    /// 同一事务暂存了重复的事件键。
    #[error("同一事务不能暂存重复的 outbox event key")]
    DuplicateEventKey,
}
