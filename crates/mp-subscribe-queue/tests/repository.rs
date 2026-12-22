//! 仓储契约逐步对拍：在真实 `PostgreSQL` 上回放 `contracts/subscribe_execution/repository.json`，
//! 每一步比较返回值与四张表的全部列。需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::{Mask, TABLES, contract, reset, tables};
use jiff::{SignedDuration, Timestamp};
use mp_runtime::clock::{Clock, ManualClock};
use mp_search::ports::{AcquireError, BudgetClaim, Observation, SiteBudget, StopFlag, WaitReason};
use mp_site_access::SearchOutcome;
use mp_subscribe_queue::budget::{BudgetOptions, QueueTask};
use mp_subscribe_queue::model::{BatchSnapshot, TaskSnapshot};
use mp_subscribe_queue::queue::{Deferral, EnqueueRequest};
use mp_subscribe_queue::session::SessionSnapshot;
use mp_subscribe_queue::{
    BudgetMetrics, QueueError, QueueResult, SearchDeferred, SearchQueue, SessionStore, SiteStore,
    SubscriptionSiteBudget,
};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use support::TestDb;

fn batch_json(b: &BatchSnapshot) -> Value {
    json!({
        "batch_id": b.batch_id, "source": b.source, "state": b.state, "priority": b.priority,
        "total_count": b.total_count, "finished_count": b.finished_count, "failed_count": b.failed_count,
        "cancelled_count": b.cancelled_count, "skipped_count": b.skipped_count,
        "cancel_requested": b.cancel_requested, "created_at": b.created_at, "updated_at": b.updated_at,
        "started_at": b.started_at, "finished_at": b.finished_at, "last_error": b.last_error,
    })
}

fn task_json(t: &TaskSnapshot) -> Value {
    json!({
        "task_id": t.task_id, "batch_id": t.batch_id, "subscription_id": t.subscription_id, "source": t.source,
        "priority": t.priority, "position": t.position, "state": t.state, "phase": t.phase,
        "attempt_count": t.attempt_count, "cancel_requested": t.cancel_requested, "lease_token": t.lease_token,
        "created_at": t.created_at, "updated_at": t.updated_at, "available_at": t.available_at,
        "started_at": t.started_at, "finished_at": t.finished_at, "last_error": t.last_error,
        "current_site_id": t.current_site_id, "pending_site_ids": t.pending_site_ids,
    })
}

fn session_json(s: &SessionSnapshot) -> Value {
    json!({"task_id": s.task_id, "version": s.version, "payload": s.payload})
}

fn optional<T>(value: Option<&T>, project: impl FnOnce(&T) -> Value) -> Value {
    value.map_or(Value::Null, project)
}

fn text<'a>(args: &'a Map<String, Value>, name: &str) -> &'a str {
    args[name].as_str().unwrap_or_else(|| panic!("缺少 {name}"))
}

fn maybe<'a>(args: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    args.get(name).and_then(Value::as_str)
}

fn int(args: &Map<String, Value>, name: &str) -> i64 {
    args[name].as_i64().unwrap()
}

fn ids(value: Option<&Value>) -> Option<Vec<i64>> {
    serde_json::from_value(value.cloned().unwrap_or_default()).unwrap()
}

/// `$名称.字段` 取之前某步的结果。
fn resolve(value: &Value, saved: &HashMap<String, Value>) -> Value {
    let Some(path) = value.as_str().and_then(|text| text.strip_prefix('$')) else {
        return value.clone();
    };
    let mut parts = path.split('.');
    let mut found = &saved[parts.next().unwrap()];
    for part in parts {
        found = &found[part];
    }
    found.clone()
}

struct Budget {
    budget: SubscriptionSiteBudget,
    stop: StopFlag,
}

struct World {
    pool: PgPool,
    clock: Arc<ManualClock>,
    queue: SearchQueue,
    sessions: SessionStore,
    sites: SiteStore,
    budgets: HashMap<String, Budget>,
    metrics: HashMap<String, Arc<BudgetMetrics>>,
}

