//! 订阅搜索队列任务的契约回放与可靠性测试（工单 #82）。
//!
//! `contracts/subscribe_search/flow.json` 由 `scripts/export_subscribe_search_contract.py` 在 Python 版真实的订阅链、
//! 搜索链、持久队列、检查点、站点预算与活动仓储上导出，只有站点、识别、媒体库与下载器是替身。每个场景逐步执行同样的
//! 操作，比较返回值、按次序的边界调用、日志与每步之后有变化的表。
//!
//! 时刻由可推进的时钟给出，不依赖真实等待。需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[allow(dead_code)]
#[path = "../../../mp-subscribe/tests/chain_support/mod.rs"]
mod chain_support;
#[path = "../../../mp-subscribe-queue/tests/common/mod.rs"]
mod common;
#[allow(dead_code)]
#[path = "../../../mp-subscribe/tests/completion/support.rs"]
mod downloads;
#[path = "../support/mod.rs"]
mod logs;
mod reliability;
#[allow(dead_code)]
#[path = "../../../mp-subscribe/tests/rule_reasons/mod.rs"]
mod rule_reasons;
#[allow(dead_code)]
#[path = "../../../mp-subscribe/tests/scenario/mod.rs"]
mod scenario;
#[path = "../../../mp-search/tests/support/mod.rs"]
mod search_support;
#[path = "../../../mp-db/tests/support/mod.rs"]
mod test_db;
mod world;

use mp_subscribe::chain::NewSubscriptionSearch as _;
use mp_subscribe_queue::admission::ExecutionLease;
use mp_subscribe_queue::queue::EnqueueRequest;
use mp_subscribe_search::{SearchRequest, SearchScheduler};
use serde_json::{Map, Value, json};

use chain_support::Port;
use common::{Mask, snapshot};
use downloads::{ordered, with_current_rows};
use search_support::difference;
use world::{Process, TABLES, World, cancel, run_sql};

fn ids(value: &Value) -> Vec<i64> {
    let items = value.as_array().into_iter().flatten();
    items.map(|id| id.as_i64().unwrap()).collect()
}

fn request(args: &Value) -> SearchRequest {
    SearchRequest {
        sid: args["sid"].as_i64(),
        sids: args["sids"].is_array().then(|| ids(&args["sids"])),
        state: args["state"].as_str().map(str::to_owned),
        manual: args["manual"] == true,
        scheduled_interval: args["scheduled_interval"].as_i64(),
    }
}

/// 执行一步，返回可比较的结果。
async fn execute(
    world: &World,
    process: &mut Process,
    held: &mut Vec<ExecutionLease>,
    step: &Value,
) -> Value {
    let args = &step["args"];
    let host = Port(world.fakes.clone());
    match step["op"].as_str().unwrap() {
        "search" => {
            let result = Box::pin(process.search.run(&request(args), &host)).await;
            json!(result.unwrap())
        }
        "resume" => {
            let limit = usize::try_from(args["limit"].as_u64().unwrap()).unwrap();
            let manual = ids(&args["manual_sids"]);
            Box::pin(process.search.resume(limit, &manual, &host))
                .await
                .unwrap();
            Value::Null
        }
        "new" => {
            let zone = jiff::tz::TimeZone::system();
            let scheduler = SearchScheduler::new(world.pool.clone(), world.clock.clone(), zone);
            scheduler.queue(args["id"].as_i64().unwrap()).await.unwrap();
            Value::Null
        }
        "enqueue" => {
            let request = EnqueueRequest {
                subscription_ids: &ids(&args["ids"]),
                source: args["source"].as_str().unwrap_or("manual"),
                priority: args["priority"].as_i64().unwrap_or(120),
                ..EnqueueRequest::default()
            };
            world.queue().enqueue(&request).await.unwrap();
            Value::Null
        }
        "advance" => {
            world.clock.advance(args["seconds"].as_i64().unwrap());
            Value::Null
        }
        "sql" => {
            run_sql(&world.pool, args["statement"].as_str().unwrap()).await;
            Value::Null
        }
        "cancel" => json!(cancel(&world.pool, &world.clock).await),
        // 停机后重新启动：换一个进程，站点应答不变
        "start" => {
            let mut scenario = world.scenario_now();
            scenario["during"] = Value::Null;
            *process = world.process(&scenario);
            Value::Null
        }
        "occupy" => {
            let id = args["id"].as_i64().unwrap();
            held.push(world.admission.try_acquire(id, "match", 60.0).unwrap());
            Value::Null
        }
        "release" => {
            assert!(held.pop().unwrap().release());
            Value::Null
        }
        other => panic!("未知操作 {other}"),
    }
}

