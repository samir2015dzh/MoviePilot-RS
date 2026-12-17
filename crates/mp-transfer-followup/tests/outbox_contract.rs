//! 回放 `contracts/transfer_followup/outbox.json`：整理结果父主题展开（逐处理器子投递与
//! `transfer.failed` 的 webhook）、webhook 数据提取、`webhook.delivery` 投递与登记的主题。

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use jiff::Timestamp;
use mp_config::{Environment, Settings};
use mp_outbox::{
    ClaimedOutboxMessage, HandlerFailure, HandlerRegistry, OutboxError, OutboxIntent,
    TransportError, WEBHOOK_TIMEOUT_SECONDS, WebhookTransport,
};
use mp_runtime::clock::{Clock, ManualClock, utc_isoformat};
use mp_runtime::event::{BoxFuture, EventType};
use mp_transfer_followup::outbox::{
    FanoutStore, HandlerIdSource, TransferOutboxHandlers, transfer_failed_webhook_data,
    webhook_config_from,
};
use serde_json::{Map, Value, json};

fn fixture() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/transfer_followup/outbox.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("解析契约")
}

fn same(actual: &Value, expected: &Value, context: &str) {
    assert_eq!(
        serde_json::to_string(actual).unwrap(),
        serde_json::to_string(expected).unwrap(),
        "{context}"
    );
}

#[derive(Default)]
struct CaptureStore(Mutex<Vec<Value>>);

impl FanoutStore for CaptureStore {
    fn stage_fanout<'a>(
        &'a self,
        message: &'a ClaimedOutboxMessage,
        intents: &'a [OutboxIntent],
        now: Timestamp,
    ) -> BoxFuture<'a, Result<(), OutboxError>> {
        let intents: Vec<Value> = intents
            .iter()
            .map(|i| {
                json!({
                    "event_key": i.event_key,
                    "topic": i.topic,
                    "payload": i.payload,
                    "payload_version": i.payload_version,
                })
            })
            .collect();
        self.0.lock().unwrap().push(json!({
            "message_id": message.message_id,
            "attempt": message.attempt,
            "now": utc_isoformat(now),
            "intents": intents,
        }));
        Box::pin(async { Ok(()) })
    }
}

struct FixedHandlers(Vec<String>);

impl HandlerIdSource for FixedHandlers {
    fn broadcast_handler_ids(&self, _event_type: EventType) -> Result<Vec<String>, String> {
        Ok(self.0.clone())
    }
}

struct RecordingTransport {
    outcome: Value,
    posted: Mutex<Vec<Value>>,
}

impl WebhookTransport for RecordingTransport {
    fn post<'a>(
        &'a self,
        url: &'a str,
        body: Vec<u8>,
        headers: Vec<(String, String)>,
    ) -> BoxFuture<'a, Result<u16, TransportError>> {
        self.posted.lock().unwrap().push(json!({
            "url": url,
            "body": String::from_utf8(body).unwrap(),
            "headers": headers.into_iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
            "timeout": WEBHOOK_TIMEOUT_SECONDS,
        }));
        let outcome = match self.outcome.get("raise").and_then(Value::as_str) {
            Some(kind) => Err(TransportError(kind.to_owned())),
            None => Ok(u16::try_from(self.outcome["status"].as_u64().unwrap()).unwrap()),
        };
        Box::pin(async move { outcome })
    }
}

fn clock_at(text: &str) -> Arc<dyn Clock> {
    Arc::new(ManualClock::new(text.parse().unwrap()))
}

fn settings_with(vars: &Map<String, Value>) -> (PathBuf, Arc<RwLock<Settings>>) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "mp-transfer-followup-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    let mut env: Vec<(String, String)> =
        vec![("CONFIG_DIR".to_owned(), dir.to_string_lossy().into_owned())];
    env.extend(
        vars.iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned())),
    );
    let settings = Settings::load_with(Environment::new(env), Vec::new()).expect("加载配置");
    (dir, Arc::new(RwLock::new(settings)))
}

