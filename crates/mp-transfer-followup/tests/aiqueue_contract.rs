//! 回放 `contracts/transfer_followup/aiqueue.json`（需要 PostgreSQL：`MOVIEPILOT_TEST_PG_URL`）。
//!
//! Python `TransferAiQueueService` 与事务仓储在一次性库上执行同一操作序列；每步的结果或错误、对执行
//! 端口的调用、认领令牌序列、`transferaiqueue` 全部列与 `outboxmessage` 行（含载荷原文）必须逐字节相同。
//! 时钟、令牌与执行端口都是确定性替身。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use jiff::SignedDuration;
use mp_history::recovery::ReplanRequest;
use mp_history::{FailedRetryCache, HistoryClock};
use mp_runtime::clock::{Clock, ManualClock};
use mp_runtime::event::BoxFuture;
use mp_transfer::error::{TransferError, TransferResult};
use mp_transfer_followup::aiqueue::{
    AiQueueReplan, AiQueueSettings, DEFAULT_LEASE_SECONDS, TransferAiQueueService, item_to_map,
};
use mp_transfer_followup::error::AiQueueError;
use mp_transfer_followup::execution::{ExecutionSnapshot, ReplanOutcome, TransferExecutionPort};
use serde_json::{Map, Value, json};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{AssertSqlSafe, Row};
use support::TestDb;

fn fixture() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/transfer_followup/aiqueue.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("解析契约")
}

fn same(actual: &Value, expected: &Value, context: &str) {
    assert_eq!(
        serde_json::to_string(actual).unwrap(),
        serde_json::to_string(expected).unwrap(),
        "{context}"
    );
}

/// 执行端口替身：快照按任务返回，授权与重新规划依次取预设结果，全部调用按 Python 参数记录。
#[derive(Default)]
struct StubPort {
    snapshots: Mutex<Map<String, Value>>,
    grants: Mutex<Vec<bool>>,
    replans: Mutex<Vec<Value>>,
    calls: Mutex<Vec<Value>>,
}

impl StubPort {
    fn from_scenario(scenario: &Value) -> Self {
        let list = |key: &str| {
            scenario
                .get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        Self {
            snapshots: Mutex::new(
                scenario
                    .get("snapshots")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
            ),
            grants: Mutex::new(list("grant").iter().map(|v| v.as_bool().unwrap()).collect()),
            replans: Mutex::new(list("replan")),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn take_calls(&self) -> Vec<Value> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl TransferExecutionPort for StubPort {
    fn get_snapshot<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFuture<'a, TransferResult<Option<ExecutionSnapshot>>> {
        self.calls
            .lock()
            .unwrap()
            .push(json!({"get_snapshot": {"task_id": task_id}}));
        let snapshot = self.snapshots.lock().unwrap().get(task_id).map(|s| {
            stub_snapshot(
                task_id,
                s["state"].as_str().unwrap(),
                s["terminal_history_id"]
                    .as_i64()
                    .map(|id| i32::try_from(id).unwrap()),
                0,
                Vec::new(),
            )
        });
        Box::pin(async move { Ok(snapshot) })
    }

    fn grant_manual_identity_authorization<'a>(
        &'a self,
        history_id: i32,
        task_id: &'a str,
        settlement_revision: i32,
    ) -> BoxFuture<'a, TransferResult<bool>> {
        self.calls.lock().unwrap().push(json!({"grant": {
            "history_id": history_id, "task_id": task_id, "settlement_revision": settlement_revision,
        }}));
        let granted = self.grants.lock().unwrap().remove(0);
        Box::pin(async move { Ok(granted) })
    }

    fn request_replan<'a>(
        &'a self,
        request: &'a ReplanRequest,
        _raw_max_failed_retries: i64,
    ) -> BoxFuture<'a, TransferResult<ReplanOutcome>> {
        self.calls.lock().unwrap().push(json!({"replan": {
            "history_id": request.history_id,
            "task_id": request.task_id,
            "settlement_revision": request.settlement_revision,
            "media_source": request.media_source,
            "media_id": request.media_id,
            "media_type": request.media_type,
            "season": request.season,
            "episode": request.episode,
            "requested_by": request.requested_by,
        }}));
        let outcome = self.replans.lock().unwrap().remove(0);
        let message = outcome["message"].as_str().unwrap().to_owned();
        let result = match outcome.get("raise").and_then(Value::as_str) {
            Some("ValueError") => Err(TransferError::Invalid(message)),
            Some(_) => Err(TransferError::ExecutionConflict(message)),
            None => Ok(ReplanOutcome {
                accepted: outcome["accepted"].as_bool().unwrap(),
                message,
            }),
        };
        Box::pin(async move { result })
    }
}

