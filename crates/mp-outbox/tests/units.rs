//! 不需要数据库的 Outbox 契约：webhook 签名与请求、出站意图、逐处理器展开、退避、`json.dumps`。
//!
//! 期望值由 `scripts/export_runtime_contract.py` 用 Python 版真实代码导出到 `contracts/outbox/units.json`。

use std::path::PathBuf;

use jiff::Timestamp;
use mp_core::pyjson::{self, DumpOptions};
use mp_outbox::{
    ClaimedOutboxMessage, EVENT_FANOUT_COMPLETE_FIELD, EVENT_HANDLER_TOPIC_PREFIX,
    LAST_ERROR_MAX_CHARS, OUTBOX_LEASE_SECONDS, OUTBOX_MAX_ATTEMPTS, OUTBOX_MAX_INFLIGHT_TOPICS,
    OutboxIntent, WEBHOOK_DELIVERY_TOPIC, build_webhook_intent, build_webhook_request,
    event_handler_intents, retry_delay_seconds, sign_webhook_body, utc_now_text,
};
use mp_runtime::event::EventType;
use serde_json::{Map, Value, json};

fn fixture() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/outbox/units.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("解析契约")
}

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().expect("对象")
}

fn intent_value(intent: &OutboxIntent) -> Value {
    json!({
        "event_key": intent.event_key,
        "topic": intent.topic,
        "payload": intent.payload,
        "payload_version": intent.payload_version,
    })
}

fn same(actual: &Value, expected: &Value) {
    assert_eq!(
        pyjson::dumps_default(actual),
        pyjson::dumps_default(expected)
    );
}

#[test]
fn constants_match_python() {
    let doc = fixture();
    let c = &doc["constants"];
    assert_eq!(c["lease_seconds"], json!(OUTBOX_LEASE_SECONDS));
    assert_eq!(c["max_inflight_topics"], json!(OUTBOX_MAX_INFLIGHT_TOPICS));
    assert_eq!(
        c["event_handler_topic_prefix"],
        json!(EVENT_HANDLER_TOPIC_PREFIX)
    );
    assert_eq!(
        c["event_fanout_complete_field"],
        json!(EVENT_FANOUT_COMPLETE_FIELD)
    );
    assert_eq!(c["webhook_delivery_topic"], json!(WEBHOOK_DELIVERY_TOPIC));
}

#[test]
fn webhook_signature_and_request() {
    let doc = fixture();
    for case in doc["webhook_sign"].as_array().unwrap() {
        let signature = sign_webhook_body(
            case["secret"].as_str().unwrap(),
            case["timestamp"].as_str().unwrap(),
            case["body"].as_str().unwrap().as_bytes(),
        );
        assert_eq!(signature, case["signature"].as_str().unwrap(), "{case}");
    }
    for case in doc["webhook_requests"].as_array().unwrap() {
        // Python `int(now)`：向零截断。
        #[allow(clippy::cast_possible_truncation)]
        let now = case["now"].as_f64().unwrap() as i64;
        let (body, headers) =
            build_webhook_request(&object(&case["payload"]), case["secret"].as_str(), now);
        assert_eq!(
            String::from_utf8(body).unwrap(),
            case["body"].as_str().unwrap(),
            "{case}"
        );
        let expected: Vec<(String, String)> = case["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().unwrap().to_owned(),
                    pair[1].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(headers, expected, "{case}");
    }
}

#[test]
fn webhook_intent_and_time_text() {
    let doc = fixture();
    for case in doc["utc_now_text"].as_array().unwrap() {
        let now: Timestamp = case["input"].as_str().unwrap().parse().unwrap();
        assert_eq!(utc_now_text(now), case["text"].as_str().unwrap());
    }
    let now: Timestamp = "2026-01-02T03:04:05Z".parse().unwrap();
    let intent = build_webhook_intent(
        "transfer.failed",
        "transfer.failed:1",
        object(&json!({"title": "电影"})),
        now,
    );
    same(&intent_value(&intent), &doc["webhook_intent"]);
}

#[test]
fn fanout_intents_match_python() {
    let doc = fixture();
    for case in doc["fanout"].as_array().unwrap() {
        let event_type = EventType::from_value(case["event_type"].as_str().unwrap()).unwrap();
        let message = ClaimedOutboxMessage {
            message_id: 1,
            event_key: case["event_key"].as_str().unwrap().to_owned(),
            topic: "x".into(),
            payload: object(&case["payload"]),
            payload_version: 1,
            attempt: 1,
        };
        let ids: Vec<String> = case["handler_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        let intents: Vec<Value> = event_handler_intents(event_type, &message, &ids)
            .iter()
            .map(intent_value)
            .collect();
        same(&Value::Array(intents), &case["intents"]);
    }
}

#[test]
fn retry_backoff_and_truncation() {
    let doc = fixture();
    for case in doc["retry"].as_array().unwrap() {
        let attempt = i32::try_from(case["attempt"].as_i64().unwrap()).unwrap();
        assert_eq!(
            retry_delay_seconds(attempt),
            case["delay_seconds"].as_i64().unwrap()
        );
        assert_eq!(
            attempt >= OUTBOX_MAX_ATTEMPTS,
            case["dead"].as_bool().unwrap()
        );
    }
    let truncation = &doc["last_error_truncation"];
    assert_eq!(
        pyjson::truncate_chars(truncation["input"].as_str().unwrap(), LAST_ERROR_MAX_CHARS),
        truncation["last_error"].as_str().unwrap()
    );
}

#[test]
fn json_dumps_matches_python() {
    let doc = fixture();
    for case in doc["json_dumps"].as_array().unwrap() {
        let value: Value = serde_json::from_str(case["input"].as_str().unwrap()).unwrap();
        assert_eq!(
            pyjson::dumps_default(&value),
            case["default"].as_str().unwrap(),
            "{case}"
        );
        assert_eq!(
            pyjson::dumps(&value, &DumpOptions::SORTED_COMPACT_UNICODE),
            case["sorted_compact_unicode"].as_str().unwrap(),
            "{case}"
        );
    }
}
