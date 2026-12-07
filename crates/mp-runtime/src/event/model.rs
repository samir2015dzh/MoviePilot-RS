//! 事件对象、载荷模型登记与只读快照（Python `Event`、`validate_event_payload`、
//! `app/runtime/event/snapshot.py`）。

use std::collections::HashMap;
use std::fmt;
use std::fmt::Write as _;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tracing::warn;

use super::contracts::event_contract;
use super::types::EventKind;

/// 默认事件优先级（Python `DEFAULT_EVENT_PRIORITY`）。
pub const DEFAULT_EVENT_PRIORITY: i64 = 10;

/// 载荷模型的校验函数：成功返回规整后的载荷，失败返回错误条数等不含原始输入的描述。
pub type PayloadValidator = Arc<dyn Fn(&Value) -> Result<Value, String> + Send + Sync>;

fn models() -> &'static RwLock<HashMap<&'static str, PayloadValidator>> {
    static MODELS: OnceLock<RwLock<HashMap<&'static str, PayloadValidator>>> = OnceLock::new();
    MODELS.get_or_init(RwLock::default)
}

/// 按模型名登记载荷校验（对应 Python 的 pydantic 模型）。后续工单移植具体载荷时调用。
pub struct PayloadModels;

impl PayloadModels {
    /// 登记或替换一个模型名的校验函数。
    pub fn register(name: &'static str, validator: PayloadValidator) {
        models()
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name, validator);
    }

    /// 用 serde 类型登记：能反序列化即视为通过，快照为重新序列化后的值。
    pub fn register_type<T: Serialize + DeserializeOwned + 'static>(name: &'static str) {
        Self::register(
            name,
            Arc::new(move |value| {
                let parsed: T = serde_json::from_value(value.clone()).map_err(|e| {
                    // 与 Python `describe_event_validation_error` 一样不回显输入内容。
                    let _ = e;
                    format!("{name}: 1 validation error(s)")
                })?;
                serde_json::to_value(parsed).map_err(|_| format!("{name}: ValueError"))
            }),
        );
    }

    /// 撤销登记。
    pub fn unregister(name: &str) {
        models()
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name);
    }

    fn get(name: &str) -> Option<PayloadValidator> {
        models()
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned()
    }
}

/// 发送边界的契约诊断（Python `validate_event_payload`）：只诊断已登记模型，不改变载荷。
#[must_use]
pub fn validate_event_payload(kind: &EventKind, payload: &Value) -> Vec<String> {
    let Some(contract) = event_contract(kind) else {
        return Vec::new();
    };
    if payload.is_null() {
        return Vec::new();
    }
    [contract.input_model, contract.output_model]
        .into_iter()
        .flatten()
        .filter_map(|name| PayloadModels::get(name).and_then(|validate| validate(payload).err()))
        .collect()
}

/// 生成随机 UUID4 文本（Python `str(uuid.uuid4())`）。
///
/// # Panics
///
/// 系统随机源不可用时 panic（与 Python `os.urandom` 抛错一致，属于不可恢复的环境故障）。
#[must_use]
pub fn uuid4() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("系统随机源不可用");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().fold(String::with_capacity(32), |mut acc, b| {
        let _ = write!(acc, "{b:02x}");
        acc
    });
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// 事件对象（Python `app.runtime.events.Event`）。
#[derive(Clone)]
pub struct Event {
    /// 事件 ID（UUID4）。
    pub event_id: String,
    /// 事件类型。
    pub event_type: EventKind,
    /// 事件数据；未提供时为空对象（Python 插件 ABI 是 dict）。
    pub event_data: Value,
    /// 优先级，数值越小越先处理。
    pub priority: i64,
    /// 生产事件时固化的请求关联 ID。
    pub correlation_id: Option<String>,
}

impl Event {
    /// 创建事件：归一化类型、诊断载荷契约（不一致只告警）、取当前关联 ID。
    #[must_use]
    pub fn new(
        event_type: impl Into<EventKind>,
        event_data: Option<Value>,
        priority: Option<i64>,
    ) -> Self {
        Self::with_correlation(event_type, event_data, priority, None)
    }

    /// 创建事件并指定关联 ID；未指定时取当前上下文的关联 ID。
    #[must_use]
    pub fn with_correlation(
        event_type: impl Into<EventKind>,
        event_data: Option<Value>,
        priority: Option<i64>,
        correlation_id: Option<String>,
    ) -> Self {
        let event_type = match event_type.into() {
            EventKind::Custom(value) => EventKind::normalize(&value),
            other => other,
        };
        let event_data = match event_data {
            None | Some(Value::Null) => Value::Object(Map::new()),
            Some(Value::Object(map)) if map.is_empty() => Value::Object(Map::new()),
            Some(value) => value,
        };
        let problems = validate_event_payload(&event_type, &event_data);
        if !problems.is_empty() {
            warn!(
                "事件 {} payload 与登记契约不一致：{}；当前保留旧 payload 继续投递",
                event_type.value(),
                problems.join("; ")
            );
        }
        Self {
            event_id: uuid4(),
            event_type,
            event_data,
            priority: priority.unwrap_or(DEFAULT_EVENT_PRIORITY),
            correlation_id: correlation_id.or_else(mp_log::current_correlation_id),
        }
    }