impl World {
    #[allow(clippy::too_many_lines)]
    async fn run(&mut self, op: &str, args: &Map<String, Value>) -> QueueResult<Value> {
        let task = || (text(args, "task_id"), text(args, "lease"));
        Ok(match op {
            "advance" => {
                let step = SignedDuration::from_secs_f64(args["seconds"].as_f64().unwrap());
                self.clock.advance(step);
                Value::Null
            }
            "sql" => {
                sqlx::query(AssertSqlSafe(text(args, "statement").to_owned()))
                    .execute(&self.pool)
                    .await?;
                Value::Null
            }
            "enqueue" => {
                let available = args.get("available_at").and_then(Value::as_object);
                let result = self
                    .queue
                    .enqueue(&EnqueueRequest {
                        subscription_ids: &ids(args.get("ids")).unwrap(),
                        source: text(args, "source"),
                        priority: int(args, "priority"),
                        available_at: available
                            .into_iter()
                            .flatten()
                            .map(|(id, at)| (id.parse().unwrap(), at.as_str().unwrap().to_owned()))
                            .collect(),
                        refresh_pending: args.get("refresh") == Some(&json!(true)),
                    })
                    .await?;
                json!({
                    "batch": batch_json(&result.batch), "created_count": result.created_count,
                    "coalesced_count": result.coalesced_count, "active_batch_ids": result.active_batch_ids,
                })
            }
            "claim" => optional(
                self.queue
                    .claim_next(text(args, "owner"), int(args, "lease"))
                    .await?
                    .as_ref(),
                task_json,
            ),
            "phase" => {
                let site = args.get("site_id").and_then(Value::as_i64);
                let (id, lease) = task();
                json!(
                    self.queue
                        .update_task_phase(id, lease, text(args, "phase"), site)
                        .await?
                )
            }
            "finish" => {
                let (id, lease) = task();
                let outcome = text(args, "state").parse()?;
                json!(
                    self.queue
                        .finish_task(id, lease, outcome, maybe(args, "error"))
                        .await?
                )
            }
            "release" => {
                let (id, lease) = task();
                let cancelled = args.get("cancelled") == Some(&json!(true));
                json!(self.queue.release_task(id, lease, cancelled).await?)
            }
            "defer" => {
                let (id, lease) = task();
                let pending = ids(args.get("pending"));
                let deferral = Deferral {
                    available_at: text(args, "available_at"),
                    phase: maybe(args, "phase").unwrap_or("waiting_site_budget"),
                    message: maybe(args, "message"),
                    pending_site_ids: pending.as_deref(),
                };
                json!(self.queue.defer_task(id, lease, &deferral).await?)
            }
            "defer_sites" => {
                let (id, lease) = task();
                let reason = match text(args, "reason") {
                    "rate_limit" => WaitReason::RateLimit,
                    "busy" => WaitReason::Busy,
                    other => panic!("未知原因 {other}"),
                };
                let deferred = SearchDeferred::new(
                    text(args, "retry_at").to_owned(),
                    ids(args.get("sites")).unwrap(),
                    Some(reason),
                    maybe(args, "message").map(str::to_owned),
                );
                json!(self.queue.defer_for_sites(id, lease, &deferred).await?)
            }
            "cancelled" => json!(
                self.queue
                    .is_cancel_requested(text(args, "task_id"))
                    .await?
            ),
            "cancel" => json!(self.queue.request_cancel(text(args, "batch_id")).await?),
            "batch" => optional(
                self.queue.get_batch(text(args, "batch_id")).await?.as_ref(),
                batch_json,
            ),
            "claim_site" => {
                let claim = self
                    .sites
                    .claim_site(
                        int(args, "site_id"),
                        text(args, "owner"),
                        int(args, "lease"),
                        args["interval"].as_f64().unwrap(),
                    )
                    .await?;
                json!({
                    "site_id": claim.site_id, "acquired": claim.acquired, "retry_at": claim.retry_at,
                    "consecutive_failures": claim.consecutive_failures, "lease_token": claim.lease_token,
                    "wait_reason": claim.wait_reason.map(WaitReason::as_str), "last_error": claim.last_error,
                })
            }
            "finish_site" => json!(
                self.sites
                    .finish_site(
                        int(args, "site_id"),
                        text(args, "lease"),
                        text(args, "outcome"),
                        text(args, "next"),
                        maybe(args, "error"),
                    )
                    .await?
            ),
            _ if op.starts_with("session_") => self.session(op, args).await?,
            _ => self.budget(op, args).await,
        })
    }