/// 一个场景的运行环境。
struct Harness {
    service: TransferAiQueueService,
    port: Arc<StubPort>,
    clock: Arc<ManualClock>,
    tokens: Arc<Mutex<Vec<String>>>,
    pool: PgPool,
}

impl Harness {
    async fn new(pool: &PgPool, scenario: &Value, t0: &str) -> Self {
        let settings = &scenario["settings"];
        let config = AiQueueSettings {
            max_failed_retries: settings
                .get("max_failed_retries")
                .and_then(Value::as_i64)
                .unwrap_or(3),
            webhook_enabled: settings
                .get("webhook")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        let port = Arc::new(StubPort::from_scenario(scenario));
        let clock = Arc::new(ManualClock::new(t0.parse().unwrap()));
        let tokens = Arc::new(Mutex::new(Vec::<String>::new()));
        let issued = Arc::clone(&tokens);
        let cache: &'static FailedRetryCache = Box::leak(Box::new(FailedRetryCache::new()));
        let service = TransferAiQueueService::new(
            pool.clone(),
            port.clone(),
            HistoryClock::new(clock.clone() as Arc<dyn Clock>, jiff::tz::TimeZone::UTC),
            Arc::new(move || config),
        )
        .with_tokens(Arc::new(move || {
            let mut issued = issued.lock().unwrap();
            let token = format!("claim-token-{:020}", issued.len() + 1);
            issued.push(token.clone());
            token
        }))
        .with_retry_cache(cache);
        let harness = Self {
            service,
            port,
            clock,
            tokens,
            pool: pool.clone(),
        };
        harness
            .reset(scenario["histories"].as_array().unwrap())
            .await;
        harness
    }

    async fn reset(&self, histories: &[Value]) {
        sqlx::query("TRUNCATE transferaiqueue, outboxmessage, transferhistory RESTART IDENTITY")
            .execute(&self.pool)
            .await
            .unwrap();
        for row in histories {
            let columns = row
                .as_object()
                .unwrap()
                .keys()
                .map(|k| format!("\"{k}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "INSERT INTO transferhistory ({columns}) SELECT {columns} \
                 FROM json_populate_record(NULL::transferhistory, $1::json)"
            );
            sqlx::query(AssertSqlSafe(sql))
                .bind(row.to_string())
                .execute(&self.pool)
                .await
                .unwrap();
        }
    }

    async fn sql(&self, statement: &str) {
        sqlx::query(AssertSqlSafe(statement.to_owned()))
            .execute(&self.pool)
            .await
            .unwrap();
    }

    fn advance(&self, seconds: f64) {
        self.clock.advance(SignedDuration::from_secs_f64(seconds));
    }

    /// `{"token": n}` 取第 n 次认领的令牌。
    fn token(&self, value: &Value) -> Value {
        match value.get("token").and_then(Value::as_u64) {
            Some(n) => {
                Value::String(self.tokens.lock().unwrap()[usize::try_from(n).unwrap() - 1].clone())
            }
            None => value.clone(),
        }
    }

    async fn json_rows(&self, sql: &str) -> Value {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT row_to_json(t)::text AS row FROM ({sql}) t"
        )))
        .fetch_all(&self.pool)
        .await
        .unwrap();
        Value::Array(
            rows.iter()
                .map(|row| serde_json::from_str(&row.get::<String, _>("row")).unwrap())
                .collect(),
        )
    }

    async fn tables(&self) -> (Value, Value) {
        let queue = self
            .json_rows("SELECT * FROM transferaiqueue ORDER BY id")
            .await;
        let outbox = self
            .json_rows(
                "SELECT id, event_key, topic, payload_version, payload::text AS payload, status, attempt, \
                 next_retry_at, lease_until, last_error, created_at, completed_at \
                 FROM outboxmessage ORDER BY id",
            )
            .await;
        (queue, outbox)
    }
}

fn error_value(error: &AiQueueError) -> Value {
    let kind = match error {
        AiQueueError::NotFound(_) => "TransferAiQueueNotFoundError",
        AiQueueError::Conflict(_) => "TransferAiQueueConflictError",
        AiQueueError::Storage(message) => panic!("存储错误：{message}"),
    };
    json!({"type": kind, "message": error.to_string()})
}

fn replan_of(value: &Value) -> Option<AiQueueReplan> {
    let value = value.as_object()?;
    Some(AiQueueReplan {
        settlement_revision: value["settlement_revision"].as_i64().unwrap(),
        media_source: value["media_source"].as_str().unwrap().to_owned(),
        media_id: value["media_id"].as_str().unwrap().to_owned(),
        media_type: value["media_type"].as_str().unwrap().to_owned(),
        season: value.get("season").and_then(Value::as_i64),
        episode: value.get("episode").and_then(Value::as_i64),
    })
}

