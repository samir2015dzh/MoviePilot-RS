//! 订阅活动与治理日志文案的契约对拍（工单 #78）。
//!
//! `contracts/subscribe_activity/` 由 `scripts/export_subscribe_activity_contract.py` 在 Python 版上导出：
//!
//! - `repository.json`：先建好订阅，再逐步执行队列操作与活动轮次，比较 `subscribeactivity` 全部列的 `::text`
//!   原文（含键顺序）、轮次开始时已保存的内容、每个动作后的计数以及收口结果。
//! - `rules.json`：活动收口、批次进度与两类轮次汇总的文案。
//!
//! 仓储部分需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

#[path = "../../mp-db/tests/support/mod.rs"]
mod test_db;

mod common;
mod world;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::{Mask, TABLES, reset, snapshot};
use jiff::{SignedDuration, Timestamp};
use mp_download::submission::TorrentInfo;
use mp_runtime::clock::ManualClock;
use mp_search::ports::{SearchActivity as _, SiteActivity};
use mp_subscribe::activity::SubscriptionActivity;
use mp_subscribe::round::{
    ActivityResource, ActivityRun, ActivityService, ActivitySite, RoundEnd, RoundError,
    settled_activity,
};
use mp_subscribe_queue::SearchDeferred;
use mp_subscribe_queue::activity::RoundActivity;
use mp_subscribe_queue::model::BatchSnapshot;
use mp_subscribe_queue::observability::{
    DownloadProgress, MatchSummary, ReturnedTask, RoundOutcome, SearchSummary, StopCause,
    batch_finished_count, batch_progress_text, finish_returned_task, inline_search_text,
};
use mp_subscribe_queue::queue::EnqueueRequest;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use test_db::TestDb;
use world::{World, int, maybe, resolve, text};

const ACTIVITY: &str = "subscribeactivity";

fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/subscribe_activity")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn list(value: &Value) -> &Vec<Value> {
    value.as_array().unwrap()
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn count(value: &Value) -> usize {
    usize::try_from(value.as_u64().unwrap_or(0)).unwrap()
}

fn report(failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ---------------------------------------------------------------------------
// 仓储
// ---------------------------------------------------------------------------

/// 契约里一轮活动的非正常结束。
enum End {
    Deferred(SearchDeferred),
    Cancelled,
    Failed,
}

impl RoundError for End {
    fn round_end(&self) -> RoundEnd {
        match self {
            Self::Deferred(error) => error.round_end(),
            Self::Cancelled => RoundEnd::Cancelled,
            Self::Failed => RoundEnd::Failed,
        }
    }
}

fn act(run: &ActivityRun, action: &Value) {
    let ints = |value: &Value| -> Vec<i64> { serde_json::from_value(value.clone()).unwrap() };
    let decision = action["decision"].as_str().unwrap_or_default();
    let reason = action["reason"].as_str();
    match action["do"].as_str().unwrap() {
        "resource" => {
            let resource = ActivityResource {
                site_id: action["site"].as_i64(),
                site_name: string(&action["site_name"]),
                title: string(&action["title"]),
                download: action["download"].as_object().cloned(),
                priority_levels: Vec::new(),
            };
            run.resource(&resource, decision, reason);
        }
        "many" => {
            let start = action["start"].as_i64().unwrap();
            for i in start..start + action["count"].as_i64().unwrap() {
                let resource = ActivityResource {
                    site_id: Some(1),
                    site_name: Some("站点1".into()),
                    title: Some(format!("资源{i}")),
                    download: None,
                    priority_levels: Vec::new(),
                };
                run.resource(&resource, decision, reason);
            }
        }
        "site" => run.site(&ActivitySite {
            site_id: action["site"].as_i64().unwrap(),
            name: action["name"].as_str().unwrap_or_default(),
            candidates: action["candidates"].as_i64().unwrap(),
            status: action["status"].as_str().unwrap(),
            attempted: action["attempted"].as_bool(),
        }),
        "plan" => run.plan_sites(&ints(&action["sites"])),
        "discover" => run.discover(action["candidates"].as_i64().unwrap()),
        "detail" => run.set_detail(action["name"].as_str().unwrap(), action["value"].clone()),
        "status" => run.set_status(action["value"].as_str().unwrap()),
        "started_at" => run.set_started_at(action["value"].as_str().unwrap()),
        other => panic!("未知动作 {other}"),
    }
}

/// 一轮活动：返回开始时已保存的行与每个动作后的计数。
async fn round(world: &World, args: &Map<String, Value>) -> Value {
    let mut conn = world.pool.acquire().await.unwrap();
    let subscribe = mp_subscribe::repository::get(&mut conn, int(args, "subscription_id"))
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    let service = ActivityService::new(world.pool.clone(), world.clock.clone());
    let (mut opened, mut counts) = (Vec::new(), Vec::new());
    let (kind, source) = (text(args, "kind"), text(args, "source"));
    let work = async |run: Arc<ActivityRun>| {
        let rows: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT status, counts::text, details::text, tracking::text FROM subscribeactivity WHERE event_id = $1",
        )
        .bind(run.event_id())
        .fetch_all(&world.pool)
        .await
        .unwrap();
        opened.extend(rows.into_iter().map(|row| json!(row)));
        world.clock.advance(SignedDuration::from_secs(1));
        for action in list(&args["actions"]) {
            act(&run, action);
            counts.push(json!(
                serde_json::to_string(&run.snapshot().counts).unwrap()
            ));
        }
        match &args["end"] {
            Value::Null => Ok(()),
            Value::String(end) if end == "cancelled" => Err(End::Cancelled),
            Value::String(_) => Err(End::Failed),
            end => Err(End::Deferred(SearchDeferred::new(
                end["retry_at"].as_str().unwrap().to_owned(),
                serde_json::from_value(end["site_ids"].clone()).unwrap(),
                None,
                None,
            ))),
        }
    };
    let result = service
        .scope(&subscribe, kind, source, maybe(args, "run_id"), work)
        .await;
    assert_eq!(result.is_err(), !args["end"].is_null());
    json!({"opened": opened, "counts": counts})
}