    async fn session(&self, op: &str, args: &Map<String, Value>) -> QueueResult<Value> {
        let snapshot = args.get("snapshot").map(|s| SessionSnapshot {
            task_id: s["task_id"].as_str().unwrap().to_owned(),
            version: s["version"].as_i64().unwrap(),
            payload: s["payload"].as_str().unwrap().to_owned(),
        });
        let lease = maybe(args, "lease");
        let result = match op {
            "session_get" => self.sessions.get(text(args, "task_id")).await?,
            "session_create" => {
                self.sessions
                    .create(text(args, "task_id"), text(args, "payload"), lease)
                    .await?
            }
            "session_save" => {
                self.sessions
                    .save(&snapshot.unwrap(), text(args, "payload"), lease)
                    .await?
            }
            "session_delete" => {
                self.sessions.delete(&snapshot.unwrap(), lease).await?;
                None
            }
            other => panic!("未知操作 {other}"),
        };
        Ok(optional(result.as_ref(), session_json))
    }

    async fn budget(&mut self, op: &str, args: &Map<String, Value>) -> Value {
        if op == "budget" {
            let metrics = self
                .metrics
                .entry(text(args, "metrics").to_owned())
                .or_default();
            let host = QueueTask {
                queue: self.queue.clone(),
                task_id: text(args, "task_id").to_owned(),
                lease_token: text(args, "lease").to_owned(),
            };
            let stop = StopFlag::default();
            let owner = format!("{}:{}", text(args, "owner"), host.task_id);
            let options = BudgetOptions {
                stop: stop.clone(),
                pending_site_ids: ids(args.get("pending")),
                metrics: Arc::clone(metrics),
                ..BudgetOptions::new(owner, Arc::new(host))
            };
            let clock: Arc<dyn Clock> = self.clock.clone();
            let budget = SubscriptionSiteBudget::new(self.pool.clone(), clock, options);
            let pending = budget.pending_site_ids();
            let name = text(args, "name").to_owned();
            self.budgets.insert(name, Budget { budget, stop });
            return json!(pending);
        }
        if op == "metrics" {
            let m = self.metrics[text(args, "metrics")].snapshot();
            return json!({
                "site_count": m.site_count, "request_count": m.request_count, "candidate_count": m.candidate_count,
                "failure_count": m.failure_count, "cooldown_skip_count": m.cooldown_skip_count,
                "release_failure_count": m.release_failure_count, "cooldown_seconds": m.cooldown_seconds,
            });
        }
        let Budget { budget, stop } = &self.budgets[text(args, "budget")];
        match op {
            "stop" => stop.stop(),
            "acquire" => {
                let interval = args["interval"].as_f64().unwrap();
                return match budget.acquire(int(args, "site_id"), interval).await {
                    Ok(claim) => json!({
                        "site_id": claim.site_id, "retry_at": claim.retry_at,
                        "consecutive_failures": claim.consecutive_failures, "lease_token": claim.lease_token,
                    }),
                    Err(AcquireError::Unavailable(error)) => json!({
                        "message": error.to_string(),
                        "unavailable": {
                            "site_id": error.site_id, "retry_at": error.retry_at,
                            "wait_reason": error.wait_reason.map(WaitReason::as_str),
                            "consecutive_failures": error.consecutive_failures, "last_error": error.last_error,
                        },
                    }),
                    Err(AcquireError::Cancelled) => json!({"cancelled": true}),
                    Err(AcquireError::Failed(error)) => panic!("{error}"),
                };
            }
            "budget_finish" => {
                let claim = &args["claim"];
                let claim = BudgetClaim {
                    site_id: claim["site_id"].as_i64().unwrap(),
                    retry_at: claim["retry_at"].as_str().unwrap().to_owned(),
                    consecutive_failures: claim["consecutive_failures"].as_i64().unwrap(),
                    lease_token: claim["lease_token"].as_str().map(str::to_owned),
                };
                let observation = Observation {
                    attempted: args["attempted"].as_bool().unwrap(),
                    outcome: outcome(text(args, "outcome")),
                    error: maybe(args, "error").map(str::to_owned),
                    raw_count: None,
                    has_more: None,
                };
                let deferral = args["deferral"].as_f64().unwrap();
                return json!(budget.finish(&claim, &observation, deferral).await.unwrap());
            }
            "record_request" => {
                let candidates = usize::try_from(int(args, "candidates")).unwrap();
                budget.record_request(int(args, "site_id"), candidates);
            }
            "record_success" => budget.record_success(int(args, "site_id")),
            "release_failure" => budget.record_release_failure(),
            "has_success" => return json!(budget.has_successful_site()),
            other => panic!("未知操作 {other}"),
        }
        Value::Null
    }
}

