//! 订阅匹配与刷新的契约回放（工单 #81）。
//!
//! `contracts/subscribe_refresh/match.json` 由 `scripts/export_subscribe_refresh_contract.py` 在 Python 版真实的
//! `SubscribeChain` 上导出。每个场景清空各表、写种子行，依次执行匹配或刷新：逐步比较是否出错、按次序记录的边界调用（识别、
//! 媒体库、下载链、站点、事件、通知与进度）与排程快照，最后比较四张表全部列的 `::text` 原文。完成事件的换算同
//! `mp-subscribe` 的 `tests/completion`。
//!
//! 自动刷新的站点任务与匹配交错执行，站点访问与其余调用分开比较次序。带 `deviation` 的场景是有意不照搬的行为，在
//! `deviations_are_deliberate` 里逐个断言。可靠性与安全用例见 `safety.rs` 与 `polling.rs`。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[allow(dead_code)]
#[path = "../../../mp-subscribe/tests/chain_support/mod.rs"]
mod chain_support;
#[allow(dead_code)]
#[path = "../../../mp-subscribe/tests/completion/support.rs"]
mod downloads;
mod polling;
#[path = "../../../mp-subscribe/tests/rule_reasons/mod.rs"]
mod rule_reasons;
mod rules;
mod safety;
#[path = "../../../mp-subscribe/tests/scenario/mod.rs"]
mod scenario;
mod support;
#[path = "../../../mp-db/tests/support/mod.rs"]
mod test_db;

use std::collections::HashMap;

use mp_rss::torrents::CacheKind;
use mp_subscribe_refresh::{MatchBatch, RefreshRequest};
use serde_json::{Value, json};

use chain_support::compare_tables;
use downloads::{ordered, with_current_rows};
use scenario::{localize, mask, tables};
use support::{Host, Stage, contract, groups};

/// 执行一步；返回是否出错。
async fn execute(stage: &Stage, step: &Value, media: &Value) -> bool {
    let args = &step["args"];
    let host = Host {
        stop_at: args["stop_at"].as_str().map(str::to_owned),
        ..stage.host()
    };
    let mtype = args["mtype"].as_str();
    let source = args["source"].as_str().unwrap();
    if step["op"] == "match" {
        let admission = &stage.service.round.shared.admission;
        let held = args["held"].as_array().into_iter().flatten();
        let held: Vec<_> = held
            .map(|id| admission.try_acquire(id.as_i64().unwrap(), "search", 60.0))
            .collect();
        let batch = MatchBatch {
            candidates: groups(&args["candidates"], media),
            mtype,
            site_facts: args["site_facts"].as_array().unwrap(),
            source,
        };
        let result = Box::pin(stage.service.round.run(batch, &host)).await;
        drop(held);
        return result.is_err();
    }
    stage.clock.set(args["now"].as_f64().unwrap_or(0.0));
    let mut service = stage.service.clone();
    service.kind = if args["mode"] == "spider" {
        CacheKind::Spider
    } else {
        CacheKind::Rss
    };
    let request = RefreshRequest {
        mtype: mtype.map(str::to_owned),
        source: source.to_owned(),
        scheduled: args["scheduled"] == true,
    };
    Box::pin(service.refresh(&request, &host)).await.is_err()
}

/// 数值按大小比较，其余按内容比较；快照的键顺序没有意义。
fn same(want: &Value, got: &Value) -> bool {
    match (want, got) {
        (Value::Number(want), Value::Number(got)) => want.as_f64() == got.as_f64(),
        (Value::Array(want), Value::Array(got)) => {
            want.len() == got.len() && want.iter().zip(got).all(|(want, got)| same(want, got))
        }
        (Value::Object(want), Value::Object(got)) => {
            want.len() == got.len()
                && want
                    .iter()
                    .all(|(key, want)| got.get(key).is_some_and(|got| same(want, got)))
        }
        _ => want == got,
    }
}