const fn outcome_name(outcome: RoundOutcome) -> &'static str {
    match outcome {
        RoundOutcome::Completed => "completed",
        RoundOutcome::Skipped => "skipped",
        RoundOutcome::Failed => "failed",
        RoundOutcome::Cancelled => "cancelled",
        RoundOutcome::Requeued => "requeued",
    }
}

async fn returned(world: &World, args: &Map<String, Value>) -> Value {
    let flag = |name: &str| args[name].as_bool().unwrap();
    let stop = StopCause::decide(flag("expired"), flag("stopped"), flag("cancel"));
    let task = ReturnedTask {
        task_id: text(args, "task_id"),
        lease_token: text(args, "lease"),
        download: DownloadProgress {
            started: flag("started"),
            incremental: flag("incremental"),
            scan_finished: flag("scan_finished"),
        },
        stop,
        result_message: maybe(args, "message"),
    };
    let outcome = finish_returned_task(&world.queue, &task).await.unwrap();
    json!([outcome_name(outcome), stop.map(StopCause::as_str)])
}

#[tokio::test]
async fn activity_matches_python_step_by_step() {
    let contract = contract("repository.json");
    let db = TestDb::create("activity_contract").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let start: Timestamp = contract["start"].as_str().unwrap().parse().unwrap();
    let mut failures = Vec::new();
    let mut steps = 0;
    for scenario in list(&contract["scenarios"]) {
        let name = scenario["name"].as_str().unwrap();
        reset(&pool, list(&contract["seed"])).await;
        let mut world = World::new(&pool, start);
        let (mut saved, mut mask) = (HashMap::new(), Mask::default());
        let mut expected = json!([]);
        for (index, step) in list(&scenario["steps"]).iter().enumerate() {
            let op = step["op"].as_str().unwrap();
            let raw = step["args"].as_object().unwrap();
            let args: Map<String, Value> = raw
                .iter()
                .map(|(key, value)| (key.clone(), resolve(value, &saved)))
                .collect();
            let result = match op {
                "round" => round(&world, &args).await,
                "returned" => returned(&world, &args).await,
                // 非法终态由 #75 的对拍核对，这里只看它没有留下活动。
                _ => world.run(op, &args).await.unwrap_or_default(),
            };
            if let Some(key) = raw.get("save") {
                saved.insert(key.as_str().unwrap().to_owned(), result.clone());
            }
            let current = snapshot(&pool, &[&TABLES[..], &[ACTIVITY]].concat()).await;
            mask.learn(&current);
            if let Some(rows) = step.get("rows") {
                expected = rows.clone();
            }
            assert_eq!(current[ACTIVITY]["columns"], contract["columns"]);
            let rows = mask.apply(&current[ACTIVITY]["rows"]);
            if rows != expected {
                failures.push(format!(
                    "{name}#{index} {op}\n  期望 {expected}\n  实际 {rows}"
                ));
            }
            if let Some(want) = step.get("result") {
                let got = mask.apply(&result);
                if got != *want {
                    failures.push(format!("{name}#{index} {op}\n  期望 {want}\n  实际 {got}"));
                }
            }
            steps += 1;
        }
    }
    report(&failures);
    assert_eq!(json!(steps), contract["meta"]["steps"]);
}