/// 检查点里识别结果的 `meta` 只供本版恢复，两边字段不同，契约已去掉。
fn without_meta(cell: &Value) -> Value {
    let mut data: Value = serde_json::from_str(cell.as_str().unwrap()).unwrap();
    for record in data["identity"].as_object_mut().unwrap().values_mut() {
        record.as_object_mut().unwrap().shift_remove("meta");
    }
    data
}

/// 一格的差异；检查点按内容比较，其余逐字相同。
fn cell_difference(column: &str, want: &Value, got: &Value) -> Option<String> {
    if column == "searchsession.payload" {
        let want = serde_json::from_str(want.as_str().unwrap()).unwrap();
        return difference(&want, &without_meta(got));
    }
    (want != got).then(|| format!("\n  {}", around(&want.to_string(), &got.to_string())))
}

fn compare_rows(at: &str, table: &str, columns: &Value, want: &Value, got: &Value) -> Vec<String> {
    let rows = |side: &Value| side.as_array().unwrap().clone();
    let (want, got) = (rows(want), rows(got));
    if want.len() != got.len() {
        let counts = (want.len(), got.len());
        return vec![format!("{at} 表 {table}：期望与实际行数 {counts:?}")];
    }
    let mut failures = Vec::new();
    for (index, (want, got)) in want.iter().zip(&got).enumerate() {
        for (cell, column) in columns.as_array().unwrap().iter().enumerate() {
            let column = format!("{table}.{}", column.as_str().unwrap());
            if let Some(found) = cell_difference(&column, &want[cell], &got[cell]) {
                failures.push(format!("{at} {column}[{index}]{found}"));
            }
        }
    }
    failures
}

/// 每步之后有变化的表与契约相同。
fn compare_changed(
    at: &str,
    columns: &Value,
    want: &Map<String, Value>,
    (previous, current): (&Value, &Value),
    mask: &Mask,
) -> Vec<String> {
    let mut failures = Vec::new();
    for table in TABLES {
        let changed = previous[table] != current[table];
        let Some(want) = want.get(table) else {
            if changed {
                let rows = mask.apply(&current[table]["rows"]);
                failures.push(format!("{at} 表 {table} 不应变化：{rows}"));
            }
            continue;
        };
        let got = plain(&mask.apply(&current[table]["rows"]));
        failures.extend(compare_rows(at, table, &columns[table], want, &got));
    }
    failures
}

/// 从第一处不同开始的一小段。
fn around(want: &str, got: &str) -> String {
    let same = want.chars().zip(got.chars());
    let at = same.take_while(|(want, got)| want == got).count();
    let part = |text: &str| {
        let part = text.chars().skip(at.saturating_sub(40)).take(200);
        part.collect::<String>()
    };
    format!("期望 …{}\n  实际 …{}", part(want), part(got))
}

fn compare_list(at: &str, what: &str, want: &[String], got: &[String]) -> Option<String> {
    if want == got {
        return None;
    }
    let first = want.iter().zip(got).position(|(want, got)| want != got);
    let first = first.unwrap_or_else(|| want.len().min(got.len()));
    let line = |side: &[String]| side.get(first).cloned().unwrap_or_default();
    Some(format!(
        "{at} 第 {first} 条{what}（共 {} / {}）\n  {}",
        want.len(),
        got.len(),
        around(&line(want), &line(got))
    ))
}

/// 去掉识别出错时本版多写的「媒体识别失败：」；Python 只写异常内容。
fn plain(value: &Value) -> Value {
    let text = value.to_string().replace("媒体识别失败：", "");
    serde_json::from_str(&text).unwrap()
}

