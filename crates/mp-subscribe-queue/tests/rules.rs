//! 规则契约对拍：退避时长、等待汇总、执行准入、检查点编解码与状态投影（`contracts/subscribe_execution/rules.json`）。

mod common;
#[path = "../../mp-db/tests/support/mod.rs"]
mod test_db;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use mp_download::submission::TorrentInfo;
use mp_search::ports::{BudgetDeferral, WaitReason};
use mp_site_access::SearchOutcome;
use mp_subscribe_queue::admission::ExecutionAdmission;
use mp_subscribe_queue::budget::{SearchDeferred, next_delay, site_failures};
use mp_subscribe_queue::checkpoint::{Checkpoint, public_resource_url, torrent_snapshot};
use mp_subscribe_queue::model::{BatchSnapshot, TaskSnapshot};
use mp_subscribe_queue::status::{ActivityDigest, batch_status, task_status};
use serde_json::{Value, json};

fn cases<'a>(contract: &'a Value, section: &str) -> &'a Vec<Value> {
    let cases = contract[section].as_array().unwrap();
    assert!(!cases.is_empty(), "{section} 没有样例");
    cases
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn reason(value: &Value) -> Option<WaitReason> {
    let reasons = [
        WaitReason::Busy,
        WaitReason::Cooldown,
        WaitReason::RateLimit,
        WaitReason::Failing,
    ];
    let value = value.as_str()?;
    Some(
        *reasons
            .iter()
            .find(|reason| reason.as_str() == value)
            .unwrap(),
    )
}

fn outcome(value: &Value) -> SearchOutcome {
    use SearchOutcome::{
        Deferred, Error, Forbidden, LoginInvalid, RateLimited, Skipped, Success, Timeout,
    };
    [
        Success,
        Error,
        RateLimited,
        Forbidden,
        LoginInvalid,
        Timeout,
        Deferred,
        Skipped,
    ]
    .into_iter()
    .find(|outcome| Some(outcome.as_str()) == value.as_str())
    .unwrap()
}

#[test]
fn budget_rules_match_python() {
    let contract = common::contract("rules.json");
    for case in cases(&contract, "delays") {
        let delay = next_delay(
            outcome(&case["outcome"]),
            case["failures"].as_i64().unwrap(),
        );
        assert_eq!(json!(delay), case["seconds"], "{case}");
    }
    for case in cases(&contract, "deferrals") {
        let items: Vec<BudgetDeferral> = case["deferrals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| BudgetDeferral {
                site_id: item["site_id"].as_i64().unwrap(),
                retry_at: text(&item["retry_at"]).unwrap(),
                wait_reason: reason(&item["wait_reason"]),
            })
            .collect();
        let can_resume = case["started"] != true || case["incremental"] == true;
        let result = SearchDeferred::from_deferrals(&items, can_resume).map(|d| {
            json!({"retry_at": d.retry_at, "site_ids": d.site_ids, "message": d.message,
                   "wait_reason": d.wait_reason.map(WaitReason::as_str)})
        });
        assert_eq!(json!(result), case["result"], "{case}");
    }
    for case in cases(&contract, "failures") {
        let items: Vec<String> = serde_json::from_value(case["failures"].clone()).unwrap();
        assert_eq!(json!(site_failures(&items)), case["result"], "{case}");
    }
    for case in cases(&contract, "messages") {
        let deferred = SearchDeferred::new(
            String::new(),
            Vec::new(),
            reason(&case["wait_reason"]),
            text(&case["message"]),
        );
        assert_eq!(json!(deferred.message), case["result"], "{case}");
    }
}

#[test]
fn admission_matches_python() {
    let contract = common::contract("rules.json");
    let now = Arc::new(Mutex::new(0.0_f64));
    let clock = Arc::clone(&now);
    let admission = ExecutionAdmission::with_clock(Arc::new(move || *clock.lock().unwrap()));
    let mut leases = HashMap::new();
    for (index, case) in cases(&contract, "admission").iter().enumerate() {
        let step = case["step"].as_array().unwrap();
        let lease = |leases: &HashMap<String, _>, name: &Value| {
            let _ = leases;
            name.as_str().unwrap().to_owned()
        };
        let result = match step[0].as_str().unwrap() {
            "advance" => {
                *now.lock().unwrap() += step[1].as_f64().unwrap();
                Value::Null
            }
            "acquire" => {
                let taken = admission.try_acquire(
                    step[2].as_i64().unwrap(),
                    step[3].as_str().unwrap(),
                    step[4].as_f64().unwrap(),
                );
                let expires = taken.as_ref().map(|lease| lease.expires_at);
                if let Some(taken) = taken {
                    leases.insert(lease(&leases, &step[1]), taken);
                }
                json!(expires)
            }
            "release" => json!(leases[step[1].as_str().unwrap()].release()),
            "expired" => json!(leases[step[1].as_str().unwrap()].is_expired()),
            other => panic!("未知步骤 {other}"),
        };
        assert_eq!(result.as_f64(), case["result"].as_f64(), "#{index} {case}");
        assert_eq!(
            result.as_bool(),
            case["result"].as_bool(),
            "#{index} {case}"
        );
    }
}

/// 执行被中途丢弃时执行权随之释放；丢弃已释放的租约不影响后来的持有者。
#[test]
fn dropped_admission_lease_is_released() {
    let admission = ExecutionAdmission::default();
    let first = admission.try_acquire(1, "search", 60.0).unwrap();
    assert!(admission.try_acquire(1, "match", 60.0).is_none());
    assert!(first.release());
    let second = admission.try_acquire(1, "match", 60.0).unwrap();
    drop(first);
    assert!(admission.try_acquire(1, "search", 60.0).is_none());
    drop(second);
    assert!(admission.try_acquire(1, "search", 60.0).is_some());
}

