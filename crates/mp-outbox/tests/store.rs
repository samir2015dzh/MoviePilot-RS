//! Outbox 存储、派发与恢复（需要 PostgreSQL：`MOVIEPILOT_TEST_PG_URL`）。
//!
//! - 回放 `contracts/outbox/store.json`：Python 版 `SQLAlchemy` 适配器在一次性库上执行同一操作序列，
//!   每步结果与表行原文必须逐字节相同（暂存、认领、续租、完成、退避、死信、展开、副作用投递）。
//! - Python 写入的行由 Rust 认领并解析；并发认领不重复；只认领有处理器的主题；恢复任务按主题串行。
//!
//! 时间全部来自手动时钟，不睡眠等待。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use mp_core::pyjson;
use mp_outbox::{
    ClaimFilter, ClaimedOutboxMessage, CredentialCleanup, DeliverOutcome, HandlerFailure,
    HandlerRegistry, OutboxDispatcher, OutboxError, OutboxIntent, OutboxRecovery, OutboxStore,
    ReadyCheck, TopicSource, deliver_outbox_effect, event_handler_intents, handler, stage,
};
use mp_runtime::clock::{Clock, ManualClock};
use mp_runtime::event::EventType;
use serde_json::{Map, Value, json};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{Connection, Row};
use support::TestDb;

const ROWS_SQL: &str = "SELECT id, event_key, topic, payload_version, payload::text AS payload, status, \
     attempt, next_retry_at, lease_until, last_error, created_at, completed_at \
     FROM outboxmessage ORDER BY id";

fn fixture() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/outbox/store.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("解析契约")
}

async fn prepared(label: &str) -> (TestDb, PgPool) {
    let db = TestDb::create(label).await;
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect_with(db.options())
        .await
        .expect("连接测试库");
    mp_db::prepare_database(&pool).await.expect("准备结构");
    (db, pool)
}

async fn rows(pool: &PgPool) -> Value {
    let rows = sqlx::query(ROWS_SQL).fetch_all(pool).await.unwrap();
    Value::Array(
        rows.iter()
            .map(|row| {
                json!({
                    "id": row.get::<i32, _>("id"),
                    "event_key": row.get::<String, _>("event_key"),
                    "topic": row.get::<String, _>("topic"),
                    "payload_version": row.get::<i32, _>("payload_version"),
                    "payload": row.get::<String, _>("payload"),
                    "status": row.get::<String, _>("status"),
                    "attempt": row.get::<i32, _>("attempt"),
                    "next_retry_at": row.get::<String, _>("next_retry_at"),
                    "lease_until": row.get::<Option<String>, _>("lease_until"),
                    "last_error": row.get::<Option<String>, _>("last_error"),
                    "created_at": row.get::<String, _>("created_at"),
                    "completed_at": row.get::<Option<String>, _>("completed_at"),
                })
            })
            .collect(),
    )
}

fn message_value(message: Option<&ClaimedOutboxMessage>) -> Value {
    message.map_or(Value::Null, |m| {
        json!({
            "message_id": m.message_id,
            "event_key": m.event_key,
            "topic": m.topic,
            "payload": m.payload,
            "payload_version": m.payload_version,
            "attempt": m.attempt,
        })
    })
}

