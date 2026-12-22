//! 从数据库读取搜索配置与站点上传量（需要一次性 PostgreSQL）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use mp_search::ports::{PgSearchConfig, SearchConfig as _, SiteUpload};
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread")]
async fn reads_config_and_latest_uploads() {
    let db = support::TestDb::create("search_config").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    sqlx::query("DELETE FROM systemconfig WHERE key = 'IndexerSites'")
        .execute(&pool)
        .await
        .unwrap();
    let config = PgSearchConfig(pool.clone());
    assert_eq!(config.get("IndexerSites").await.unwrap(), Value::Null);
    sqlx::query("INSERT INTO systemconfig (key, value) VALUES ('IndexerSites', '[2, 1]')")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(config.get("IndexerSites").await.unwrap(), json!([2, 1]));

    assert_eq!(config.site_uploads().await.unwrap(), []);
    for (domain, name, upload, day) in [
        ("a.test", "站点1", 100.0, "2026-01-01"),
        ("a.test", "站点1", 300.0, "2026-01-02"),
        ("b.test", "站点2", 50.0, "2026-01-01"),
    ] {
        sqlx::query(
            "INSERT INTO siteuserdata (domain, name, upload, updated_day, updated_time) \
             VALUES ($1, $2, $3, $4, '08:00:00')",
        )
        .bind(domain)
        .bind(name)
        .bind(upload)
        .bind(day)
        .execute(&pool)
        .await
        .unwrap();
    }
    let mut uploads = config.site_uploads().await.unwrap();
    uploads.sort_by(|a, b| a.name.cmp(&b.name));
    let latest = [("站点1", 300.0), ("站点2", 50.0)].map(|(name, upload)| SiteUpload {
        name: Some(name.to_owned()),
        upload: Some(upload),
    });
    assert_eq!(uploads, latest);
}