#[test]
fn checkpoint_codec_matches_python() {
    let contract = common::contract("rules.json");
    for case in cases(&contract, "urls") {
        let result = public_resource_url(case["url"].as_str());
        assert_eq!(json!(result), case["result"], "{case}");
    }
    for case in cases(&contract, "torrents") {
        let torrent = TorrentInfo::from_dict(case["torrent"].as_object().unwrap());
        assert_eq!(
            Value::Object(torrent_snapshot(&torrent)),
            case["result"],
            "{case}"
        );
    }
    for case in cases(&contract, "checkpoints") {
        let payload = case["payload"].as_str().unwrap();
        let mut checkpoint = Checkpoint::decode(payload).unwrap().unwrap();
        checkpoint.saved_at = case["saved_at"].as_f64().unwrap();
        let encoded = checkpoint.encode();
        assert_eq!(encoded, case["encoded"].as_str().unwrap());
        // 自己写出的载荷再读回来完全相同，除了格式号升到当前版本
        checkpoint.format = 3;
        assert_eq!(Checkpoint::decode(&encoded).unwrap().unwrap(), checkpoint);
    }
}

/// 格式不认识时从头搜索；结构损坏时报错，不当作没有进度。
#[test]
fn checkpoint_rejects_unknown_or_broken_payloads() {
    for payload in [
        r"{}",
        r#"{"format": 1}"#,
        r#"{"format": 4}"#,
        r#"{"format": "3"}"#,
    ] {
        assert_eq!(Checkpoint::decode(payload).unwrap(), None, "{payload}");
    }
    let good = common::contract("rules.json")["checkpoints"][0]["payload"].clone();
    let good: Value = serde_json::from_str(good.as_str().unwrap()).unwrap();
    for (field, broken) in [
        ("collection", json!([])),
        ("collection", json!({"targets": []})),
        ("media_identity", Value::Null),
        ("queries", json!([])),
        ("keyword_index", json!("1")),
        ("attempted", json!([1])),
    ] {
        let mut payload = good.clone();
        payload[field] = broken;
        assert!(Checkpoint::decode(&payload.to_string()).is_err(), "{field}");
    }
    assert!(Checkpoint::decode("不是 JSON").is_err());
    assert!(Checkpoint::decode("[]").is_err());
}

fn task(row: &Value) -> TaskSnapshot {
    let int = |name: &str| row[name].as_i64().unwrap();
    TaskSnapshot {
        task_id: text(&row["task_id"]).unwrap(),
        batch_id: text(&row["batch_id"]).unwrap(),
        subscription_id: int("subscription_id"),
        source: text(&row["source"]).unwrap(),
        priority: int("priority"),
        position: int("position"),
        state: text(&row["state"]).unwrap(),
        phase: text(&row["phase"]).unwrap(),
        current_site_id: row["current_site_id"].as_i64(),
        pending_site_ids: None,
        attempt_count: int("attempt_count"),
        cancel_requested: int("cancel_requested") != 0,
        lease_token: text(&row["lease_token"]),
        lease_expires_at: text(&row["lease_expires_at"]),
        available_at: text(&row["available_at"]),
        created_at: text(&row["created_at"]).unwrap(),
        updated_at: text(&row["updated_at"]).unwrap(),
        started_at: text(&row["started_at"]),
        finished_at: text(&row["finished_at"]),
        last_error: text(&row["last_error"]),
    }
}

fn batch(row: &Value) -> BatchSnapshot {
    let int = |name: &str| row[name].as_i64().unwrap();
    BatchSnapshot {
        batch_id: text(&row["batch_id"]).unwrap(),
        source: text(&row["source"]).unwrap(),
        state: text(&row["state"]).unwrap(),
        priority: int("priority"),
        total_count: int("total_count"),
        finished_count: int("finished_count"),
        failed_count: int("failed_count"),
        cancelled_count: int("cancelled_count"),
        skipped_count: int("skipped_count"),
        cancel_requested: int("cancel_requested") != 0,
        created_at: text(&row["created_at"]).unwrap(),
        updated_at: text(&row["updated_at"]).unwrap(),
        started_at: text(&row["started_at"]),
        finished_at: text(&row["finished_at"]),
        last_error: text(&row["last_error"]),
    }
}

#[test]
fn status_projection_matches_python() {
    let contract = common::contract("rules.json");
    for case in cases(&contract, "task_status") {
        let task = task(&case["task"]);
        assert_eq!(task_status(&task, 0), case["result"], "{case}");
    }
    for case in cases(&contract, "batch_status") {
        let tasks: Vec<_> = case["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                let task = task(&item["task"]);
                let activity = &item["activity"];
                let digest = ActivityDigest::new(&task, &activity["counts"], &activity["details"]);
                (task, digest)
            })
            .collect();
        let result = batch_status(&batch(&case["batch"]), &tasks);
        assert_eq!(result, case["result"], "{}", case["batch"]);
        // 原因按次数从多到少，同次数按首次出现；契约文件里键已排序，次序另记
        let reasons = result["rejection_reasons"].as_object().unwrap();
        assert_eq!(
            json!(reasons.keys().collect::<Vec<_>>()),
            case["reason_order"]
        );
    }
}
