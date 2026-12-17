//! 整理结果 Outbox 主题处理器（Python `app/startup/composition/outbox.py` 的 `_stage_event_handlers`
//! 与 `_dispatch_webhook`，以及 `app/application/transfer/aiqueue.py` 的 `transfer_failed_webhook_data`）。
//!
//! `transfer.*` 父主题被认领后，按当时启用的广播处理器冻结逐处理器子投递；`transfer.failed` 在配置了
//! 出站 webhook 时一并冻结一条 `webhook.delivery`。`webhook.delivery` 投递时才读取地址与密钥并签名，
//! 失败抛出不含地址的错误进入有限重试。

use std::sync::{Arc, RwLock};

use jiff::Timestamp;
use mp_outbox::{
    AUDIO_TRANSFER_COMPLETED_TOPIC, AUDIO_TRANSFER_FAILED_TOPIC, ClaimedOutboxMessage,
    HandlerFailure, HandlerRegistry, OutboxError, OutboxIntent, OutboxStore,
    SUBTITLE_TRANSFER_COMPLETED_TOPIC, SUBTITLE_TRANSFER_FAILED_TOPIC, TRANSFER_COMPLETED_TOPIC,
    TRANSFER_FAILED_TOPIC, WEBHOOK_DELIVERY_TOPIC, WEBHOOK_EVENT_TRANSFER_FAILED, WebhookConfig,
    WebhookTransport, build_webhook_intent, deliver_webhook, event_handler_intents, handler,
};
use mp_runtime::clock::{Clock, truncate_micros};
use mp_runtime::event::{BoxFuture, EventBus, EventType};
use mp_runtime::progress::truthy;
use serde_json::{Map, Value};

/// 本模块处理的整理结果父主题与对应事件。
pub const TRANSFER_EVENT_TOPICS: [(EventType, &str); 6] = [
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

fn section<'a>(payload: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    payload.get(key).and_then(Value::as_object)
}

fn get(map: Option<&Map<String, Value>>, key: &str) -> Value {
    map.and_then(|m| m.get(key)).cloned().unwrap_or(Value::Null)
}

/// Python `a or b`。
fn or(a: Value, b: Value) -> Value {
    if truthy(&a) { a } else { b }
}

/// `transfer_failed_webhook_data`：从 `TransferFailed` 的 Outbox 快照中只提取定位与原因字段。
#[must_use]
pub fn transfer_failed_webhook_data(payload: &Map<String, Value>) -> Map<String, Value> {
    let fileitem = section(payload, "fileitem");
    let meta = section(payload, "meta");
    let mediainfo = section(payload, "mediainfo");
    let transferinfo = section(payload, "transferinfo");
    let media_type = get(mediainfo, "type");
    let mut file = Map::new();
    for key in ["storage", "path", "name", "size"] {
        file.insert(key.into(), get(fileitem, key));
    }
    let mut media = Map::new();
    media.insert(
        "title".into(),
        or(get(mediainfo, "title"), get(meta, "name")),
    );
    media.insert("year".into(), or(get(mediainfo, "year"), get(meta, "year")));
    media.insert(
        "type".into(),
        if media_type.is_string() {
            media_type
        } else {
            Value::Null
        },
    );
    media.insert("tmdb_id".into(), get(mediainfo, "tmdb_id"));
    media.insert("douban_id".into(), get(mediainfo, "douban_id"));
    media.insert("season_episode".into(), get(meta, "season_episode"));
    let root = Some(payload);
    let mut out = Map::new();
    out.insert("history_id".into(), get(root, "transfer_history_id"));
    out.insert("download_hash".into(), get(root, "download_hash"));
    out.insert("downloader".into(), get(root, "downloader"));
    out.insert("file".into(), Value::Object(file));
    out.insert("media".into(), Value::Object(media));
    out.insert("error".into(), get(transferinfo, "message"));
    out.insert("failure_stage".into(), get(transferinfo, "failure_stage"));
    out
}

/// 父主题展开后要冻结的全部意图：逐处理器子投递，`transfer.failed` 在启用 webhook 时追加一条投递。
#[must_use]
pub fn transfer_fanout_intents(
    event_type: EventType,
    message: &ClaimedOutboxMessage,
    handler_ids: &[String],
    webhook_enabled: bool,
    now: Timestamp,
) -> Vec<OutboxIntent> {
    let mut intents = event_handler_intents(event_type, message, handler_ids);
    if event_type == EventType::TransferFailed && webhook_enabled {
        intents.push(build_webhook_intent(
            WEBHOOK_EVENT_TRANSFER_FAILED,
            &message.event_key,
            transfer_failed_webhook_data(&message.payload),
            now,
        ));
    }
    intents
}

