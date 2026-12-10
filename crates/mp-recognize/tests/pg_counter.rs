//! 共享命中计数写 `systemconfig` 表（PostgreSQL 临时库，结构由 `mp_db::prepare_database` 全新安装）。

mod pg_support;

use mp_recognize::hooks::SHARE_COUNT_KEY;
use mp_recognize::{PgShareHitCounter, ShareHitCounter};
use pg_support::TestDb;
use serde_json::Value;

async fn stored(pool: &mp_db::PgPool) -> Vec<Value> {
    let rows: Vec<Option<String>> =
        sqlx::query_scalar("SELECT value::text FROM systemconfig WHERE key = $1 ORDER BY id")
            .bind(SHARE_COUNT_KEY)
            .fetch_all(pool)
            .await
            .unwrap();
    rows.into_iter()
        .map(|text| text.map_or(Value::Null, |text| serde_json::from_str(&text).unwrap()))
        .collect()
}

async fn set_value(pool: &mp_db::PgPool, json: &str) {
    sqlx::query("UPDATE systemconfig SET value = CAST($2 AS json) WHERE key = $1")
        .bind(SHARE_COUNT_KEY)
        .bind(json)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn share_hit_counter_increments_systemconfig() {
    let db = TestDb::create("sharecount").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.expect("全新安装结构");
    let counter = PgShareHitCounter::new(pool.clone());

    // 没有配置行时插入 1，之后在原行上递增
    assert_eq!(counter.increment().await, Ok(1));
    assert_eq!(counter.increment().await, Ok(2));
    assert_eq!(stored(&pool).await, vec![Value::from(2)]);

    // int(value or 0)：字符串数字、null、浮点
    set_value(&pool, "\" 5 \"").await;
    assert_eq!(counter.increment().await, Ok(6));
    set_value(&pool, "null").await;
    assert_eq!(counter.increment().await, Ok(1));
    set_value(&pool, "2.7").await;
    assert_eq!(counter.increment().await, Ok(3));

    // 无法转换时报错且不改动
    set_value(&pool, "[1]").await;
    assert!(counter.increment().await.is_err());
    assert_eq!(stored(&pool).await, vec![serde_json::json!([1])]);

    // 并发递增不丢计数（行锁）
    set_value(&pool, "0").await;
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let counter = counter.clone();
            tokio::spawn(async move { counter.increment().await })
        })
        .collect();
    let mut values = Vec::new();
    for task in tasks {
        values.push(task.await.unwrap().unwrap());
    }
    values.sort_unstable();
    assert_eq!(values, (1..=8).collect::<Vec<i64>>());
    assert_eq!(stored(&pool).await, vec![Value::from(8)]);

    pool.close().await;
}