fn intent_of(value: &Value) -> OutboxIntent {
    let mut intent = OutboxIntent::new(
        value["event_key"].as_str().unwrap(),
        value["topic"].as_str().unwrap(),
        value["payload"].as_object().cloned().unwrap(),
    );
    if let Some(version) = value["payload_version"].as_i64() {
        intent.payload_version = i32::try_from(version).unwrap();
    }
    intent
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

async fn stage_one(
    pool: &PgPool,
    intent: &OutboxIntent,
    now: Timestamp,
) -> Result<i64, OutboxError> {
    let mut conn = pool.acquire().await.unwrap();
    let mut tx = conn.begin().await.unwrap();
    match stage(&mut tx, intent, now).await {
        Ok(id) => {
            tx.commit().await.unwrap();
            Ok(id)
        }
        Err(err) => {
            tx.rollback().await.unwrap();
            Err(err)
        }
    }
}

fn same(actual: &Value, expected: &Value, context: &str) {
    assert_eq!(
        pyjson::dumps_default(actual),
        pyjson::dumps_default(expected),
        "{context}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn replays_python_adapter_sequence() {
    let doc = fixture();
    let (_db, pool) = prepared("replay").await;
    let t0: Timestamp = doc["meta"]["t0"].as_str().unwrap().parse().unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let store = OutboxStore::new(pool.clone());
    let dispatcher = OutboxDispatcher::new(store.clone(), HandlerRegistry::new(), clock.clone());
    let mut claimed: HashMap<String, ClaimedOutboxMessage> = HashMap::new();

    let ops = doc["ops"].as_array().unwrap();
    let results = doc["results"].as_array().unwrap();
    for (index, (op, expected)) in ops.iter().zip(results).enumerate() {
        if let Some(micros) = op["now"].as_i64() {
            clock.set(t0.checked_add(SignedDuration::from_micros(micros)).unwrap());
        }
        let now = clock.now();
        let lease = now.checked_add(SignedDuration::from_secs(60)).unwrap();
        let reference = || claimed[op["ref"].as_str().unwrap()].clone();
        let actual = match op["op"].as_str().unwrap() {
            "stage" | "stage_duplicate" => {
                match stage_one(&pool, &intent_of(&op["intent"]), now).await {
                    Ok(_) => json!("ok"),
                    Err(OutboxError::Db(err)) => {
                        assert!(
                            err.as_database_error()
                                .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
                        );
                        json!({"error": "IntegrityError"})
                    }
                    Err(other) => panic!("{other}"),
                }
            }
            "claim" => {
                let filter = ClaimFilter {
                    topic: op["topic"].as_str().map(str::to_owned),
                    exclude_topics: strings(&op["exclude"]),
                    ..ClaimFilter::default()
                };
                let message = store.claim(now, lease, &filter).await.unwrap();
                if let (Some(name), Some(m)) = (op["as"].as_str(), &message) {
                    claimed.insert(name.to_owned(), m.clone());
                }
                message_value(message.as_ref())
            }
            "claim_by_event_key" => {
                let message = store
                    .claim_by_event_key(op["event_key"].as_str().unwrap(), now, lease)
                    .await
                    .unwrap();
                message_value(message.as_ref())
            }
            "renew" => {
                let m = reference();
                json!(store.renew(m.message_id, m.attempt, lease).await.unwrap())
            }
            "complete" => {
                let m = reference();
                json!(store.complete(m.message_id, m.attempt, now).await.unwrap())
            }
            "retry_claimed" => {
                dispatcher
                    .retry_claimed(&reference(), op["error"].as_str().unwrap())
                    .await
                    .unwrap();
                Value::Null
            }
            "stage_fanout" => {
                let m = reference();
                let event_type = EventType::from_value(op["event_type"].as_str().unwrap()).unwrap();
                let intents = event_handler_intents(event_type, &m, &strings(&op["handler_ids"]));
                match store.stage_fanout(&m, &intents, now).await {
                    Ok(()) => json!("ok"),
                    Err(OutboxError::LeaseLost(text)) => json!({"lease_lost": text}),
                    Err(other) => panic!("{other}"),
                }
            }
            "deliver_effect" => {
                let effect = op["effect"].clone();
                let outcome = deliver_outbox_effect(
                    &store,
                    op["event_key"].as_str().unwrap(),
                    clock.as_ref(),
                    || async move {
                        match effect {
                            Value::Bool(confirmed) => Ok(confirmed),
                            Value::String(text) => {
                                Err(text.strip_prefix("error:").unwrap_or(&text).to_owned())
                            }
                            other => panic!("{other}"),
                        }
                    },
                )
                .await;
                match outcome {
                    Ok(DeliverOutcome::Completed) => json!(true),
                    Ok(DeliverOutcome::Unconfirmed | DeliverOutcome::NotClaimed) => json!(false),
                    Err(Ok(text)) => json!({"raised": text}),
                    Err(Err(err)) => panic!("{err}"),
                }
            }
            "snapshot" => rows(&pool).await,
            other => panic!("未知操作 {other}"),
        };
        same(&actual, expected, &format!("第 {index} 步 {op}"));
    }
    same(&rows(&pool).await, &doc["rows"], "最终表行");
}

/// 把 Python 写入的行原样插入，Rust 认领、解析并派发逐处理器子消息。
#[tokio::test(flavor = "multi_thread")]
async fn claims_rows_written_by_python() {
    let doc = fixture();
    let (_db, pool) = prepared("pyrows").await;
    for row in doc["rows"].as_array().unwrap() {
        sqlx::query(
            "INSERT INTO outboxmessage (id, event_key, topic, payload_version, payload, status, attempt, \
             next_retry_at, lease_until, last_error, created_at, completed_at) \
             VALUES ($1, $2, $3, $4, $5::json, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(i32::try_from(row["id"].as_i64().unwrap()).unwrap())
        .bind(row["event_key"].as_str())
        .bind(row["topic"].as_str())
        .bind(i32::try_from(row["payload_version"].as_i64().unwrap()).unwrap())
        .bind(row["payload"].as_str())
        .bind(row["status"].as_str())
        .bind(i32::try_from(row["attempt"].as_i64().unwrap()).unwrap())
        .bind(row["next_retry_at"].as_str())
        .bind(row["lease_until"].as_str())
        .bind(row["last_error"].as_str())
        .bind(row["created_at"].as_str())
        .bind(row["completed_at"].as_str())
        .execute(&pool)
        .await
        .unwrap();
    }
    let t0: Timestamp = doc["meta"]["t0"].as_str().unwrap().parse().unwrap();
    let clock = Arc::new(ManualClock::new(
        t0.checked_add(SignedDuration::from_hours(1)).unwrap(),
    ));
    let seen: Arc<Mutex<Vec<ClaimedOutboxMessage>>> = Arc::default();
    let sink = seen.clone();
    let registry = HandlerRegistry::new().with_prefix(
        "event.handler.",
        handler(move |message: ClaimedOutboxMessage| {
            let sink = sink.clone();
            async move {
                sink.lock().unwrap().push(message);
                Ok(())
            }
        }),
    );
    let dispatcher = OutboxDispatcher::new(OutboxStore::new(pool.clone()), registry, clock);
    while dispatcher.dispatch_one().await.unwrap() {}
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "只派发两条逐处理器子消息");
    let python_rows: HashMap<i64, &Value> = doc["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["id"].as_i64().unwrap(), r))
        .collect();
    for message in &seen {
        let row = python_rows[&message.message_id];
        assert_eq!(
            pyjson::dumps_default(&Value::Object(message.payload.clone())),
            row["payload"].as_str().unwrap()
        );
        assert_eq!(message.attempt, 1);
        assert_eq!(message.payload["event_type"], json!("transfer.failed"));
    }
    let statuses: Vec<(i32, String)> =
        sqlx::query_as("SELECT id, status FROM outboxmessage ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        statuses,
        vec![
            (1, "completed".into()),
            (2, "dead".into()),
            (3, "completed".into()),
            (5, "completed".into()),
            (6, "completed".into()),
            (7, "completed".into()),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_claimers_never_share_a_message() {
    const TOTAL: usize = 60;
    let (_db, pool) = prepared("concurrent").await;
    let now: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
    for index in 0..TOTAL {
        let intent = OutboxIntent::new(
            format!("k:{index}"),
            format!("topic.{}", index % 7),
            Map::new(),
        );
        stage_one(&pool, &intent, now).await.unwrap();
    }
    let store = OutboxStore::new(pool.clone());
    let claimed: Arc<Mutex<Vec<(i64, i32)>>> = Arc::default();
    let lost = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let (store, claimed, lost, pool) =
            (store.clone(), claimed.clone(), lost.clone(), pool.clone());
        tasks.push(tokio::spawn(async move {
            let lease = now.checked_add(SignedDuration::from_secs(60)).unwrap();
            loop {
                if let Some(m) = store
                    .claim(now, lease, &ClaimFilter::default())
                    .await
                    .unwrap()
                {
                    claimed.lock().unwrap().push((m.message_id, m.attempt));
                    continue;
                }
                let pending: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM outboxmessage WHERE status = 'pending'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                if pending == 0 {
                    break;
                }
                lost.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let claimed = claimed.lock().unwrap().clone();
    let ids: BTreeSet<i64> = claimed.iter().map(|(id, _)| *id).collect();
    assert_eq!(claimed.len(), TOTAL, "每条消息只被认领一次");
    assert_eq!(ids.len(), TOTAL);
    assert!(claimed.iter().all(|(_, attempt)| *attempt == 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn dispatcher_backoff_dead_letter_and_handled_topics() {
    let (_db, pool) = prepared("dispatch").await;
    let t0: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    stage_one(&pool, &OutboxIntent::new("f:1", "fail", Map::new()), t0)
        .await
        .unwrap();
    stage_one(
        &pool,
        &OutboxIntent::new("py:1", "python.only", Map::new()),
        t0,
    )
    .await
    .unwrap();
    stage_one(&pool, &OutboxIntent::new("lost:1", "lost", Map::new()), t0)
        .await
        .unwrap();

    let observed: Arc<Mutex<Vec<bool>>> = Arc::default();
    let sink = observed.clone();
    let registry = HandlerRegistry::new()
        .with_topic(
            "fail",
            handler(|_m| async { Err(HandlerFailure::error("下游 500")) }),
        )
        .with_topic(
            "lost",
            handler(|_m| async { Err(HandlerFailure::LeaseLost("凭证失效".into())) }),
        );
    let dispatcher = OutboxDispatcher::new(OutboxStore::new(pool.clone()), registry, clock.clone())
        .with_failure_observer(Arc::new(move |dead| sink.lock().unwrap().push(dead)));

    // 认领失效：消息保持 processing，等待租约到期后由其他执行者接管。
    let message = dispatcher
        .claim_one(Some("lost"), &[])
        .await
        .unwrap()
        .unwrap();
    let err = dispatcher.dispatch_claimed(&message).await.unwrap_err();
    assert!(matches!(err, OutboxError::LeaseLost(ref text) if text == "凭证失效"));

    let delays = [1, 2, 4, 8];
    for (attempt, delay) in (1..=5).zip(delays.iter().copied().map(Some).chain([None])) {
        let message = dispatcher
            .claim_one(Some("fail"), &[])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message.attempt, attempt);
        dispatcher.dispatch_claimed(&message).await.unwrap();
        let (status, next, error): (String, String, String) = sqlx::query_as(
            "SELECT status, next_retry_at, last_error FROM outboxmessage WHERE event_key = 'f:1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(error, "下游 500");
        match delay {
            Some(delay) => {
                assert_eq!(status, "pending");
                let expected = clock
                    .now()
                    .checked_add(SignedDuration::from_secs(delay))
                    .unwrap();
                assert_eq!(next, mp_runtime::clock::utc_isoformat(expected));
                // 未到期不能认领。
                assert!(
                    dispatcher
                        .claim_one(Some("fail"), &[])
                        .await
                        .unwrap()
                        .is_none()
                );
                clock.advance(SignedDuration::from_secs(delay));
            }
            None => assert_eq!(status, "dead"),
        }
    }
    assert_eq!(
        *observed.lock().unwrap(),
        vec![false, false, false, false, true]
    );
    clock.advance(SignedDuration::from_hours(2));
    // 只剩 python.only（无处理器，不认领）与死信（不认领）；lost 的租约已过期可再认领一次。
    let again = dispatcher.claim_one(None, &[]).await.unwrap().unwrap();
    assert_eq!((again.topic.as_str(), again.attempt), ("lost", 2));
    assert!(dispatcher.claim_one(None, &[]).await.unwrap().is_none());
    let python_only: (String, i32) =
        sqlx::query_as("SELECT status, attempt FROM outboxmessage WHERE topic = 'python.only'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(python_only, ("pending".into(), 0));
    // 没有任何处理器的派发器什么也不认领。
    let idle = OutboxDispatcher::new(
        OutboxStore::new(pool.clone()),
        HandlerRegistry::new(),
        clock,
    );
    assert!(!idle.dispatch_one().await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn effect_completion_requires_current_claim() {
    let (_db, pool) = prepared("effect").await;
    let now: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
    let clock = ManualClock::new(now);
    stage_one(
        &pool,
        &OutboxIntent::new("e:1", "download.added.notification", Map::new()),
        now,
    )
    .await
    .unwrap();
    let store = OutboxStore::new(pool.clone());
    let hijack = pool.clone();
    let outcome = deliver_outbox_effect(&store, "e:1", &clock, || async move {
        // 副作用执行期间认领被其他执行者接管。
        sqlx::query("UPDATE outboxmessage SET attempt = attempt + 1 WHERE event_key = 'e:1'")
            .execute(&hijack)
            .await
            .unwrap();
        Ok(true)
    })
    .await;
    match outcome {
        Err(Err(OutboxError::LeaseLost(text))) => assert_eq!(text, "Outbox 完成凭证已失效"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn recovery_runs_each_topic_serially() {
    let (_db, pool) = prepared("recovery").await;
    let now: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
    let clock = Arc::new(ManualClock::new(now));
    for (key, topic) in [
        ("s:1", "slow"),
        ("s:2", "slow"),
        ("f:1", "fast"),
        ("f:2", "fast"),
    ] {
        stage_one(&pool, &OutboxIntent::new(key, topic, Map::new()), now)
            .await
            .unwrap();
    }
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let order: Arc<Mutex<Vec<String>>> = Arc::default();
    let running = Arc::new(AtomicUsize::new(0));
    let (slow_gate, slow_order, slow_running) = (gate.clone(), order.clone(), running.clone());
    let fast_order = order.clone();
    let registry = HandlerRegistry::new()
        .with_topic(
            "slow",
            handler(move |m: ClaimedOutboxMessage| {
                let (gate, order, running) =
                    (slow_gate.clone(), slow_order.clone(), slow_running.clone());
                async move {
                    assert_eq!(
                        running.fetch_add(1, Ordering::SeqCst),
                        0,
                        "同一主题不能并行"
                    );
                    gate.acquire().await.unwrap().forget();
                    order.lock().unwrap().push(m.event_key);
                    running.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                }
            }),
        )
        .with_topic(
            "fast",
            handler(move |m: ClaimedOutboxMessage| {
                let order = fast_order.clone();
                async move {
                    order.lock().unwrap().push(m.event_key);
                    Ok(())
                }
            }),
        );
    let dispatcher = OutboxDispatcher::new(OutboxStore::new(pool.clone()), registry, clock);
    let recovery = OutboxRecovery::new(dispatcher);
    assert_eq!(recovery.dispatch(20).await.unwrap(), 2);
    // 慢主题仍在执行：再次扫描只续租，不为同一主题启动第二个执行者。
    tokio::time::timeout(Duration::from_secs(10), async {
        while recovery.active_topics() != vec!["slow".to_owned()] {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("快主题应处理完");
    assert_eq!(recovery.dispatch(20).await.unwrap(), 0);
    gate.add_permits(2);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !recovery.active_topics().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("慢主题应顺序处理完");
    assert!(recovery.stop(Duration::from_secs(10)).await);
    let order = order.lock().unwrap().clone();
    let slow: Vec<&String> = order.iter().filter(|k| k.starts_with("s:")).collect();
    assert_eq!(slow, vec!["s:1", "s:2"]);
    assert_eq!(order.len(), 4);
    let done: i64 =
        sqlx::query_scalar("SELECT count(*) FROM outboxmessage WHERE status = 'completed'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(done, 4);
    // 停止后不再接收。
    assert_eq!(recovery.dispatch(20).await.unwrap(), 0);
}

const SECRET: &str = "secret-marker";

/// 三种带凭据的下载消息：父事件、下载后处理、逐处理器投递。
fn download_intents(name: &str) -> Vec<OutboxIntent> {
    let context = json!({
        "meta_info": {"title": "甲"},
        "torrent_info": {
            "title": "种子", "site_cookie": SECRET, "site_ua": SECRET, "size": 1e16,
            "enclosure": format!("https://pt.invalid/dl?passkey={SECRET}"),
            "page_url": format!("https://pt.invalid/1?k={SECRET}"),
        }
    });
    let object = |value: Value| value.as_object().cloned().unwrap();
    let added = object(json!({"hash": "h", "context": context}));
    let module = object(json!({
        "context": context, "download_dir": "/d", "torrent_content": {"kind": "text", "value": SECRET},
    }));
    let child = object(json!({
        "event_type": "download.added", "event_key": name, "handler_id": "p", "event_payload": added,
    }));
    vec![
        OutboxIntent::new(format!("{name}:added"), "download.added", added),
        OutboxIntent::new(format!("{name}:module"), "download.added.module", module),
        OutboxIntent::new(format!("{name}:child"), "event.handler.0a", child),
    ]
}

/// 直接写入指定状态的一组消息，返回主键。
async fn stage_with_status(pool: &PgPool, name: &str, status: &str, now: Timestamp) -> Vec<i64> {
    let mut ids = Vec::new();
    for intent in download_intents(name) {
        let id = stage_one(pool, &intent, now).await.unwrap();
        sqlx::query("UPDATE outboxmessage SET status = $1, attempt = 1 WHERE id = $2")
            .bind(status)
            .bind(i32::try_from(id).unwrap())
            .execute(pool)
            .await
            .unwrap();
        ids.push(id);
    }
    ids
}

/// 完成时清空凭据，其余内容与键顺序不变；失去认领、重试与死信都不改载荷。
#[tokio::test]
async fn completion_clears_credentials() {
    let (_db, pool) = prepared("outbox_clear").await;
    let store = OutboxStore::new(pool.clone());
    let now: Timestamp = "2026-12-22T00:00:00Z".parse().unwrap();
    let ids = stage_with_status(&pool, "a", "processing", now).await;
    let before = rows(&pool).await;
    for id in &ids {
        assert!(!store.complete(*id, 2, now).await.unwrap());
    }
    assert_eq!(rows(&pool).await, before, "认领已失效时什么都不改");

    for id in &ids {
        assert!(store.complete(*id, 1, now).await.unwrap());
        assert!(!store.complete(*id, 1, now).await.unwrap());
    }
    let after = rows(&pool).await;
    for (old, new) in before
        .as_array()
        .unwrap()
        .iter()
        .zip(after.as_array().unwrap())
    {
        assert_eq!(new["status"], "completed");
        let cleared = old["payload"]
            .as_str()
            .unwrap()
            .replace(
                &format!("\"https://pt.invalid/dl?passkey={SECRET}\""),
                "null",
            )
            .replace(&format!("\"https://pt.invalid/1?k={SECRET}\""), "null")
            .replace(&format!("\"value\": \"{SECRET}\""), "\"value\": \"\"")
            .replace(&format!("\"{SECRET}\""), "null");
        assert_eq!(new["payload"], cleared);
        assert!(!cleared.contains(SECRET));
    }

    for (name, dead) in [("retry", false), ("dead", true)] {
        for id in stage_with_status(&pool, name, "processing", now).await {
            assert!(store.retry(id, 1, now, "错误", dead).await.unwrap());
        }
    }
    let kept = rows(&pool).await;
    for row in &kept.as_array().unwrap()[3..] {
        assert!(row["payload"].as_str().unwrap().contains(SECRET), "{row}");
    }
}

/// 以前完成的记录分批补清；其他状态不动，再跑一遍不改写任何行。
#[tokio::test]
async fn completed_rows_are_cleared_in_batches() {
    let (_db, pool) = prepared("outbox_backfill").await;
    let now: Timestamp = "2026-12-22T00:00:00Z".parse().unwrap();
    for status in ["pending", "processing", "dead"] {
        stage_with_status(&pool, status, status, now).await;
    }
    let untouched = rows(&pool).await;
    // 501 条：比一轮的上限多一条。
    for index in 0..167 {
        stage_with_status(&pool, &format!("old{index}"), "completed", now).await;
    }
    let left = async || -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM outboxmessage WHERE status = 'completed' AND payload::text LIKE $1",
        )
        .bind(format!("%{SECRET}%"))
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(left().await, 501);
    let cleanup = CredentialCleanup::new(OutboxStore::new(pool.clone()));
    assert!(!cleanup.run().await.unwrap());
    assert_eq!(left().await, 1);
    assert!(cleanup.run().await.unwrap());
    assert_eq!(left().await, 0);
    let after = rows(&pool).await;
    assert_eq!(
        after.as_array().unwrap()[..9],
        untouched.as_array().unwrap()[..]
    );

    let versions = async || -> Vec<String> {
        sqlx::query_scalar("SELECT ctid::text || xmin::text FROM outboxmessage ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap()
    };
    let before = versions().await;
    let cleanup = CredentialCleanup::new(OutboxStore::new(pool.clone()));
    while !cleanup.run().await.unwrap() {}
    assert_eq!(versions().await, before);
}

/// 派发任务顺带补清；补清失败不影响派发，恢复后接着做。
#[tokio::test]
async fn dispatch_job_clears_completed_rows() {
    let (_db, pool) = prepared("outbox_job").await;
    let now: Timestamp = "2026-12-22T00:00:00Z".parse().unwrap();
    stage_with_status(&pool, "old", "completed", now).await;
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(now));
    let registry = HandlerRegistry::new().with_topic(
        "download.added",
        handler(|_: ClaimedOutboxMessage| async { Ok(()) }),
    );
    let dispatcher = OutboxDispatcher::new(OutboxStore::new(pool.clone()), registry, clock);
    let recovery = OutboxRecovery::new(dispatcher);
    for statement in [
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''拒绝''; END'",
        "CREATE TRIGGER refuse BEFORE UPDATE ON outboxmessage FOR EACH ROW \
         WHEN (OLD.status = 'completed') EXECUTE FUNCTION refuse()",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    recovery.tick().await.unwrap();
    assert!(rows(&pool).await.to_string().contains(SECRET));
    sqlx::query("DROP TRIGGER refuse ON outboxmessage")
        .execute(&pool)
        .await
        .unwrap();
    recovery.tick().await.unwrap();
    assert!(!rows(&pool).await.to_string().contains(SECRET));
}

/// 随时变化的主题：不在名单里的留在表里、不消耗次数，出现之后再派发；没有准备好的那一轮什么也不做。
#[tokio::test]
async fn changing_topics_wait_until_they_appear() {
    let (_db, pool) = prepared("outbox_source").await;
    let now: Timestamp = "2026-12-22T00:00:00Z".parse().unwrap();
    stage_with_status(&pool, "wait", "pending", now).await;
    let before = rows(&pool).await;
    let topics: Vec<String> = sqlx::query_scalar("SELECT DISTINCT topic FROM outboxmessage")
        .fetch_all(&pool)
        .await
        .unwrap();
    let known = Arc::new(Mutex::new(Vec::new()));
    let source: TopicSource = {
        let known = Arc::clone(&known);
        Arc::new(move || known.lock().unwrap().clone())
    };
    let registry = HandlerRegistry::new()
        .with_source(source, handler(|_: ClaimedOutboxMessage| async { Ok(()) }));
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(now));
    let dispatcher = OutboxDispatcher::new(OutboxStore::new(pool.clone()), registry, clock);
    let recovery = OutboxRecovery::new(dispatcher);
    let round = async |ready: bool| {
        let check: ReadyCheck = Arc::new(move || Box::pin(async move { ready }));
        let done = recovery.tick_when(&check).await.unwrap();
        while !recovery.active_topics().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        done
    };
    assert!(round(true).await);
    assert_eq!(rows(&pool).await, before);
    *known.lock().unwrap() = topics;
    assert!(!round(false).await);
    assert_eq!(rows(&pool).await, before);
    assert!(round(true).await);
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM outboxmessage WHERE status <> 'completed'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
}

/// 事件的入库时间：子投递按父事件算，父事件已被清理时按自己算，写坏的为空。
#[tokio::test]
async fn deliveries_are_as_old_as_their_event() {
    let (_db, pool) = prepared("outbox_age").await;
    let store = OutboxStore::new(pool.clone());
    let at = |text: &str| -> Timestamp { text.parse().unwrap() };
    let (old, new) = (at("2026-12-20T00:00:00Z"), at("2026-12-22T00:00:00Z"));
    let payload = |value: Value| value.as_object().unwrap().clone();
    let parent = OutboxIntent::new("parent", "subscribe.modified", payload(json!({})));
    let child = OutboxIntent::new(
        "child",
        "event.handler.x",
        payload(json!({"event_key": "parent"})),
    );
    let mut conn = pool.acquire().await.unwrap();
    stage(&mut conn, &parent, old).await.unwrap();
    stage(&mut conn, &child, new).await.unwrap();
    let id: i32 = sqlx::query_scalar("SELECT id FROM outboxmessage WHERE event_key = 'child'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let message = store
        .claim_by_event_key("child", new, new)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message.message_id, i64::from(id));
    assert_eq!(store.staged_at(&message).await.unwrap(), Some(old));
    for (change, wanted) in [
        (
            "DELETE FROM outboxmessage WHERE event_key = 'parent'",
            Some(new),
        ),
        ("UPDATE outboxmessage SET created_at = '昨天'", None),
    ] {
        sqlx::query(change).execute(&pool).await.unwrap();
        assert_eq!(store.staged_at(&message).await.unwrap(), wanted, "{change}");
    }
}
