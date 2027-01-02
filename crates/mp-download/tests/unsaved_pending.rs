//! 写不进数据库的待确认记录先留着，数据库恢复后补写。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use mp_download::unsaved;
use mp_history::download_pending::{DownloadPendingWrite, list_all};
use sqlx::{Executor, PgPool};
use support::TestDb;

fn write(key: &str) -> DownloadPendingWrite {
    DownloadPendingWrite {
        pending_key: key.to_owned(),
        target_key: format!("target-{key}"),
        submitted_at: "2027-01-02 10:00:00".to_owned(),
        expires_at: "2027-01-02 11:00:00".to_owned(),
        ..DownloadPendingWrite::default()
    }
}

async fn saved(pool: &PgPool) -> Vec<String> {
    let mut conn = pool.acquire().await.unwrap();
    unsaved::flush(&mut conn).await;
    let records = list_all(&mut conn).await.unwrap();
    records
        .into_iter()
        .map(|record| record.pending_key)
        .collect()
}

#[tokio::test]
async fn failed_writes_are_saved_once_the_database_recovers() {
    let db = TestDb::create("unsaved").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    pool.execute("ALTER TABLE downloadpending RENAME TO hidden")
        .await
        .unwrap();
    for key in ["kept", "released"] {
        unsaved::save(&pool, write(key)).await;
    }
    unsaved::forget("target-released");
    pool.execute("ALTER TABLE hidden RENAME TO downloadpending")
        .await
        .unwrap();
    assert_eq!(saved(&pool).await, ["kept"]);

    // 已经补写的不会在记录被处理掉之后又冒出来。
    pool.execute("DELETE FROM downloadpending").await.unwrap();
    assert!(saved(&pool).await.is_empty());
}
