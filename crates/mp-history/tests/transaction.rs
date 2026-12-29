//! 连接版仓储函数与调用方事务的组合（工单 #45 补充，供 #48 的 AI 队列服务使用）。
//!
//! Python `TransactionalTransferAiQueueRepository` 在入队、认领（转人工复核）与回写的同一事务里暂存
//! webhook 的 Outbox 意图。这里验证 `mp_history::aiqueue` 的连接版函数可以和整理历史写入、
//! `mp_outbox::stage` 放进同一个调用方事务：整体回滚时什么都不留下，整体提交时全部可见；函数内部的
//! 业务错误只回滚到保存点，调用方事务仍可继续；并发入队的唯一约束冲突同样只回滚到保存点。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::time::Duration;

use jiff::Timestamp;
use mp_history::HistoryError;
use mp_history::aiqueue::{self, Settlement};
use mp_history::transfer_history::{self, TransferHistoryWrite};
use mp_outbox::OutboxIntent;
use serde_json::{Map, Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use support::TestDb;

const NOW: &str = "2026-12-10T08:00:00.000000+00:00";
const EXPIRES: &str = "2026-12-10T08:10:00.000000+00:00";

fn intent(key: &str) -> OutboxIntent {
    let mut payload = Map::new();
    payload.insert("key".into(), Value::String(key.to_owned()));
    OutboxIntent::new(key, "transfer.ai_queue.webhook", payload)
}

fn now() -> Timestamp {
    "2026-12-10T08:00:00Z".parse().unwrap()
}

async fn counts(pool: &PgPool) -> (i64, i64, i64) {
    let count = |table: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {table}"
            )))
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    (
        count("transferhistory").await,
        count("transferaiqueue").await,
        count("outboxmessage").await,
    )
}