fn outcome(value: &str) -> SearchOutcome {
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
    .find(|outcome| outcome.as_str() == value)
    .unwrap()
}

#[tokio::test]
async fn repository_matches_python_step_by_step() {
    let contract = contract("repository.json");
    let db = TestDb::create("exec_contract").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let start: Timestamp = contract["start"].as_str().unwrap().parse().unwrap();
    let mut failures = Vec::new();
    let mut steps = 0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        reset(&pool, &[]).await;
        let clock = Arc::new(ManualClock::new(start));
        let mut world = World {
            pool: pool.clone(),
            clock: clock.clone(),
            queue: SearchQueue::new(pool.clone(), clock.clone()),
            sessions: SessionStore::new(pool.clone(), clock.clone()),
            sites: SiteStore::new(pool.clone(), clock.clone()),
            budgets: HashMap::new(),
            metrics: HashMap::new(),
        };
        let mut saved = HashMap::new();
        let mut mask = Mask::default();
        let mut expected: HashMap<&str, Value> =
            TABLES.iter().map(|table| (*table, json!([]))).collect();
        for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let op = step["op"].as_str().unwrap();
            let raw = step["args"].as_object().unwrap();
            let args = raw
                .iter()
                .map(|(key, value)| (key.clone(), resolve(value, &saved)))
                .collect();
            let result = match world.run(op, &args).await {
                Ok(value) => value,
                Err(error @ QueueError::Outcome(_)) => {
                    json!({"error": "ValueError", "message": error.to_string()})
                }
                Err(error) => panic!("{name}#{index} {op}：{error}"),
            };
            if let Some(key) = raw.get("save") {
                saved.insert(key.as_str().unwrap().to_owned(), result.clone());
            }
            let current = tables(&pool).await;
            mask.learn(&current);
            for table in TABLES {
                if let Some(rows) = step["changed"].get(table) {
                    expected.insert(table, rows.clone());
                }
                assert_eq!(current[table]["columns"], contract["columns"][table]);
                let rows = mask.apply(&current[table]["rows"]);
                if rows != expected[table] {
                    failures.push(format!(
                        "{name}#{index} {op} {raw:?} 表 {table}\n  期望 {}\n  实际 {rows}",
                        expected[table]
                    ));
                }
            }
            let result = mask.apply(&result);
            if result != step["result"] {
                failures.push(format!(
                    "{name}#{index} {op} {raw:?}\n  期望 {}\n  实际 {result}",
                    step["result"]
                ));
            }
            steps += 1;
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(json!(steps), contract["meta"]["steps"]);
}