/// 一个订阅与它的队列。
async fn seeded(pool: &PgPool, ids: &[i64]) -> World {
    mp_db::prepare_database(pool).await.unwrap();
    for id in ids {
        sqlx::query(
            "INSERT INTO subscribe (id, name, type, state, username, activity_key) OVERRIDING SYSTEM VALUE \
             VALUES ($1, '示例剧', '电视剧', 'R', 'user', 'key-' || $1)",
        )
        .bind(i32::try_from(*id).unwrap())
        .execute(pool)
        .await
        .unwrap();
    }
    World::new(pool, "2026-12-10T08:00:00Z".parse().unwrap())
}

fn request(ids: &[i64]) -> EnqueueRequest<'_> {
    EnqueueRequest {
        subscription_ids: ids,
        source: "manual",
        priority: 100,
        available_at: HashMap::default(),
        refresh_pending: false,
    }
}

/// 活动写不进去时只撤销活动部分，入队、收口、释放与取消照常提交。
#[tokio::test]
async fn activity_failures_do_not_affect_the_queue() {
    let db = TestDb::create("activity_failure").await;
    let pool = db.pool().await;
    let world = seeded(&pool, &[1, 2, 3]).await;
    sqlx::query("ALTER TABLE subscribeactivity ADD CONSTRAINT broken CHECK (false)")
        .execute(&pool)
        .await
        .unwrap();
    let batch = world.queue.enqueue(&request(&[1, 2, 3])).await.unwrap();
    assert_eq!(batch.created_count, 3);
    let task = world.queue.claim_next("w", 60).await.unwrap().unwrap();
    let lease = task.lease_token.as_deref().unwrap();
    // 轮次自身的保存失败同样不影响业务结果。
    let mut conn = pool.acquire().await.unwrap();
    let subscribe = mp_subscribe::repository::get(&mut conn, 1)
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    let service = ActivityService::new(pool.clone(), world.clock.clone());
    let result: Result<i32, SearchDeferred> = service
        .scope(
            &subscribe,
            "search",
            "manual",
            Some(&task.task_id),
            async |_| Ok(7),
        )
        .await;
    assert_eq!(result.unwrap(), 7);
    // 已有活动而更新失败：换一条约束外的旧记录。
    sqlx::query("ALTER TABLE subscribeactivity DROP CONSTRAINT broken")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO subscribeactivity (activity_key, event_id, kind, source, status, started_at, counts, details, tracking) \
         SELECT 'key-1', task_id, 'search', 'manual', 'waiting', '2026-12-10T08:00:00.000+00:00', '{}', '{}', '{}' \
         FROM subscriptionsearchtask",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("ALTER TABLE subscribeactivity ADD CONSTRAINT broken CHECK (status = 'waiting')")
        .execute(&pool)
        .await
        .unwrap();
    let finished = world
        .queue
        .finish_task(&task.task_id, lease, "completed".parse().unwrap(), None)
        .await;
    assert!(finished.unwrap());
    let task = world.queue.claim_next("w", 60).await.unwrap().unwrap();
    let lease = task.lease_token.as_deref().unwrap();
    assert!(
        world
            .queue
            .release_task(&task.task_id, lease, true)
            .await
            .unwrap()
    );
    assert!(
        world
            .queue
            .request_cancel(&batch.batch.batch_id)
            .await
            .unwrap()
    );
    let states: Vec<String> =
        sqlx::query_scalar("SELECT state FROM subscriptionsearchtask ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(states, ["completed", "cancelled", "cancelled"]);
    let left: Vec<String> = sqlx::query_scalar("SELECT status FROM subscribeactivity ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(left, ["waiting"; 3]);
}

/// 入队、取消与轮次保存并发时不会死锁，每个任务只有一条活动且最终都已收口。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_changes_keep_one_activity_per_task() {
    let db = TestDb::create("activity_concurrent").await;
    let pool = db.pool().await;
    let ids: Vec<i64> = (1..=6).collect();
    let world = Arc::new(seeded(&pool, &ids).await);
    for _ in 0..5 {
        let mut jobs = tokio::task::JoinSet::new();
        for turn in 0..4 {
            let (world, mut ids) = (Arc::clone(&world), ids.clone());
            jobs.spawn(async move {
                if turn % 2 == 1 {
                    ids.reverse();
                }
                let queued = world.queue.enqueue(&request(&ids)).await.unwrap();
                if let Some(task) = world.queue.claim_next("w", 600).await.unwrap() {
                    let lease = task.lease_token.as_deref().unwrap();
                    let state = "completed".parse().unwrap();
                    world
                        .queue
                        .finish_task(&task.task_id, lease, state, None)
                        .await
                        .unwrap();
                }
                for batch in &queued.active_batch_ids {
                    world.queue.request_cancel(batch).await.unwrap();
                }
            });
        }
        while let Some(job) = jobs.join_next().await {
            job.unwrap();
        }
        while let Some(task) = world.queue.claim_next("w", 600).await.unwrap() {
            let lease = task.lease_token.as_deref().unwrap();
            let state = "completed".parse().unwrap();
            world
                .queue
                .finish_task(&task.task_id, lease, state, None)
                .await
                .unwrap();
        }
    }
    let (tasks, activities, open): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM subscriptionsearchtask), count(*), \
         count(*) FILTER (WHERE status IN ('waiting', 'running')) FROM subscribeactivity",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((tasks, open), (activities, 0));
}

