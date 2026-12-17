//! 纯函数契约回放（工单 #47）。
//!
//! `contracts/transfer_execution/units.json` 由 `scripts/export_transfer_execution_contract.py` 在 Python 版上
//! 导出：步骤意图的操作标识与规范 JSON、执行检查点指纹、覆盖暂存与备份路径、结算命令构造（冻结整理结果比对、
//! 覆盖裁决与失败原因），以及冻结的元数据/媒体快照经恢复后写入整理历史的字段投影。这里逐例重算并比较。

#![allow(clippy::too_many_lines)]

mod common;

use mp_history::transfer_history::TransferHistoryWrite;
use mp_history::write::{FailureCounters, HistoryContext, failure_fields, success_fields};
use mp_transfer_exec::ExecError;
use mp_transfer_exec::facts::{media_facts, meta_facts, source_facts, transfer_facts};
use mp_transfer_exec::identity::{canonical_json, overwrite_paths};
use mp_transfer_exec::model::{ExecutionCheckpoint, StepIntent};
use mp_transfer_exec::plan::PlanView;
use mp_transfer_exec::settlement::build_settlement;
use mp_transfer_exec::transferinfo::{TransferInfo, fileitem_from_json};
use serde_json::{Map, Value, json};

use common::{assert_same, contract};

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn error_json(error: &ExecError) -> Value {
    json!({"error": {"class": error.python_class(), "message": error.to_string()}})
}