/// 冻结父事件展开结果的存储（生产为 [`OutboxStore::stage_fanout`]）。
pub trait FanoutStore: Send + Sync {
    /// 以认领凭证原子写入子投递并标记父事件展开完成。
    fn stage_fanout<'a>(
        &'a self,
        message: &'a ClaimedOutboxMessage,
        intents: &'a [OutboxIntent],
        now: Timestamp,
    ) -> BoxFuture<'a, Result<(), OutboxError>>;
}

impl FanoutStore for OutboxStore {
    fn stage_fanout<'a>(
        &'a self,
        message: &'a ClaimedOutboxMessage,
        intents: &'a [OutboxIntent],
        now: Timestamp,
    ) -> BoxFuture<'a, Result<(), OutboxError>> {
        Box::pin(OutboxStore::stage_fanout(self, message, intents, now))
    }
}

/// 已启用广播处理器的来源（生产为 [`EventBus::broadcast_handler_ids`]）。
pub trait HandlerIdSource: Send + Sync {
    /// 事件当前启用的广播处理器标识。
    fn broadcast_handler_ids(&self, event_type: EventType) -> Result<Vec<String>, String>;
}

impl HandlerIdSource for EventBus {
    fn broadcast_handler_ids(&self, event_type: EventType) -> Result<Vec<String>, String> {
        EventBus::broadcast_handler_ids(self, event_type).map_err(|e| e.to_string())
    }
}

/// 当前出站 webhook 配置的来源。
pub type WebhookConfigSource = Arc<dyn Fn() -> Option<WebhookConfig> + Send + Sync>;

/// 从共享运行配置读取 webhook 配置（`current_webhook_config`）。
#[must_use]
pub fn webhook_config_from(settings: Arc<RwLock<mp_config::Settings>>) -> WebhookConfigSource {
    Arc::new(move || {
        let settings = settings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        WebhookConfig::from_settings(&settings)
    })
}

/// 整理结果主题与 webhook 投递处理器。
#[derive(Clone)]
pub struct TransferOutboxHandlers {
    store: Arc<dyn FanoutStore>,
    handler_ids: Arc<dyn HandlerIdSource>,
    webhook: WebhookConfigSource,
    transport: Arc<dyn WebhookTransport>,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for TransferOutboxHandlers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferOutboxHandlers")
            .finish_non_exhaustive()
    }
}

impl TransferOutboxHandlers {
    /// 装配处理器依赖。
    #[must_use]
    pub fn new(
        store: Arc<dyn FanoutStore>,
        handler_ids: Arc<dyn HandlerIdSource>,
        webhook: WebhookConfigSource,
        transport: Arc<dyn WebhookTransport>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            store,
            handler_ids,
            webhook,
            transport,
            clock,
        }
    }

    /// 展开一条整理结果父事件（`_stage_event_handlers`）。
    pub async fn stage_event_handlers(
        &self,
        event_type: EventType,
        message: &ClaimedOutboxMessage,
    ) -> Result<(), HandlerFailure> {
        let handler_ids = self
            .handler_ids
            .broadcast_handler_ids(event_type)
            .map_err(HandlerFailure::Error)?;
        let webhook_enabled = event_type == EventType::TransferFailed && (self.webhook)().is_some();
        let now = truncate_micros(self.clock.now());
        let intents =
            transfer_fanout_intents(event_type, message, &handler_ids, webhook_enabled, now);
        self.store.stage_fanout(message, &intents, now).await?;
        Ok(())
    }

    /// 签名并投递一条出站 webhook（`_dispatch_webhook`）；未配置地址时丢弃。
    pub async fn dispatch_webhook(
        &self,
        message: &ClaimedOutboxMessage,
    ) -> Result<(), HandlerFailure> {
        let config = (self.webhook)();
        deliver_webhook(
            &message.payload,
            config.as_ref(),
            self.transport.as_ref(),
            self.clock.now().as_second(),
        )
        .await
        .map_err(|e| HandlerFailure::Error(e.0))?;
        Ok(())
    }

    /// 登记六个整理结果父主题与 `webhook.delivery`。
    #[must_use]
    pub fn register(&self, registry: HandlerRegistry) -> HandlerRegistry {
        let mut registry = registry;
        for (event_type, topic) in TRANSFER_EVENT_TOPICS {
            let this = self.clone();
            registry = registry.with_topic(
                topic,
                handler(move |message: ClaimedOutboxMessage| {
                    let this = this.clone();
                    async move { this.stage_event_handlers(event_type, &message).await }
                }),
            );
        }
        let this = self.clone();
        registry.with_topic(
            WEBHOOK_DELIVERY_TOPIC,
            handler(move |message: ClaimedOutboxMessage| {
                let this = this.clone();
                async move { this.dispatch_webhook(&message).await }
            }),
        )
    }
}