/// 搜索核心报告的事实经适配写入活动，且只留标题、站点与结论，不含地址与凭据。
#[tokio::test]
async fn search_facts_are_recorded_without_credentials() {
    let db = TestDb::create("activity_adapter").await;
    let pool = db.pool().await;
    seeded(&pool, &[1]).await;
    let mut conn = pool.acquire().await.unwrap();
    let subscribe = mp_subscribe::repository::get(&mut conn, 1)
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    let clock = Arc::new(ManualClock::new("2026-12-10T08:00:00Z".parse().unwrap()));
    let service = ActivityService::new(pool.clone(), clock);
    let work = async |run: Arc<ActivityRun>| {
        let activity = RoundActivity(run);
        activity.plan_sites(&[1, 2]);
        activity.site(SiteActivity {
            site_id: 1,
            name: "站点甲".into(),
            candidates: 3,
            status: "completed".into(),
            attempted: Some(true),
        });
        assert_eq!(activity.discovered(), 3);
        activity.discover(2);
        activity.set_discovered(activity.discovered() - 1);
        let torrent = TorrentInfo::from_dict(
            json!({
                "site": 1, "site_name": "站点甲", "title": "资源甲", "description": "副标题",
                "site_cookie": "uid=1; pass=SECRET", "site_ua": "SECRET", "site_apikey": "SECRET",
                "enclosure": "https://a.example/dl?id=1&passkey=SECRET",
                "page_url": "https://a.example/details.php?id=1&passkey=SECRET",
            })
            .as_object()
            .unwrap(),
        );
        activity.resource(&torrent, "rejected", Some("分辨率不符"));
        activity.resource(&torrent, "qualified", None);
        Ok::<_, SearchDeferred>(())
    };
    service
        .scope(&subscribe, "search", "manual", Some("run"), work)
        .await
        .unwrap();
    let (counts, stored): (String, String) =
        sqlx::query_as("SELECT counts::text, a::text FROM subscribeactivity a")
            .fetch_one(&pool)
            .await
            .unwrap();
    let counts: Value = serde_json::from_str(&counts).unwrap();
    assert_eq!(
        [
            &counts["sites"],
            &counts["discovered"],
            &counts["qualified"]
        ],
        [2, 4, 1]
    );
    for forbidden in ["SECRET", "https://", "passkey", "cookie", "enclosure"] {
        assert!(!stored.contains(forbidden), "{forbidden}: {stored}");
    }
}

// ---------------------------------------------------------------------------
// 规则
// ---------------------------------------------------------------------------

fn batch(raw: &Value) -> Option<BatchSnapshot> {
    let number = |name: &str| raw[name].as_i64().unwrap();
    raw.is_object().then(|| BatchSnapshot {
        batch_id: "b".into(),
        source: "manual".into(),
        state: raw["state"].as_str().unwrap().into(),
        priority: 0,
        total_count: 0,
        finished_count: number("finished_count"),
        failed_count: number("failed_count"),
        cancelled_count: number("cancelled_count"),
        skipped_count: number("skipped_count"),
        cancel_requested: false,
        created_at: String::new(),
        updated_at: String::new(),
        started_at: None,
        finished_at: None,
        last_error: None,
    })
}