async fn run_op(harness: &Harness, op: &Value) -> Result<Value, AiQueueError> {
    let service = &harness.service;
    let history_id = || op["history_id"].as_i64().unwrap();
    match op["op"].as_str().unwrap() {
        "advance" => {
            harness.advance(op["seconds"].as_f64().unwrap());
            Ok(Value::Null)
        }
        "sql" => {
            harness.sql(op["sql"].as_str().unwrap()).await;
            Ok(Value::Null)
        }
        "set_snapshot" => {
            harness.port.snapshots.lock().unwrap().insert(
                op["task_id"].as_str().unwrap().to_owned(),
                op["snapshot"].clone(),
            );
            Ok(Value::Null)
        }
        "enqueue" => {
            let origin = op.get("origin").and_then(Value::as_str).unwrap_or("auto");
            let result = service.enqueue(history_id(), origin).await?;
            Ok(json!({
                "item": result.item.as_ref().map(item_to_map),
                "queued": result.queued,
                "created": result.created,
                "message": result.message,
            }))
        }
        "list" => {
            let statuses: Vec<String> = match op.get("statuses").and_then(Value::as_array) {
                None => vec!["pending".to_owned()],
                Some(list) if list == &[json!("all")] => Vec::new(),
                Some(list) => list
                    .iter()
                    .map(|s| s.as_str().unwrap().to_owned())
                    .collect(),
            };
            let items = service
                .list_items(
                    &statuses,
                    op.get("since").and_then(Value::as_i64),
                    op.get("limit").and_then(Value::as_i64).unwrap_or(20),
                )
                .await?;
            Ok(Value::Array(items.into_iter().map(Value::Object).collect()))
        }
        "claim" => {
            let claimed = service
                .claim(
                    history_id(),
                    op.get("owner").and_then(Value::as_str),
                    op.get("lease_seconds")
                        .and_then(Value::as_i64)
                        .unwrap_or(DEFAULT_LEASE_SECONDS),
                )
                .await?;
            Ok(Value::Object(claimed))
        }
        "resolve" => {
            let token = harness.token(&op["claim_token"]);
            let replan = op.get("replan").and_then(replan_of);
            let resolved = service
                .resolve(
                    history_id(),
                    token.as_str().unwrap(),
                    op["idempotency_key"].as_str().unwrap(),
                    op["action"].as_str().unwrap(),
                    op.get("note").and_then(Value::as_str),
                    replan.as_ref(),
                )
                .await?;
            Ok(Value::Object(resolved))
        }
        other => panic!("未知操作 {other}"),
    }
}

async fn prepared() -> (TestDb, PgPool) {
    let db = TestDb::create("aiqueue").await;
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(db.options())
        .await
        .expect("连接测试库");
    mp_db::prepare_database(&pool).await.expect("准备结构");
    (db, pool)
}

#[tokio::test]
async fn aiqueue_scenarios_replay() {
    let doc = fixture();
    let (_db, pool) = prepared().await;
    let t0 = doc["t0"].as_str().unwrap();
    let mut total = 0;
    for scenario in doc["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let harness = Harness::new(&pool, scenario, t0).await;
        let ops = scenario["ops"].as_array().unwrap();
        let steps = scenario["steps"].as_array().unwrap();
        assert_eq!(ops.len(), steps.len(), "{name}");
        for (index, (op, expected)) in ops.iter().zip(steps).enumerate() {
            harness.port.take_calls();
            let mut step = Map::new();
            match run_op(&harness, op).await {
                Ok(result) => step.insert("result".into(), result),
                Err(error) => step.insert("error".into(), error_value(&error)),
            };
            let calls = harness.port.take_calls();
            if !calls.is_empty() {
                step.insert("calls".into(), Value::Array(calls));
            }
            same(
                &Value::Object(step),
                expected,
                &format!("{name} 第 {index} 步 {op}"),
            );
            total += 1;
        }
        let tokens = harness.tokens.lock().unwrap().clone();
        same(&json!(tokens), &scenario["tokens"], &format!("{name} 令牌"));
        let (queue, outbox) = harness.tables().await;
        same(
            &queue,
            &scenario["transferaiqueue"],
            &format!("{name} transferaiqueue"),
        );
        same(
            &outbox,
            &scenario["outboxmessage"],
            &format!("{name} outboxmessage"),
        );
    }
    assert_eq!(json!(total), doc["meta"]["steps"]);
}

/// 测试用执行快照（只填接管判定读取的字段）。
fn stub_snapshot(
    task_id: &str,
    state: &str,
    terminal_history_id: Option<i32>,
    retry_count: i32,
    steps: Vec<Value>,
) -> ExecutionSnapshot {
    ExecutionSnapshot {
        task_id: task_id.to_owned(),
        state: state.to_owned(),
        checkpoint: None,
        retry_generation: 0,
        retry_count,
        retry_due_at: None,
        settlement_revision: 0,
        terminal_history_id,
        last_error: None,
        steps,
    }
}
