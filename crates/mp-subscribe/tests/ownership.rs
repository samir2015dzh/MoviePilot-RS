//! 订阅归属按官方版写入（工单 #120）：能对上唯一账号时记下账号的稳定标识，身份键用它代替用户名。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use mp_subscribe::repository;
use mp_subscribe::{SubscriptionIdentity, SubscriptionPatch};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;

fn identity(media_id: &str) -> SubscriptionIdentity {
    SubscriptionIdentity {
        media_type: Some("电视剧".into()),
        media_source: "themoviedb".into(),
        media_id: media_id.into(),
        season: Some(1),
        ..SubscriptionIdentity::default()
    }
}

async fn add(pool: &PgPool, media_id: &str, username: Option<&str>) -> (i64, bool) {
    let mut values = Map::new();
    for (key, value) in [
        ("name", json!("剧")),
        ("type", json!("电视剧")),
        ("media_source", json!("themoviedb")),
        ("media_id", json!(media_id)),
        ("season", json!(1)),
        ("username", json!(username)),
    ] {
        values.insert(key.to_owned(), value);
    }
    let patch = SubscriptionPatch::new(values).unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let added = repository::stage_add(
        &mut conn,
        &identity(media_id),
        &patch,
        username,
        jiff::Timestamp::UNIX_EPOCH,
    )
    .await
    .unwrap();
    (added.subscribe_id, added.created)
}

async fn row(pool: &PgPool, id: i64) -> Map<String, Value> {
    let raw: String =
        sqlx::query_scalar("SELECT row_to_json(s)::text FROM subscribe s WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    serde_json::from_str(&raw).unwrap()
}

#[tokio::test]
async fn subscriptions_carry_the_owner_identity() {
    let db = TestDb::create("subscribe_owner").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO \"user\" (name, hashed_password, notification_identity) VALUES ('甲', 'x', 'identity-1')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let (known, created) = add(&pool, "1", Some("甲")).await;
    assert!(created);
    let stored = row(&pool, known).await;
    assert_eq!(stored["owner_identity"], "identity-1");
    assert_eq!(
        stored["identity_key"],
        json!(repository::identity_key(&stored))
    );
    // 与官方版 v3.3.9 算出的值相同（见 `data/official_identity.json`）
    let official: Vec<Value> =
        serde_json::from_str(include_str!("data/official_identity.json")).unwrap();
    let same = official.iter().any(|case| {
        case["values"]["owner_identity"] == "identity-1"
            && case["values"]["season"] == 1
            && case["values"]["episode_group"].is_null()
            && case["expected"] == stored["identity_key"]
    });
    assert!(same, "{stored:?}");
    assert_eq!(add(&pool, "1", Some("甲")).await, (known, false));

    // 对不上账号的用户名（如渠道里的外部成员）不猜归属
    let (unknown, _) = add(&pool, "2", Some("外人")).await;
    let stored = row(&pool, unknown).await;
    assert_eq!(stored["owner_identity"], Value::Null);
    assert_eq!(
        stored["identity_key"],
        json!(repository::identity_key(&stored))
    );
}