    /// 插件可安全读取的类型化快照（Python `Event.snapshot`）。
    #[must_use]
    pub fn snapshot(&self) -> EventPayloadSnapshot {
        snapshot_event_data(&self.event_type, &self.event_data)
    }

    /// 载荷中的持久化幂等键（Outbox 事件载荷的 `idempotency_key`）。
    #[must_use]
    pub fn idempotency_key(&self) -> Option<&str> {
        self.event_data
            .get("idempotency_key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }
}

impl fmt::Debug for Event {
    /// 与 Python `Event.__repr__` 相同：`<Broadcast Event: plugin.reload, ID: ..., Priority: 10>`。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "<{}: {}, ID: {}, Priority: {}>",
            self.event_type.kind_label(),
            self.event_type.value(),
            self.event_id,
            self.priority
        )
    }
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

/// 原始载荷及按登记契约解析出的独立快照（Python `EventPayloadSnapshot`）。
#[derive(Debug, Clone, PartialEq)]
pub struct EventPayloadSnapshot {
    /// 事件类型。
    pub event_type: EventKind,
    /// 原始载荷。
    pub raw: Value,
    /// 完整载荷模型的快照；未声明、未登记校验或失败时为 `None`。
    pub payload: Option<Value>,
    /// 链式输入模型的快照。
    pub input: Option<Value>,
    /// 链式输出模型的快照。
    pub output: Option<Value>,
    /// 是否已登记契约。
    pub known: bool,
    /// 契约结构版本。
    pub schema_version: Option<u32>,
    /// 契约载荷模式。
    pub payload_mode: Option<&'static str>,
    /// 契约校验策略。
    pub validation_mode: Option<&'static str>,
    /// 校验错误说明。
    pub errors: Vec<String>,
}

impl EventPayloadSnapshot {
    /// 已登记且没有校验错误。
    #[must_use]
    pub fn valid(&self) -> bool {
        self.known && self.errors.is_empty()
    }
}

/// 按事件契约解析载荷（Python `snapshot_event_data`）。
#[must_use]
pub fn snapshot_event_data(kind: &EventKind, data: &Value) -> EventPayloadSnapshot {
    let Some(contract) = event_contract(kind) else {
        return EventPayloadSnapshot {
            event_type: kind.clone(),
            raw: data.clone(),
            payload: None,
            input: None,
            output: None,
            known: false,
            schema_version: None,
            payload_mode: None,
            validation_mode: None,
            errors: Vec::new(),
        };
    };
    let mut errors = Vec::new();
    let mut cache: HashMap<&'static str, Option<Value>> = HashMap::new();
    let mut parse = |model: Option<&'static str>, label: &str| -> Option<Value> {
        let name = model?;
        if let Some(cached) = cache.get(name) {
            return cached.clone();
        }
        let result = PayloadModels::get(name).and_then(|validate| match validate(data) {
            Ok(value) => Some(value),
            Err(error) => {
                errors.push(format!("{label}:{error}"));
                None
            }
        });
        cache.insert(name, result.clone());
        result
    };
    let payload = parse(contract.payload_model, "payload");
    let input = parse(contract.input_model, "input");
    let output = parse(contract.output_model, "output");
    EventPayloadSnapshot {
        event_type: kind.clone(),
        raw: data.clone(),
        payload,
        input,
        output,
        known: true,
        schema_version: Some(contract.schema_version),
        payload_mode: Some(contract.payload_mode.as_str()),
        validation_mode: Some(contract.validation_mode.as_str()),
        errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::types::EventType;
    use serde_json::json;

    #[test]
    fn uuid_shape() {
        let id = uuid4();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
    }

    #[test]
    fn event_defaults_and_repr() {
        let event = Event::new(EventType::PluginReload, None, None);
        assert_eq!(event.event_data, json!({}));
        assert_eq!(event.priority, DEFAULT_EVENT_PRIORITY);
        let text = format!("{event:?}");
        assert!(text.starts_with("<Broadcast Event: plugin.reload, ID: "));
        assert!(text.ends_with(", Priority: 10>"));
    }

    #[test]
    fn snapshot_with_registered_model() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Reload {
            plugin_id: String,
        }
        PayloadModels::register_type::<Reload>("PluginReloadEventData");
        let ok = snapshot_event_data(
            &EventType::PluginReload.into(),
            &json!({"plugin_id": "a", "x": 1}),
        );
        assert!(ok.valid());
        assert_eq!(ok.payload, Some(json!({"plugin_id": "a"})));
        let bad = snapshot_event_data(&EventType::PluginReload.into(), &json!({"plugin": 1}));
        assert!(!bad.valid());
        assert_eq!(bad.errors.len(), 1);
        PayloadModels::unregister("PluginReloadEventData");
        let unknown = snapshot_event_data(&EventKind::Custom("x".into()), &json!({}));
        assert!(!unknown.known);
    }
}
