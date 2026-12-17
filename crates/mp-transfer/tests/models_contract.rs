//! 规划输入、计划项、旧 provider 引用与调用快照、计划检查点的契约回放
//! （`contracts/transfer/models.json`）。
//!
//! 每例比较 `from_payload` 的错误类型与消息，或 `to_payload` 投影、规范 JSON、指纹、
//! provider 待执行标记与分类快照；另比较 `effective_classification_snapshot` 的投影。

use std::path::PathBuf;

use mp_recognize::MediaInfo;
use mp_transfer::codec::{JsonMap, canonical_json};
use mp_transfer::error::TransferError;
use mp_transfer::model::{
    TransferPlanCheckpoint, TransferPlanItem, TransferPlanningInput,
    TransferProviderInvocationSnapshot, TransferProviderReference,
};
use serde_json::{Map, Value, json};

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/transfer/models.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn error_json(error: &TransferError) -> Value {
    json!({"error": error.python_type(), "message": error.to_string()})
}

fn projected(payload: JsonMap) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("canonical".into(), Value::String(canonical_json(&payload)));
    out.insert("payload".into(), Value::Object(payload));
    out
}

fn load(kind: &str, payload: &Value) -> Result<Map<String, Value>, TransferError> {
    Ok(match kind {
        "planning_input" => {
            let input = TransferPlanningInput::from_payload(payload)?;
            let mut out = projected(input.to_payload());
            out.insert("fingerprint".into(), Value::String(input.fingerprint()));
            out
        }
        "plan_item" => {
            let Value::Object(map) = payload else {
                panic!("计划项用例必须是对象");
            };
            projected(TransferPlanItem::from_payload(map)?.to_payload())
        }
        "provider_reference" => {
            projected(TransferProviderReference::from_payload(payload)?.to_payload())
        }
        "provider_invocation" => {
            projected(TransferProviderInvocationSnapshot::from_payload(payload)?.to_payload())
        }
        "checkpoint" => {
            let checkpoint = TransferPlanCheckpoint::from_payload(payload)?;
            let mut out = projected(checkpoint.to_payload());
            out.insert(
                "fingerprint".into(),
                Value::String(checkpoint.fingerprint()),
            );
            out.insert(
                "is_provider_pending".into(),
                Value::Bool(checkpoint.is_provider_pending()),
            );
            out.insert(
                "classification".into(),
                Value::Object(checkpoint.classification_snapshot.to_payload()),
            );
            out
        }
        other => panic!("未知用例类型 {other}"),
    })
}

#[test]
fn models_match_python() {
    let document = contract();
    let cases = document["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let actual = match load(case["kind"].as_str().unwrap(), &case["payload"]) {
            Ok(result) => Value::Object(result),
            Err(error) => error_json(&error),
        };
        assert_eq!(actual, case["result"], "用例 {name}");
    }
}

#[test]
fn effective_classification_matches_python() {
    let document = contract();
    for case in document["effective"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let media = case["media"]
            .as_object()
            .map(|spec| MediaInfo::from_dict(spec).unwrap());
        let snapshot = mp_transfer::classification::effective_snapshot(media.as_ref());
        assert_eq!(
            Value::Object(snapshot.to_payload()),
            case["result"],
            "用例 {name}"
        );
    }
}
