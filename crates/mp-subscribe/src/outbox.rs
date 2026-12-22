//! 订阅六主题的 Outbox 处理器（Python `app/startup/composition/outbox.py`）。
//!
//! - `subscribe.added`、`subscribe.modified`、`subscribe.deleted`、`subscribe.complete`：按当时启用的广播
//!   处理器冻结逐处理器子投递（`event.handler.*`，派发随插件与事件系统登记）；
//! - `subscribe.added.notification`、`subscribe.complete.notification`：恢复提交前渲染的通知快照并经消息端口发送。

use std::sync::Arc;

use mp_download::submission::DownloadMessenger;
use mp_download::submission::message::NotificationMessage;
use mp_download::submission::outbox::HandlerIds;
use mp_media::text::truthy;
use mp_outbox::{
    ClaimedOutboxMessage, HandlerFailure, HandlerRegistry, OutboxStore,
    SUBSCRIBE_ADDED_NOTIFICATION_TOPIC, SUBSCRIBE_ADDED_TOPIC,
    SUBSCRIBE_COMPLETED_NOTIFICATION_TOPIC, SUBSCRIBE_COMPLETED_TOPIC, SUBSCRIBE_DELETED_TOPIC,
    SUBSCRIBE_MODIFIED_TOPIC, event_handler_intents, handler,
};
use mp_runtime::clock::{Clock, truncate_micros};
use mp_runtime::event::EventType;
use serde_json::{Map, Value};

/// 订阅主题处理器。
#[derive(Clone)]
pub struct SubscribeOutboxHandlers {
    store: Arc<OutboxStore>,
    handler_ids: HandlerIds,
    messenger: Arc<dyn DownloadMessenger>,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for SubscribeOutboxHandlers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscribeOutboxHandlers")
            .finish_non_exhaustive()
    }
}

impl SubscribeOutboxHandlers {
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

    /// 展开订阅事件的父消息（`_stage_event_handlers`）。
    ///
    /// # Errors
    ///
    /// 读取处理器或冻结子投递失败。
    pub async fn stage_event_handlers(
        &self,
        kind: EventType,
        message: &ClaimedOutboxMessage,
    ) -> Result<(), HandlerFailure> {
        let ids = (self.handler_ids)(kind).map_err(HandlerFailure::Error)?;
        let intents = event_handler_intents(kind, message, &ids);
        let now = truncate_micros(self.clock.now());
        self.store.stage_fanout(message, &intents, now).await?;
        Ok(())
    }

    /// 恢复并发送订阅通知（`dispatch_subscribe_added_notification`、`dispatch_subscribe_notification`）。
    ///
    /// # Errors
    ///
    /// 快照格式无效。
    pub async fn dispatch_notification(
        &self,
        label: &str,
        message: &ClaimedOutboxMessage,
    ) -> Result<(), HandlerFailure> {
        let snapshot = match message.payload.get("message") {
            Some(Value::Object(map)) => map.clone(),
            value if !truthy(value) => Map::new(),
            _ => {
                return Err(HandlerFailure::error(format!("{label}通知快照格式无效")));
            }
        };
        self.messenger
            .post_message(NotificationMessage::from_snapshot(&snapshot))
            .await;
        Ok(())
    }

    /// 登记六个订阅主题。
    #[must_use]
    pub fn register(&self, mut registry: HandlerRegistry) -> HandlerRegistry {
        for (topic, kind) in [
            (SUBSCRIBE_ADDED_TOPIC, EventType::SubscribeAdded),
            (SUBSCRIBE_MODIFIED_TOPIC, EventType::SubscribeModified),
            (SUBSCRIBE_DELETED_TOPIC, EventType::SubscribeDeleted),
            (SUBSCRIBE_COMPLETED_TOPIC, EventType::SubscribeComplete),
        ] {
            let this = self.clone();
            registry = registry.with_topic(
                topic,
                handler(move |message: ClaimedOutboxMessage| {
                    let this = this.clone();
                    async move { this.stage_event_handlers(kind, &message).await }
                }),
            );
        }
        for (topic, label) in [
            (SUBSCRIBE_ADDED_NOTIFICATION_TOPIC, "订阅新增"),
            (SUBSCRIBE_COMPLETED_NOTIFICATION_TOPIC, "订阅完成"),
        ] {
            let this = self.clone();
            registry = registry.with_topic(
                topic,
                handler(move |message: ClaimedOutboxMessage| {
                    let this = this.clone();
                    async move { this.dispatch_notification(label, &message).await }
                }),
            );
        }
        registry
    }
}