/// 日志的可比较形式；用时按真实时间计算，契约里写成 `-`。
fn lines(value: &Value) -> Vec<String> {
    let lines = value.as_array().unwrap().iter();
    lines
        .map(|line| {
            let line = line.to_string();
            let Some((before, after)) = line.split_once("用时 ") else {
                return line;
            };
            let after = after.split_once(" 秒").unwrap().1;
            format!("{before}用时 - 秒{after}")
        })
        .collect()
}

/// 完成事件、Outbox 与历史里的订阅快照换成进度写入后的当前行，规则同 `mp-subscribe` 的 `tests/completion`；`finished`
/// 是这一步之前已有的历史数。
fn expected(contract: &Value, step: &Value, finished: usize) -> (Value, Map<String, Value>) {
    let mut changed = step["changed"].as_object().unwrap().clone();
    let column = |table: &str| contract["columns"][table].clone();
    let table = |table: &str| {
        let rows = changed.get(table).cloned().unwrap_or_else(|| json!([]));
        json!({"columns": column(table), "rows": rows})
    };
    let mut history = table("subscribehistory");
    let earlier: Vec<Value> = {
        let rows = history["rows"].as_array_mut().unwrap();
        let count = finished.min(rows.len());
        rows.drain(..count).collect()
    };
    let renumber = |rows: &mut Value, from: usize| {
        for (index, row) in rows.as_array_mut().unwrap().iter_mut().enumerate() {
            row[0] = json!((from + index + 1).to_string());
        }
    };
    renumber(&mut history["rows"], 0);
    let round = json!({
        "steps": [step],
        "tables": {"subscribehistory": history, "outboxmessage": table("outboxmessage")},
    });
    let (steps, mut tables) = with_current_rows(&round);
    for name in ["subscribehistory", "outboxmessage"] {
        let mut rows = tables[name]["rows"].take();
        if name == "subscribehistory" {
            renumber(&mut rows, finished);
            let rows = rows.as_array_mut().unwrap();
            rows.splice(..0, earlier.iter().cloned());
        }
        if let Some(kept) = changed.get_mut(name) {
            *kept = rows;
        }
    }
    (steps[0]["calls"].clone(), changed)
}

#[tokio::test]
async fn queue_tasks_match_python() {
    let world = World::new("search_flow").await;
    let captured = logs::capture();
    let mut failures = Vec::new();
    let only = std::env::var("FLOW_ONLY").ok();
    let mut steps = 0;
    for scenario in world.contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        if only.as_ref().is_some_and(|only| only != name) {
            continue;
        }
        world.begin(scenario).await;
        captured.take();
        let mut process = world.process(scenario);
        let (mut mask, mut held) = (Mask::default(), Vec::new());
        let mut previous = snapshot(&world.pool, &TABLES).await;
        for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            steps += 1;
            let at = format!("{name}#{index} {}", step["op"].as_str().unwrap());
            let result = execute(&world, &mut process, &mut held, step).await;
            process.flush();
            let (calls, logs) = (Value::Array(world.fakes.take()), captured.take());
            let current = rule_reasons::as_python(&snapshot(&world.pool, &TABLES).await);
            mask.learn(&current);
            // 新订阅入队没有返回值，批次在表里比较
            if step["op"] != "new" && mask.apply(&result) != step["result"] {
                failures.push(format!("{at} 返回 {result}，期望 {}", step["result"]));
            }
            let finished = previous["subscribehistory"]["rows"].as_array().unwrap();
            let (calls_wanted, changed) = expected(&world.contract, step, finished.len());
            let (want, got) = (ordered(&calls_wanted), ordered(&mask.apply(&calls)));
            failures.extend(compare_list(&at, "调用", &want, &got));
            let (want, got) = (lines(&step["logs"]), lines(&plain(&mask.apply(&logs))));
            failures.extend(compare_list(&at, "日志", &want, &got));
            let columns = &world.contract["columns"];
            failures.extend(compare_changed(
                &at,
                columns,
                &changed,
                (&previous, &current),
                &mask,
            ));
            previous = current;
        }
        let batches = scenario["batches"].as_array().map_or(0, Vec::len);
        if world.downloads.used() != batches {
            failures.push(format!("{name} 用了 {} 次批量下载", world.downloads.used()));
        }
    }
    assert!(only.is_some() || steps > 180, "只回放了 {steps} 步");
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures[..failures.len().min(60)].join("\n")
    );
}