/// 去掉 Python 重复发布的进度事件：同一订阅上一次 `subscribe.modified` 之后没有变化，Python 仍拿本轮开始时的旧快照再写
/// 一次进度并再发一次事件；Rust 按当前行比较，没有变化就不写。返回去掉的个数。
fn without_repeats(steps: &mut Vec<Value>, tables: &mut Value) -> usize {
    let mut last: HashMap<i64, Value> = HashMap::new();
    let mut repeated = Vec::new();
    for step in steps.iter_mut() {
        let calls = step["calls"].as_array_mut().unwrap();
        calls.retain(|call| {
            if call[0] != "event" || call[1] != "subscribe.modified" {
                return true;
            }
            let payload: Value = serde_json::from_str(call[2].as_str().unwrap()).unwrap();
            let id = payload["subscribe_id"].as_i64().unwrap();
            let previous = last.insert(id, payload["subscribe_info"].clone());
            let repeats = payload["scene"] == "progress"
                && previous.as_ref() == Some(&payload["subscribe_info"]);
            if repeats {
                let key = payload["idempotency_key"].as_str().unwrap().to_owned();
                repeated.push(key);
            }
            !repeats
        });
    }
    let rows = tables["outboxmessage"]["rows"].as_array_mut().unwrap();
    rows.retain(|row| !repeated.iter().any(|key| row[1] == key.as_str()));
    for (index, row) in rows.iter_mut().enumerate() {
        row[0] = json!((index + 1).to_string());
    }
    // 随机标识的编号按出现次序，前移去掉的那些
    let mut text = json!([steps, tables]).to_string();
    for key in repeated.iter().rev() {
        let start = key.find("<hex:").unwrap() + 5;
        let removed: usize = key[start..].split_once('>').unwrap().0.parse().unwrap();
        let mut next = removed + 1;
        while text.contains(&format!("<hex:{next}>")) {
            text = text.replace(&format!("<hex:{next}>"), &format!("<hex:{}>", next - 1));
            next += 1;
        }
    }
    let mut both: Vec<Value> = serde_json::from_str(&text).unwrap();
    *tables = both.pop().unwrap();
    *steps = serde_json::from_value(both.pop().unwrap()).unwrap();
    repeated.len()
}

/// Python 在取得轮次锁前后各报告一次「正在整理订阅资源」，连续两次内容相同，只保留一次。
fn progress_once(mut calls: Vec<Value>) -> Vec<Value> {
    calls.dedup_by(|next, call| {
        next == call && call[0] == "progress" && call[2] == "正在整理订阅资源 ..."
    });
    calls
}

/// 站点访问与其余调用。
fn split(calls: &Value) -> [Value; 2] {
    let calls = calls.as_array().unwrap().iter().cloned();
    let (visits, others): (Vec<_>, Vec<_>) = calls.partition(|call| call[0] == "refresh_site");
    [json!(visits), json!(others)]
}