#[test]
fn step_intents_and_checkpoints() {
    let units = contract("units.json");
    for case in units["intents"].as_array().unwrap() {
        let input = &case["input"];
        let payload = input["payload"].as_object().unwrap().clone();
        let intent = StepIntent::create(
            text(&input["task_id"]),
            text(&input["checkpoint_fingerprint"]),
            input["ordinal"].as_i64().unwrap(),
            text(&input["phase"]),
            text(&input["kind"]),
            payload.clone(),
        )
        .unwrap();
        assert_eq!(intent.operation_id, text(&case["operation_id"]), "{input}");
        assert_eq!(
            canonical_json(&Value::Object(payload)),
            text(&case["canonical"]),
            "{input}"
        );
    }
    for case in units["checkpoints"].as_array().unwrap() {
        let input = &case["input"];
        let ids = input["operation_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| text(id).to_owned())
            .collect();
        let checkpoint = ExecutionCheckpoint::create(
            input["payload"].as_object().unwrap().clone(),
            ids,
            input["skip_reason"].as_str().map(str::to_owned),
        )
        .unwrap();
        assert_eq!(
            checkpoint.fingerprint,
            text(&case["fingerprint"]),
            "{input}"
        );
        assert_eq!(checkpoint.to_payload(), case["payload"], "{input}");
        let restored =
            ExecutionCheckpoint::from_payload(&case["payload"], text(&case["fingerprint"]))
                .unwrap();
        assert_eq!(restored, checkpoint);
    }
}

#[test]
fn overwrite_stage_paths() {
    let units = contract("units.json");
    for case in units["overwrite_paths"].as_array().unwrap() {
        let input = &case["input"];
        let (stage, backup) = overwrite_paths(
            &input["source"],
            text(&input["target_storage"]),
            text(&input["target_path"]),
            text(&input["transfer_type"]),
        )
        .unwrap();
        assert_eq!(stage, text(&case["stage"]), "{input}");
        assert_eq!(backup, text(&case["backup"]), "{input}");
    }
}

#[test]
fn settlement_commands() {
    let units = contract("units.json");
    for case in units["settlements"].as_array().unwrap() {
        let name = text(&case["name"]);
        let info = TransferInfo::from_json(&case["transferinfo"]).unwrap();
        assert_eq!(info.to_json(), case["transferinfo"], "{name}：整理结果往返");
        let checkpoint =
            ExecutionCheckpoint::from_payload(&case["checkpoint"], text(&case["fingerprint"]))
                .unwrap();
        let actual = match build_settlement(
            "task-unit",
            "lease-unit",
            &checkpoint,
            &info,
            case["overwrite_declined"].as_bool().unwrap(),
        ) {
            Ok(command) => json!({"ok": {
                "task_id": command.task_id,
                "lease_token": command.lease_token,
                "execution_fingerprint": command.execution_fingerprint,
                "outcome": command.outcome.as_str(),
                "error": command.error,
            }}),
            Err(error) => error_json(&error),
        };
        assert_same(name, &case["result"], &actual);
    }
}

/// `TransferHistoryWrite` 按 Python 写入字典的键名展开。
fn write_json(write: &TransferHistoryWrite) -> Map<String, Value> {
    let value = json!({
        "src": write.src,
        "src_storage": write.src_storage,
        "src_fileitem": write.src_fileitem,
        "dest": write.dest,
        "dest_storage": write.dest_storage,
        "dest_fileitem": write.dest_fileitem,
        "mode": write.mode,
        "type": write.media_type,
        "media_category_id": write.media_category_id,
        "category": write.category,
        "classification_rule_id": write.classification_rule_id,
        "classification_policy_revision": write.classification_policy_revision,
        "classification_source": write.classification_source,
        "title": write.title,
        "year": write.year,
        "media_source": write.media_source,
        "media_id": write.media_id,
        "seasons": write.seasons,
        "episodes": write.episodes,
        "image": write.image,
        "downloader": write.downloader,
        "download_hash": write.download_hash,
        "status": write.status,
        "errmsg": write.errmsg,
        "failure_stage": write.failure_stage,
        "recovery_action": write.recovery_action,
        "retry_count": write.retry_count,
        "auto_paused": write.auto_paused,
        "cleanup_status": write.cleanup_status,
        "cleanup_error": write.cleanup_error,
        "files": write.files,
        "episode_group": write.episode_group,
    });
    let Value::Object(map) = value else {
        unreachable!()
    };
    map
}

/// Python 字典里出现的键逐值相等；未出现的键在 Rust 侧必须是空值（落库为列默认值）。
fn assert_write(label: &str, expected: &Value, write: &TransferHistoryWrite) {
    let actual = write_json(write);
    let expected = expected.as_object().unwrap();
    for (key, value) in &actual {
        match expected.get(key) {
            Some(want) => assert_eq!(want, value, "{label}.{key}"),
            None => assert!(
                value.is_null() || value == &Value::Bool(false),
                "{label}.{key}: Python 不写此列，Rust 为 {value}"
            ),
        }
    }
    for key in expected.keys() {
        assert!(actual.contains_key(key), "{label}: 缺少列 {key}");
    }
}

#[test]
fn history_write_facts() {
    let units = contract("units.json");
    let template = contract("repository.json")["sequences"][0]["checkpoint"].clone();
    let context = &units["history_context"];
    let source = fileitem_from_json(&context["source"]).unwrap();
    let source = source_facts(&source);
    let success_info = TransferInfo::from_json(&context["success_transferinfo"]).unwrap();
    let failure_info = TransferInfo::from_json(&context["failure_transferinfo"]).unwrap();
    for case in units["history_facts"].as_array().unwrap() {
        let label = format!("{}/{}", text(&case["meta_path"]), text(&case["media_case"]));
        let mut payload = template.clone();
        payload["resolved_meta"] = case["meta"].clone();
        payload["resolved_meta_kind"] = case["meta_kind"].clone();
        payload["resolved_mediainfo"] = case["media"].clone();
        payload["resolved_mediainfo_kind"] = json!("MediaInfo");
        payload["classification_snapshot"] = case["classification"].clone();
        let plan = PlanView::parse(&payload).unwrap();
        let meta = meta_facts(&plan).unwrap();
        let media = media_facts(&plan).unwrap();
        let ok = success_fields(
            &source,
            &HistoryContext {
                mode: "copy".into(),
                downloader: Some("qb".into()),
                download_hash: Some("hash".into()),
            },
            &meta,
            &media,
            &transfer_facts(&success_info),
        )
        .unwrap();
        assert_write(&format!("{label} success"), &case["success"], &ok);
        let failed = failure_fields(
            &source,
            &HistoryContext {
                mode: "copy".into(),
                downloader: None,
                download_hash: None,
            },
            Some(&meta),
            Some(&media),
            Some(&transfer_facts(&failure_info)),
            FailureCounters {
                retry_count: Some(2),
                auto_paused: false,
            },
        )
        .unwrap();
        assert_write(&format!("{label} failure"), &case["failure"], &failed);
        let meta_only = failure_fields(
            &source,
            &HistoryContext {
                mode: "move".into(),
                downloader: None,
                download_hash: None,
            },
            Some(&meta),
            None,
            None,
            FailureCounters {
                retry_count: Some(1),
                auto_paused: false,
            },
        )
        .unwrap();
        assert_write(
            &format!("{label} meta_only"),
            &case["meta_only"],
            &meta_only,
        );
    }
}