fn message(
    id: i64,
    event_key: &str,
    topic: &str,
    payload: &Value,
    attempt: i32,
) -> ClaimedOutboxMessage {
    ClaimedOutboxMessage {
        message_id: id,
        event_key: event_key.to_owned(),
        topic: topic.to_owned(),
        payload: payload.as_object().cloned().unwrap(),
        payload_version: 1,
        attempt,
    }
}

#[tokio::test]
async fn fanout_and_registered_topics() {
    let doc = fixture();
    let t0 = doc["t0"].as_str().unwrap();
    for case in doc["fanout"].as_array().unwrap() {
        let store = Arc::new(CaptureStore::default());
        let handler_ids: Vec<String> = case["handler_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        let webhook = case["webhook"].as_bool().unwrap();
        let handlers = TransferOutboxHandlers::new(
            store.clone(),
            Arc::new(FixedHandlers(handler_ids)),
            Arc::new(move || {
                webhook.then(|| mp_outbox::WebhookConfig {
                    url: "https://hook.example/in".into(),
                    secret: None,
                })
            }),
            Arc::new(RecordingTransport {
                outcome: json!({"status": 200}),
                posted: Mutex::new(Vec::new()),
            }),
            clock_at(t0),
        );
        let event_type = EventType::from_value(case["event_type"].as_str().unwrap()).unwrap();
        let claimed = message(
            7,
            case["event_key"].as_str().unwrap(),
            "x",
            &case["payload"],
            2,
        );
        handlers
            .stage_event_handlers(event_type, &claimed)
            .await
            .unwrap();
        let staged = store.0.lock().unwrap().clone();
        same(&Value::Array(staged), &case["staged"], &case.to_string());
    }

    let handlers = TransferOutboxHandlers::new(
        Arc::new(CaptureStore::default()),
        Arc::new(FixedHandlers(Vec::new())),
        Arc::new(|| None),
        Arc::new(RecordingTransport {
            outcome: json!({"status": 200}),
            posted: Mutex::new(Vec::new()),
        }),
        clock_at(t0),
    );
    let registry = handlers.register(HandlerRegistry::new());
    let topics: Vec<String> = registry.handled().exact;
    same(&json!(topics), &doc["handled_topics"], "handled_topics");
}

#[test]
fn webhook_data() {
    let doc = fixture();
    for case in doc["webhook_data"].as_array().unwrap() {
        let data = transfer_failed_webhook_data(case["payload"].as_object().unwrap());
        same(&Value::Object(data), &case["data"], &case.to_string());
    }
}

#[tokio::test]
async fn webhook_delivery() {
    let doc = fixture();
    let now = doc["delivery_now"].as_i64().unwrap();
    for case in doc["delivery"].as_array().unwrap() {
        let (dir, settings) = settings_with(case["settings"].as_object().unwrap());
        let transport = Arc::new(RecordingTransport {
            outcome: case.clone(),
            posted: Mutex::new(Vec::new()),
        });
        // Python 取 int(time.time())：时钟带小数秒，投递时间戳截断为整秒。
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(
            Timestamp::from_millisecond(now * 1000 + 750).unwrap(),
        ));
        let handlers = TransferOutboxHandlers::new(
            Arc::new(CaptureStore::default()),
            Arc::new(FixedHandlers(Vec::new())),
            webhook_config_from(settings),
            transport.clone(),
            clock,
        );
        let claimed = message(1, "webhook:x", "webhook.delivery", &case["payload"], 1);
        let outcome = match handlers.dispatch_webhook(&claimed).await {
            Ok(()) => json!({"ok": true}),
            Err(HandlerFailure::Error(message)) => {
                json!({"error": {"type": "WebhookDeliveryError", "message": message}})
            }
            Err(other) => panic!("意外结果：{other:?}"),
        };
        let posted = transport.posted.lock().unwrap().clone();
        same(&Value::Array(posted), &case["requests"], &case.to_string());
        same(&outcome, &case["outcome"], &case.to_string());
        let _ = std::fs::remove_dir_all(dir);
    }
}
