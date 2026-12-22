//! 站点 RSS 地址补全的事件装配（工单 #69；Python `SiteChain.complete_site_rss`）。

use std::sync::Arc;

use mp_api::AppState;
use mp_auth::service::AuthService;
use mp_runtime::event::{EventBus, EventHandler, EventType, HandlerError};

/// 事件处理器标识（Python 按 `模块.类.方法` 登记）。
const HANDLER_ID: &str = "app.chain.site.SiteChain.complete_site_rss";

/// 站点新增、修改或更新 Cookie 提交后（`SiteUpdated`）补全缺失的 RSS 地址；有效的手工地址不会被覆盖。
pub fn register(state: &AppState, auth: &Arc<AuthService>, bus: &EventBus) {
    let state = state.clone();
    let auth = Arc::clone(auth);
    let handler = EventHandler::asynchronous(HANDLER_ID, move |event| {
        let state = state.clone();
        let auth = Arc::clone(&auth);
        let domain = event.event_data["domain"].as_str().map(str::to_owned);
        Box::pin(async move {
            let Some(mut domain) = domain.filter(|domain| !domain.is_empty()) else {
                return Ok(());
            };
            if domain.starts_with("http") {
                domain = mp_site::domain::site_domain(Some(&domain))
                    .map_err(|e| HandlerError::new(e.to_string()))?;
            }
            ensure(&state, &auth, &domain).await;
            Ok(())
        })
    })
    .with_class("app.chain.site.SiteChain");
    bus.add_listener(EventType::SiteUpdated, handler, None);
}

/// 补全一个站点的 RSS 地址；失败与退避由共用的恢复状态记录并写日志。
pub async fn ensure(state: &AppState, auth: &Arc<AuthService>, domain: &str) {
    let access = state.site_access(auth);
    state.rss().recovery.ensure(&access, domain, None).await;
}

#[cfg(test)]
#[path = "../../mp-site-access/tests/support/mod.rs"]
mod fakes;
#[cfg(test)]
#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

#[cfg(test)]
mod tests {
    use std::sync::RwLock;
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::*;

    const LINK: &str = "https://pt.example.org/torrentrss.php?passkey=FAKENEW";

    fn reply(content_type: &str, body: &str) -> Value {
        json!({"status": 200, "headers": {"content-type": content_type}, "body": body})
    }

    /// 站点更新事件补全缺失的地址，并保留手工地址；与 `CookieCloud` 同步共用恢复状态。
    #[tokio::test(flavor = "multi_thread")]
    async fn site_updated_completes_missing_rss() {
        let db = support::TestDb::create("site_rss").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        for (domain, rss) in [
            ("example.org", None),
            ("manual.test", Some("https://manual.test/rss?k=1")),
        ] {
            sqlx::query(
                "INSERT INTO site (name, domain, url, pri, rss, cookie, public, render, is_active, timeout) \
                 VALUES ($1, $1, 'https://pt.' || $1 || '/', 1, $2, 'uid=1', 0, 0, true, 15)",
            )
            .bind(domain)
            .bind(rss)
            .execute(&pool)
            .await
            .unwrap();
        }
        let env = mp_config::Environment::new([(
            "CONFIG_DIR".to_owned(),
            "/nonexistent/moviepilot-test".to_owned(),
        )]);
        let values = mp_config::SettingValues::defaults(&env);
        let settings = mp_config::Settings::from_values(env, values);
        let auth = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let http = Arc::new(fakes::FakeHttp::default());
        let page = format!(r#"<html><body><a class="faqlink" href="{LINK}">rss</a></body></html>"#);
        *http.replies.lock().unwrap() = vec![
            reply("text/html; charset=utf-8", &page),
            reply(
                "application/rss+xml",
                "<?xml version='1.0'?><rss version='2.0'><channel><title>T</title></channel></rss>",
            ),
        ];
        let state = AppState::new(Arc::new(mp_api::Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&auth));
        state.set_site_access(Arc::new(fakes::access(
            pool.clone(),
            Arc::clone(&http),
            Arc::default(),
            Arc::default(),
            fakes::settings(&json!({})),
        )));
        let bus = EventBus::new();
        bus.start();
        register(&state, &auth, &bus);
        for data in [
            json!({}),
            json!({"domain": ""}),
            json!({"domain": 1}),
            json!({"domain": "missing.test"}),
            json!({"domain": "manual.test"}),
            json!({"domain": "https://pt.example.org/"}),
        ] {
            bus.post(EventType::SiteUpdated, Some(data), None);
        }
        let mut rows: Vec<Option<String>> = Vec::new();
        for _ in 0..500 {
            rows = sqlx::query_scalar("SELECT rss FROM site ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
            if rows[0].is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            rows,
            [
                Some(LINK.to_owned()),
                Some("https://manual.test/rss?k=1".to_owned())
            ]
        );
        assert_eq!(http.requests.lock().unwrap().len(), 2);
    }
}