/// 在一个调用方事务里：写失败历史 → 入队并暂存 webhook → 认领 → 一次令牌错误的回写（业务错误，
/// 只回滚到保存点）→ 正确回写并暂存结算 webhook。返回历史主键与队列主键。
async fn compose(conn: &mut PgConnection, suffix: &str) -> (i32, i32) {
    let mut write = TransferHistoryWrite::new(format!("/dl/{suffix}.mkv"));
    write.status = false;
    write.src_storage = Some("local".to_owned());
    let history = transfer_history::replace_by_src(conn, &write, "2026-12-10 16:00:00")
        .await
        .unwrap();

    let (item, activated) = aiqueue::enqueue(conn, history.id, None, None, "auto", NOW)
        .await
        .unwrap();
    assert!(activated);
    mp_outbox::stage(conn, &intent(&format!("enqueue-{suffix}")), now())
        .await
        .unwrap();

    let mut token = || format!("tok-{suffix}");
    let outcome = aiqueue::claim(
        conn,
        Some(item.id),
        1,
        Some("worker"),
        NOW,
        EXPIRES,
        3,
        &mut token,
    )
    .await
    .unwrap();
    let (claimed, lease) = outcome.claimed.into_iter().next().unwrap();
    assert_eq!(claimed.status, aiqueue::STATUS_CLAIMED);

    let settlement = Settlement {
        status: aiqueue::STATUS_RESOLVED.to_owned(),
        attempts_increment: 1,
        action: "resolved".to_owned(),
        message: Some("ok".to_owned()),
    };
    // 令牌错误：返回冲突，调用方事务未中止，后续语句照常执行。
    let wrong = aiqueue::settle(
        conn,
        item.id,
        "wrong",
        "key-1",
        &settlement,
        |_| Map::new(),
        NOW,
    )
    .await;
    assert!(matches!(wrong, Err(HistoryError::Conflict(_))), "{wrong:?}");
    // 已认领的条目再次指定认领：同样只是业务冲突。
    let again = aiqueue::claim(conn, Some(item.id), 1, None, NOW, EXPIRES, 3, &mut token).await;
    assert!(matches!(again, Err(HistoryError::Conflict(_))), "{again:?}");

    let result = aiqueue::settle(
        conn,
        item.id,
        &lease,
        "key-1",
        &settlement,
        |item| {
            let mut map = Map::new();
            map.insert("status".into(), json!(item.status));
            map
        },
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(result, *json!({"status": "resolved"}).as_object().unwrap());
    mp_outbox::stage(conn, &intent(&format!("settle-{suffix}")), now())
        .await
        .unwrap();
    // 事务内可读到本事务的写入与幂等快照。
    assert_eq!(
        aiqueue::replay(conn, item.id, "key-1").await.unwrap(),
        Some(result)
    );
    assert_eq!(
        aiqueue::get_by_history(conn, history.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        aiqueue::STATUS_RESOLVED
    );
    (history.id, item.id)
}

/// 历史、队列与 Outbox 写入组合在同一个调用方事务里：回滚后三张表都为空，提交后全部可见。
#[tokio::test]
async fn aiqueue_writes_compose_with_outbox_in_caller_transaction() {
    let db = TestDb::create("history_aiqueue_tx").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();

    let mut tx = pool.begin().await.unwrap();
    compose(&mut tx, "rollback").await;
    tx.rollback().await.unwrap();
    assert_eq!(counts(&pool).await, (0, 0, 0), "回滚后不应留下任何写入");

    let mut tx = pool.begin().await.unwrap();
    let (history_id, item_id) = compose(&mut tx, "commit").await;
    // 提交前其他连接看不到。
    assert_eq!(counts(&pool).await, (0, 0, 0));
    tx.commit().await.unwrap();
    assert_eq!(counts(&pool).await, (1, 1, 2));
    let repository = aiqueue::AiQueueRepository::new(pool.clone());
    let item = repository.get(item_id).await.unwrap().unwrap();
    assert_eq!(item.history_id, history_id);
    assert_eq!(item.status, aiqueue::STATUS_RESOLVED);
    assert_eq!(item.attempts, 1);
    let keys: Vec<String> =
        sqlx::query_scalar("SELECT event_key FROM outboxmessage ORDER BY event_key")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(keys, ["enqueue-commit", "settle-commit"]);
}

/// 调用方事务里入队时与另一个事务并发插入同一历史：唯一约束冲突只回滚到保存点，重读到对方已提交
/// 的条目（未新建），调用方此前的写入仍在，提交后生效。
#[tokio::test]
async fn enqueue_unique_conflict_keeps_caller_transaction() {
    let db = TestDb::create("history_aiqueue_race").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();

    // 测试库连接池只有两个连接（调用方事务与计数各用一个），对方事务与等待探测各用独立连接。
    let mut other_conn = db.connect().await;
    let mut probe = db.connect().await;
    let mut other = other_conn.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO transferaiqueue (history_id, status, origin, attempts, created_at, updated_at) \
         VALUES (7, 'pending', 'auto', 0, $1, $1)",
    )
    .bind(NOW)
    .execute(&mut *other)
    .await
    .unwrap();

    let caller = tokio::spawn({
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            mp_outbox::stage(&mut tx, &intent("before-enqueue"), now())
                .await
                .unwrap();
            let (item, activated) = aiqueue::enqueue(&mut tx, 7, None, None, "auto", NOW)
                .await
                .unwrap();
            mp_outbox::stage(&mut tx, &intent("after-enqueue"), now())
                .await
                .unwrap();
            tx.commit().await.unwrap();
            (item, activated)
        }
    });

    // 等调用方的插入在唯一索引上阻塞，再提交对方事务。
    let mut waited = 0;
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
             AND wait_event_type = 'Lock'",
        )
        .fetch_one(&mut probe)
        .await
        .unwrap();
        if waiting > 0 {
            break;
        }
        waited += 1;
        assert!(waited < 200, "调用方的入队没有在唯一索引上等待");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    other.commit().await.unwrap();

    let (item, activated) = caller.await.unwrap();
    assert!(!activated, "对方已提交的待处理条目不应被重新激活");
    assert_eq!(item.history_id, 7);
    let (_, queue, outbox) = counts(&pool).await;
    assert_eq!((queue, outbox), (1, 2));
}

/// 官方版留下的音乐任务不会被认领，也不占名额。
#[tokio::test]
async fn music_admissions_are_left_alone() {
    let db = TestDb::create("pending_music").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    for (index, planning) in [
        json!({"media_type": "音乐"}),
        json!({"mediainfo": {"type": "音乐"}}),
        json!({"options": {"_meta_kind": "MetaMusic"}}),
        json!({"media_type": "电影"}),
        json!({"mediainfo": null, "options": null}),
    ]
    .into_iter()
    .enumerate()
    {
        sqlx::query(
            "INSERT INTO transferpending (task_id, storage, src_path, created_at, state, updated_at, input_version, \
             planning_input, input_fingerprint, attempt_count, execution_state, retry_generation, retry_count, \
             settlement_revision, manual_review_revision) \
             VALUES ($1, 'local', $1, $2, 'accepted', $2, 1, $3, 'f', 0, 'not_started', 0, 0, 0, 0)",
        )
        .bind(format!("t{index}"))
        .bind(NOW)
        .bind(planning)
        .execute(&pool)
        .await
        .unwrap();
    }
    let mut conn = pool.acquire().await.unwrap();
    let states = ["accepted".to_owned()];
    let rows = mp_history::pending::list_claimable_candidates(
        &mut conn,
        &states,
        EXPIRES,
        2,
        None,
        &["t9".to_owned()],
    )
    .await
    .unwrap();
    let ids: Vec<&str> = rows.iter().map(|row| row.0.as_str()).collect();
    assert_eq!(ids, ["t3", "t4"]);
}