fn outcome(value: &Value) -> Option<RoundOutcome> {
    use RoundOutcome::{Cancelled, Completed, Failed, Requeued, Skipped};
    let all = [Completed, Skipped, Failed, Cancelled, Requeued];
    all.into_iter()
        .find(|outcome| value.as_str() == Some(outcome_name(*outcome)))
}

/// 契约中活动的文本形式，键顺序与 Python dataclass 相同。
fn activity_text(event: &SubscriptionActivity) -> String {
    json!({
        "activity_key": event.activity_key, "event_id": event.event_id, "kind": event.kind, "source": event.source,
        "status": event.status, "started_at": event.started_at, "finished_at": event.finished_at,
        "counts": event.counts, "details": event.details, "tracking": event.tracking,
    })
    .to_string()
}

#[test]
fn rules_match_python_contract() {
    let contract = contract("rules.json");
    let now: Timestamp = contract["meta"]["fixed_utc"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    for case in list(&contract["settled"]) {
        let raw = &case["event"];
        let field = |name: &str| raw[name].as_str().unwrap().to_owned();
        let event = SubscriptionActivity {
            activity_key: field("activity_key"),
            event_id: field("event_id"),
            kind: field("kind"),
            source: field("source"),
            status: field("status"),
            started_at: field("started_at"),
            details: raw["details"].as_object().unwrap().clone(),
            ..SubscriptionActivity::default()
        };
        let state = case["state"].as_str().unwrap();
        let settled = settled_activity(&event, state, case["finished_at"].as_str(), now);
        let settled = settled.as_ref().map(activity_text);
        assert_eq!(settled, string(&case["result"]), "{case}");
    }
    for case in list(&contract["progress"]) {
        let batch = batch(&case["batch"]);
        assert_eq!(case["text"], batch_progress_text(batch.as_ref()), "{case}");
        assert_eq!(
            case["finished"],
            batch_finished_count(batch.as_ref(), 5),
            "{case}"
        );
    }
    for case in list(&contract["inline"]) {
        let text = inline_search_text(count(&case["total"]), count(&case["finished"]));
        assert_eq!(case["text"], text, "{case}");
    }
    for case in list(&contract["matches"]) {
        let mut summary = MatchSummary::from_candidates(list(&case["sites"]).iter().map(count));
        summary.total = count(&case["total"]);
        summary.release_failures = count(&case["release_failures"]);
        assert_eq!(case["start"], summary.start_log(), "{case}");
        for record in list(&case["records"]) {
            summary.record(outcome(&record[0]), record[1].as_str());
        }
        let elapsed = Duration::from_secs_f64(case["elapsed"].as_f64().unwrap());
        assert_eq!(case["finish"], summary.finish_log(elapsed), "{case}");
        assert_eq!(case["state"], summary.state(), "{case}");
        let data = |current| serde_json::to_string(&summary.as_data(current)).unwrap();
        assert_eq!(case["data"], data(None), "{case}");
        assert_eq!(case["data_current"], data(Some(7)), "{case}");
    }
    for case in list(&contract["searches"]) {
        let source = case["source"].as_str().unwrap();
        let mut summary = SearchSummary::new(source, count(&case["requested"]));
        summary.coalesced = count(&case["coalesced"]);
        summary.release_failures = count(&case["release_failures"]);
        summary.consumer_conflicts = count(&case["consumer_conflicts"]);
        summary.stopped = case["stopped"] == true;
        summary.round_failed = case["round_failed"] == true;
        for site in case["sites"].as_array().into_iter().flatten() {
            let id = site[0].as_i64().unwrap();
            summary.site_metrics.record_request(id, count(&site[1]));
        }
        for _ in 0..count(&case["budget_release_failures"]) {
            summary.site_metrics.record_release_failure();
        }
        assert_eq!(case["start"], summary.start_log(), "{case}");
        for record in list(&case["records"]) {
            summary.record(outcome(&record[0]).unwrap(), record[1].as_str());
        }
        let elapsed = Duration::from_secs_f64(case["elapsed"].as_f64().unwrap());
        let finish = summary.finish_log(batch(&case["batch"]).as_ref(), elapsed);
        assert_eq!(case["finish"], finish, "{case}");
        assert_eq!(count(&case["processed"]), summary.processed(), "{case}");
        let conflicts = json!([summary.admission_conflicts, summary.ttl_timeouts]);
        assert_eq!(case["conflicts"], conflicts, "{case}");
    }
}