#[tokio::test]
async fn rounds_match_python_contract() {
    let contract = contract("match.json");
    let stage = Stage::new("subscribe_refresh", &contract).await;
    let mut failures = Vec::new();
    let scenarios = contract["scenarios"].as_array().unwrap().iter();
    let (mut replayed, mut repeats) = (0, 0);
    for scenario in scenarios.filter(|s| s["deviation"].is_null()) {
        let name = scenario["name"].as_str().unwrap();
        replayed += 1;
        stage.begin(scenario).await;
        let (mut steps, mut want_tables) = with_current_rows(scenario);
        repeats += without_repeats(&mut steps, &mut want_tables);
        let mut actual = Vec::new();
        for step in &steps {
            let failed = execute(&stage, step, &contract["media"]).await;
            let calls = Value::Array(stage.fakes.take());
            let saved = stage.store.saved.lock().unwrap().clone();
            actual.push((failed, calls, saved.unwrap_or(Value::Null)));
        }
        let batches = scenario["batches"].as_array().map_or(0, Vec::len);
        let unused = usize::try_from(scenario["unused_batches"].as_u64().unwrap()).unwrap();
        if stage.downloads.used() + unused != batches {
            failures.push(format!("{name} 用了 {} 次批量下载", stage.downloads.used()));
        }
        let rows = rule_reasons::as_python(&tables(&stage.pool).await);
        let masked = mask(&rows);
        for (index, (step, (failed, calls, saved))) in steps.iter().zip(actual).enumerate() {
            let at = format!("{name}#{index} {}", step["op"]);
            if failed == step["error"].is_null() {
                failures.push(format!("{at} 是否出错不同：期望 {}", step["error"]));
            }
            if !step["schedule"].is_null() && !same(&step["schedule"], &masked(&saved)) {
                failures.push(format!("{at}\n  期望 {}\n  实际 {saved}", step["schedule"]));
            }
            let want = progress_once(step["calls"].as_array().unwrap().clone());
            let want = split(&localize(&json!(want)));
            let got = split(&masked(&calls));
            for (want, got) in want.iter().zip(&got) {
                let (want, got) = (ordered(want), ordered(got));
                if want != got {
                    let first = want.iter().zip(&got).position(|(want, got)| want != got);
                    let first = first.unwrap_or_else(|| want.len().min(got.len()));
                    failures.push(format!(
                        "{at} 第 {first} 次调用（共 {} / {}）\n  期望 {:?}\n  实际 {:?}",
                        want.len(),
                        got.len(),
                        want.get(first),
                        got.get(first)
                    ));
                }
            }
        }
        compare_tables(name, &localize(&want_tables), &masked(&rows), &mut failures);
    }
    assert_eq!(repeats, 2, "Python 重复发布的进度事件");
    assert!(replayed > 35, "只回放了 {replayed} 个场景");
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// 各订阅最近一轮刷新活动的状态与明细。
async fn activities(stage: &Stage) -> Vec<(String, Value)> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT status, details::text FROM subscribeactivity WHERE kind = 'refresh' ORDER BY id",
    )
    .fetch_all(&stage.pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(status, details)| (status, serde_json::from_str(&details).unwrap()))
        .collect()
}

/// 有意不照搬的场景。
#[tokio::test]
async fn deviations_are_deliberate() {
    let contract = contract("match.json");
    let stage = Stage::new("subscribe_refresh_deviation", &contract).await;
    let scenarios = contract["scenarios"].as_array().unwrap().iter();
    let mut seen = Vec::new();
    for scenario in scenarios.filter(|s| !s["deviation"].is_null()) {
        let name = scenario["name"].as_str().unwrap();
        seen.push(name);
        stage.begin(scenario).await;
        let failed = execute(&stage, &scenario["steps"][0], &contract["media"]).await;
        let calls = stage.fakes.take();
        let batches: Vec<_> = calls.iter().filter(|c| c[0] == "contexts").collect();
        let activities = activities(&stage).await;
        match name {
            // 前一条订阅的规则优先级不影响后一条
            "priorities_do_not_leak" => {
                assert!(!failed);
                assert_eq!(batches.len(), 1, "{batches:?}");
                assert_eq!(batches[0][1][1][1], 100);
                assert_eq!(activities[1].0, "empty");
            }
            // 出错的站点记为失败，其余站点照常匹配
            "site_failure" => {
                assert!(!failed);
                assert_eq!(batches.len(), 1, "{batches:?}");
                let sites = &activities[0].1["sites"];
                assert_eq!(sites[0]["status"], "failed");
                assert_eq!(sites[1]["status"], "success");
            }
            "every_site_fails" => {
                assert!(failed && batches.is_empty());
                assert_eq!(activities.len(), 1);
                let (status, details) = &activities[0];
                assert_eq!(status, "failed");
                assert_eq!(details["phase"], "refresh_failed");
                assert_eq!(details["sites"][0]["status"], "failed");
                assert!(!details.to_string().contains("SECRETKEY"));
            }
            other => panic!("未登记的有意差异 {other}"),
        }
    }
    assert_eq!(seen.len(), 3);
}
