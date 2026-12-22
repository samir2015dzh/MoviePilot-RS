//! 删除站点后清理搜索范围的事件装配（工单 #73；Python `SearchChain.remove_site`）。

use mp_runtime::event::{EventBus, EventHandler, EventType, HandlerError};
use sqlx::PgPool;

/// 事件处理器标识（Python 按 `模块.类.方法` 登记）。
const HANDLER_ID: &str = "app.chain.search.SearchChain.remove_site";

/// 站点删除提交后（`SiteDeleted`）从 `IndexerSites` 移除该站点；`site_id` 为 `"*"` 时清空。
pub fn register(pool: &PgPool, bus: &EventBus) {
    let pool = pool.clone();
    let handler = EventHandler::asynchronous(HANDLER_ID, move |event| {
        let pool = pool.clone();
        let site_id = event.event_data["site_id"].clone();
        Box::pin(async move {
            mp_search::site::remove_site(&pool, &site_id)
                .await
                .map_err(|error| HandlerError::new(error.to_string()))
        })
    })
    .with_class("app.chain.search.SearchChain");
    bus.add_listener(EventType::SiteDeleted, handler, None);
}

#[cfg(test)]
#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::*;

    async fn selected(pool: &PgPool) -> Option<Value> {
        let text: Option<String> =
            sqlx::query_scalar("SELECT value::text FROM systemconfig WHERE key = 'IndexerSites'")
                .fetch_optional(pool)
                .await
                .unwrap();
        text.map(|text| serde_json::from_str(&text).unwrap())
    }

    /// 等待配置变成期望值。
    async fn expect(pool: &PgPool, want: &Value) {
        for _ in 0..500 {
            if selected(pool).await.as_ref() == Some(want) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("期望 {want}，实际 {:?}", selected(pool).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn site_deleted_updates_search_scope() {
        let db = support::TestDb::create("search_sites").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        sqlx::query("DELETE FROM systemconfig WHERE key IN ('IndexerSites', 'RssSites')")
            .execute(&pool)
            .await
            .unwrap();
        // 没有配置时删除单个站点不写入。
        mp_search::site::remove_site(&pool, &json!(1))
            .await
            .unwrap();
        assert_eq!(selected(&pool).await, None);
        sqlx::query(
            "INSERT INTO systemconfig (key, value) VALUES ('IndexerSites', '[1, 2, 3]'), ('RssSites', '[1, 2]')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let bus = EventBus::new();
        bus.start();
        register(&pool, &bus);
        for data in [json!({}), json!({"site_id": 9}), json!({"site_id": 2})] {
            bus.post(EventType::SiteDeleted, Some(data), None);
        }
        expect(&pool, &json!([1, 3])).await;
        bus.post(EventType::SiteDeleted, Some(json!({"site_id": "*"})), None);
        expect(&pool, &json!([])).await;
        let rss: String =
            sqlx::query_scalar("SELECT value::text FROM systemconfig WHERE key = 'RssSites'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&rss).unwrap(),
            json!([1, 2]),
            "只清理搜索站点"
        );

        // 没有配置行时清空全部站点会写入空列表。
        sqlx::query("DELETE FROM systemconfig WHERE key = 'IndexerSites'")
            .execute(&pool)
            .await
            .unwrap();
        mp_search::site::remove_site(&pool, &json!("*"))
            .await
            .unwrap();
        assert_eq!(selected(&pool).await, Some(json!([])));
    }
}
