//! 下载三主题的 Outbox 处理器（Python `app/startup/composition/outbox.py` 的 `download.added` 展开、
//! `dispatch_download_notification` 与 `dispatch_download_module`）。
//!
//! - `download.added`：按当时启用的广播处理器冻结逐处理器子投递（`event.handler.*`，派发随插件与事件系统登记）；
//! - `download.added.notification`：恢复已渲染的下载通知并经消息端口发送；
//! - `download.added.module`：校验并恢复下载后处理快照（`restore_download_processing`）；Python 已没有模块实现
//!   `download_added`，处理即完成，用于认领 Python 版留下的这类消息。

use std::sync::Arc;

use base64::Engine as _;
use mp_outbox::{
    ClaimedOutboxMessage, DOWNLOAD_ADDED_TOPIC, DOWNLOAD_MODULE_TOPIC, DOWNLOAD_NOTIFICATION_TOPIC,
    HandlerFailure, HandlerRegistry, OutboxStore, event_handler_intents, handler,
};
use mp_runtime::clock::{Clock, truncate_micros};
use mp_runtime::event::{EventBus, EventType};
use serde_json::{Map, Value};

use super::DownloadMessenger;
use super::message::NotificationMessage;

/// 已启用广播处理器的来源。
pub type HandlerIds = Arc<dyn Fn(EventType) -> Result<Vec<String>, String> + Send + Sync>;

/// 由事件总线读取已启用的广播处理器。
#[must_use]
pub fn bus_handler_ids(bus: EventBus) -> HandlerIds {
    Arc::new(move |event_type| {
        bus.broadcast_handler_ids(event_type)
            .map_err(|e| e.to_string())
    })
}

/// 下载三主题处理器。
#[derive(Clone)]
pub struct DownloadOutboxHandlers {
    store: Arc<OutboxStore>,
    handler_ids: HandlerIds,
    messenger: Arc<dyn DownloadMessenger>,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for DownloadOutboxHandlers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloadOutboxHandlers")
            .finish_non_exhaustive()
    }
}

/// `restore_download_processing` 的校验：快照缺字段或类型不对时出错（Python `ValueError`）。
///
/// # Errors
///
/// 快照无法安全重放。
pub fn validate_download_processing(payload: &Map<String, Value>) -> Result<(), String> {
    let snapshot_context = payload.get("context");
    let torrent_content = payload.get("torrent_content");
    if !matches!(snapshot_context, Some(Value::Object(_)))
        || !matches!(torrent_content, Some(Value::Object(_)))
    {
        return Err("下载后处理快照缺少 context 或 torrent_content".into());
    }
    match payload.get("download_dir") {
        Some(Value::String(dir)) if !dir.is_empty() => {}
        _ => return Err("下载后处理快照缺少 download_dir".into()),
    }
    if !matches!(
        payload.get("download_hash"),
        None | Some(Value::Null | Value::String(_))
    ) {
        return Err("下载后处理快照的 download_hash 无效".into());
    }
    if !matches!(
        payload.get("downloader"),
        None | Some(Value::Null | Value::String(_))
    ) {
        return Err("下载后处理快照的 downloader 无效".into());
    }
    let torrent_content = torrent_content
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(Value::String(value)) = torrent_content.get("value") else {
        return Err("下载后处理快照的 torrent_content 无效".into());
    };
    match torrent_content.get("kind").and_then(Value::as_str) {
        Some("bytes") => base64::engine::general_purpose::STANDARD
            .decode(value.as_bytes())
            .map(|_| ())
            .map_err(|_| "下载后处理快照的种子字节无效".into()),
        Some("text") => Ok(()),
        _ => Err("下载后处理快照的 torrent_content 类型无效".into()),
    }
}

impl DownloadOutboxHandlers {
    /// 装配处理器依赖。
    #[must_use]
    pub fn new(
        store: Arc<OutboxStore>,
        handler_ids: HandlerIds,
        messenger: Arc<dyn DownloadMessenger>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            store,
            handler_ids,
            messenger,
            clock,
        }
    }

    /// 展开 `download.added` 父事件（`_stage_event_handlers`）。
    ///
    /// # Errors
    ///
    /// 读取处理器或冻结子投递失败。
    pub async fn stage_event_handlers(
        &self,
        message: &ClaimedOutboxMessage,
    ) -> Result<(), HandlerFailure> {
        let ids = (self.handler_ids)(EventType::DownloadAdded).map_err(HandlerFailure::Error)?;
        let intents = event_handler_intents(EventType::DownloadAdded, message, &ids);
        let now = truncate_micros(self.clock.now());
        self.store.stage_fanout(message, &intents, now).await?;
        Ok(())
    }

    /// 恢复并发送下载通知（`dispatch_download_notification`）。
    ///
    /// # Errors
    ///
    /// 快照格式无效。
    pub async fn dispatch_notification(
        &self,
        message: &ClaimedOutboxMessage,
    ) -> Result<(), HandlerFailure> {
        let snapshot = match message.payload.get("message") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(value) if !mp_media::text::truthy(Some(value)) => Map::new(),
            Some(_) => return Err(HandlerFailure::error("下载通知快照格式无效")),
        };
        self.messenger
            .post_message(NotificationMessage::from_snapshot(&snapshot))
            .await;
        Ok(())
    }

    /// 恢复下载后处理（`dispatch_download_module`）：校验快照后完成。
    ///
    /// # Errors
    ///
    /// 快照无法安全重放。
    pub fn dispatch_module(message: &ClaimedOutboxMessage) -> Result<(), HandlerFailure> {
        validate_download_processing(&message.payload).map_err(HandlerFailure::Error)
    }

    /// 登记三个下载主题。
    #[must_use]
    pub fn register(&self, registry: HandlerRegistry) -> HandlerRegistry {
        let this = self.clone();
        let registry = registry.with_topic(
            DOWNLOAD_ADDED_TOPIC,
            handler(move |message: ClaimedOutboxMessage| {
                let this = this.clone();
                async move { this.stage_event_handlers(&message).await }
            }),
        );
        let this = self.clone();
        let registry = registry.with_topic(
            DOWNLOAD_NOTIFICATION_TOPIC,
            handler(move |message: ClaimedOutboxMessage| {
                let this = this.clone();
                async move { this.dispatch_notification(&message).await }
            }),
        );
        registry.with_topic(
            DOWNLOAD_MODULE_TOPIC,
            handler(|message: ClaimedOutboxMessage| async move { Self::dispatch_module(&message) }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn processing_snapshot_validation() {
        let mut payload = json!({
            "context": {}, "download_dir": "/d", "torrent_content": {"kind": "text", "value": "magnet:?"},
            "download_hash": "a", "downloader": null
        })
        .as_object()
        .cloned()
        .unwrap();
        assert!(validate_download_processing(&payload).is_ok());
        payload.insert(
            "torrent_content".into(),
            json!({"kind": "bytes", "value": "!!"}),
        );
        assert!(validate_download_processing(&payload).is_err());
        payload.insert(
            "torrent_content".into(),
            json!({"kind": "bytes", "value": "YWJj"}),
        );
        assert!(validate_download_processing(&payload).is_ok());
        payload.insert("download_dir".into(), json!(""));
        assert!(validate_download_processing(&payload).is_err());
    }
}
