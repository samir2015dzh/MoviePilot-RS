//! 持久事件的逐处理器展开（Python `app/startup/composition/outbox.py` 的 `_stage_event_handlers`）。
//!
//! 父事件消息被认领后，按当时启用的广播处理器快照生成子投递记录，每个处理器一个独立主题，
//! 慢处理器只阻塞自己的主题。子记录的键、主题与载荷与 Python 版逐字节一致，双方可以互相恢复。

use mp_runtime::event::EventType;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::model::{ClaimedOutboxMessage, EVENT_HANDLER_TOPIC_PREFIX, OutboxIntent};

/// 小写十六进制 SHA-256。
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// 一个处理器的投递意图：键 `event.handler:{sha256(event_key + "\0" + handler_id)}`，
/// 主题 `event.handler.{sha256(handler_id)}`。
#[must_use]
pub fn event_handler_intent(
    event_type: EventType,
    message: &ClaimedOutboxMessage,
    handler_id: &str,
) -> OutboxIntent {
    let handler_digest = sha256_hex(handler_id.as_bytes());
    let delivery_digest = sha256_hex(format!("{}\0{handler_id}", message.event_key).as_bytes());
    let mut payload = Map::new();
    payload.insert(
        "event_type".into(),
        Value::String(event_type.value().into()),
    );
    payload.insert("event_key".into(), Value::String(message.event_key.clone()));
    payload.insert("handler_id".into(), Value::String(handler_id.into()));
    payload.insert(
        "event_payload".into(),
        Value::Object(message.payload.clone()),
    );
    OutboxIntent::new(
        format!("event.handler:{delivery_digest}"),
        format!("{EVENT_HANDLER_TOPIC_PREFIX}{handler_digest}"),
        payload,
    )
}

/// 按处理器标识列表生成全部投递意图（顺序与列表一致）。
#[must_use]
pub fn event_handler_intents(
    event_type: EventType,
    message: &ClaimedOutboxMessage,
    handler_ids: &[String],
) -> Vec<OutboxIntent> {
    handler_ids
        .iter()
        .map(|id| event_handler_intent(event_type, message, id))
        .collect()
}
