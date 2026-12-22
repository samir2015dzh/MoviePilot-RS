//! 订阅监听的事件（工单 #80；Python `app/chain/subscribe/facade.py` 的三个事件处理器）。
//!
//! - `SiteDeleted`：清理默认订阅站点与全部订阅里的站点引用；
//! - `ConfigChanged`：规则组定义变更后清理默认配置与订阅里已不存在的规则组；
//! - `TransferComplete`：整理成功后同步订阅的入库进度。该事件由 Outbox 按处理器展开成持久子投递，[`outbox`] 登记本
//!   处理器那一条的派发，失败时只重试这一条。

use std::sync::Arc;

use mp_api::AppState;
use mp_auth::service::AuthService;
use mp_outbox::{
    ClaimedOutboxMessage, EVENT_HANDLER_TOPIC_PREFIX, HandlerFailure, HandlerRegistry, handler,
    sha256_hex,
};
use mp_runtime::event::{EventBus, EventHandler, EventType, HandlerError};
use serde_json::Value;

use crate::transfer_runtime::changed_keys;

const CLASS: &str = "app.chain.subscribe.SubscribeChain";
const REMOVE_SITE: &str = "app.chain.subscribe.SubscribeChain.remove_site";
const RULE_GROUPS: &str = "app.chain.subscribe.SubscribeChain.reconcile_rule_group_references";
const TRANSFER: &str = "app.chain.subscribe.SubscribeChain.sync_library_progress_after_transfer";

fn failed(error: impl std::fmt::Display) -> HandlerError {
    HandlerError::new(error.to_string())
}

/// 登记三个事件处理器。
pub fn register(state: &AppState, auth: &Arc<AuthService>, bus: &EventBus) {
    register_site_deleted(state, auth, bus);
    register_rule_groups(state, auth, bus);
    register_transfer_complete(state, auth, bus);
}

fn register_site_deleted(state: &AppState, auth: &Arc<AuthService>, bus: &EventBus) {
    let (state, auth) = (state.clone(), Arc::clone(auth));
    let listener = EventHandler::asynchronous(REMOVE_SITE, move |event| {
        let (state, auth) = (state.clone(), Arc::clone(&auth));
        let site_id = event.event_data["site_id"].clone();
        Box::pin(async move {
            if !mp_runtime::progress::truthy(&site_id) {
                return Ok(());
            }
            let service = state.subscription_service(&auth).await;
            let changed = service
                .remove_site_references(&site_id)
                .await
                .map_err(failed)?;
            tracing::info!(
                "站点 {site_id} 已删除，清理 {} 条订阅的站点引用",
                changed.len()
            );
            Ok(())
        })
    })
    .with_class(CLASS);
    bus.add_listener(EventType::SiteDeleted, listener, None);
}

fn register_rule_groups(state: &AppState, auth: &Arc<AuthService>, bus: &EventBus) {
    let (state, auth) = (state.clone(), Arc::clone(auth));
    let listener = EventHandler::asynchronous(RULE_GROUPS, move |event| {
        let (state, auth) = (state.clone(), Arc::clone(&auth));
        let changed = changed_keys(event)
            .iter()
            .any(|key| key == "UserFilterRuleGroups");
        let definitions = event.event_data["value"].clone();
        Box::pin(async move {
            if !changed {
                return Ok(());
            }
            let service = state.subscription_service(&auth).await;
            service
                .reconcile_rule_groups(&definitions)
                .await
                .map(|_| ())
                .map_err(failed)
        })
    })
    .with_class(CLASS);
    bus.add_listener(EventType::ConfigChanged, listener, None);
}

fn register_transfer_complete(state: &AppState, auth: &Arc<AuthService>, bus: &EventBus) {
    let (state, auth) = (state.clone(), Arc::clone(auth));
    let listener = EventHandler::asynchronous(TRANSFER, move |event| {
        let (state, auth) = (state.clone(), Arc::clone(&auth));
        let data = event.event_data.clone();
        Box::pin(async move {
            let chain = state
                .subscribe_chain(&auth)
                .await
                .map_err(|error| failed(error.message))?;
            chain.sync_library_progress(&data).await;
            Ok(())
        })
    })
    .with_class(CLASS);
    bus.add_listener(EventType::TransferComplete, listener, None);
}

/// 登记整理完成事件中本处理器子投递的派发（Python `dispatch_event_handler`）。
pub fn outbox(registry: HandlerRegistry, bus: &EventBus) -> HandlerRegistry {
    let topic = format!(
        "{EVENT_HANDLER_TOPIC_PREFIX}{}",
        sha256_hex(TRANSFER.as_bytes())
    );
    let bus = bus.clone();
    registry.with_topic(
        topic,
        handler(move |message: ClaimedOutboxMessage| {
            let bus = bus.clone();
            async move { dispatch(&bus, &message).await }
        }),
    )
}

async fn dispatch(bus: &EventBus, message: &ClaimedOutboxMessage) -> Result<(), HandlerFailure> {
    let kind = message.payload.get("event_type").and_then(Value::as_str);
    if kind != Some(EventType::TransferComplete.value()) {
        return Err(HandlerFailure::Error(format!(
            "未登记的持久事件：{}",
            kind.unwrap_or_default()
        )));
    }
    let payload = message.payload.get("event_payload").cloned();
    bus.send_event_strict(EventType::TransferComplete, payload, None, Some(TRANSFER))
        .await
        .map(|_| ())
        .map_err(|error| HandlerFailure::Error(error.to_string()))
}

#[cfg(test)]
mod tests {
    use std::sync::RwLock;
    use std::time::Duration;

    use mp_api::Health;
    use mp_api::subscriptions::SubscriptionRuntime;
    use mp_meta::{ParseOptions, parse_metainfo};
    use mp_outbox::{OutboxDispatcher, OutboxIntent, OutboxStore, TRANSFER_COMPLETED_TOPIC};
    use mp_recognize::MediaInfo;
    use mp_runtime::clock::{Clock, SystemClock};
    use mp_transfer::snapshot::{media_to_dict, meta_to_dict};
    use serde_json::json;
    use sqlx::PgPool;

    use super::*;
    use crate::subscribe_check::tests::Unknown;
    use crate::test_db::TestDb;

    /// 事件处理的等待上限；正常在毫秒级完成。
    const PATIENCE: usize = 3000;

    struct Host {
        _db: TestDb,
        pool: PgPool,
        bus: EventBus,
        dispatcher: OutboxDispatcher,
    }

    /// 与 `main` 相同的登记次序；`media` 为假时不注入媒体识别，订阅链不可用。
    async fn host(label: &str, media: bool) -> Host {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        // 指向不存在的目录，不读取本机配置
        let env = mp_config::Environment::new([(
            "CONFIG_DIR".to_owned(),
            "/nonexistent/moviepilot-test".to_owned(),
        )]);
        let values = mp_config::SettingValues::defaults(&env);
        let settings = mp_config::Settings::from_values(env, values);
        let settings = Arc::new(RwLock::new(settings));
        let auth = Arc::new(AuthService::new(pool.clone(), Arc::clone(&settings)));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&auth));
        let bus = EventBus::new();
        bus.start();
        state.set_event_bus(bus.clone());
        if media {
            state.set_subscriptions(SubscriptionRuntime {
                media: Some(Arc::new(Unknown::default())),
                ..SubscriptionRuntime::default()
            });
        }
        register(&state, &auth, &bus);
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let handlers = crate::outbox_handlers(&pool, &bus, &settings, &clock);
        let dispatcher = OutboxDispatcher::new(OutboxStore::new(pool.clone()), handlers, clock);
        Host {
            _db: db,
            pool,
            bus,
            dispatcher,
        }
    }

    async fn run(pool: &PgPool, statement: &'static str) {
        sqlx::query(statement).execute(pool).await.unwrap();
    }

    async fn read(pool: &PgPool, statement: &'static str) -> Value {
        let text: String = sqlx::query_scalar(statement).fetch_one(pool).await.unwrap();
        serde_json::from_str(&text).unwrap()
    }

    /// 等待查询结果变成期望值。
    async fn expect(pool: &PgPool, statement: &'static str, want: Value) {
        let mut last = Value::Null;
        for _ in 0..PATIENCE {
            last = read(pool, statement).await;
            if last == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("期望 {want}，实际 {last}");
    }

    const SITES: &str = "SELECT json_build_array((SELECT value FROM systemconfig WHERE key = 'RssSites'), \
        (SELECT json_agg(sites ORDER BY id) FROM subscribe))::text";

    #[tokio::test(flavor = "multi_thread")]
    async fn deleted_sites_leave_subscriptions() {
        let host = host("subscribe_events_site", true).await;
        run(
            &host.pool,
            "DELETE FROM systemconfig WHERE key = 'RssSites'",
        )
        .await;
        run(
            &host.pool,
            "INSERT INTO systemconfig (key, value) VALUES ('RssSites', '[1, 2]')",
        )
        .await;
        run(
            &host.pool,
            "INSERT INTO subscribe (name, type, state, sites) VALUES \
             ('甲', '电影', 'R', '[1, 2]'), ('乙', '电影', 'R', '[2]'), ('丙', '电影', 'R', '[3]')",
        )
        .await;
        // 没有编号的事件不能当作“全部站点”
        for data in [json!({}), json!({"site_id": null}), json!({"site_id": 0})] {
            host.bus.post(EventType::SiteDeleted, Some(data), None);
        }
        host.bus
            .post(EventType::SiteDeleted, Some(json!({"site_id": 2})), None);
        expect(&host.pool, SITES, json!([[1], [[1], [], [3]]])).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removed_rule_groups_leave_subscriptions() {
        const GROUPS: &str = "SELECT filter_groups::text FROM subscribe";
        let host = host("subscribe_events_rules", true).await;
        run(
            &host.pool,
            "INSERT INTO subscribe (name, type, state, filter_groups) \
             VALUES ('甲', '电影', 'R', '[\"保留\", \"删除\"]')",
        )
        .await;
        // 事件在新定义提交后发出；与库中不一致时说明已有更新的修改，不清理
        run(
            &host.pool,
            "DELETE FROM systemconfig WHERE key = 'UserFilterRuleGroups'",
        )
        .await;
        run(
            &host.pool,
            "INSERT INTO systemconfig (key, value) \
             VALUES ('UserFilterRuleGroups', '[{\"name\": \"保留\", \"rule_string\": \"4K\"}]')",
        )
        .await;
        let kept = json!([{"name": "保留", "rule_string": "4K"}]);
        let other = json!({"key": ["Directories"], "value": []});
        host.bus.post(EventType::ConfigChanged, Some(other), None);
        let changed = json!({"key": ["UserFilterRuleGroups"], "value": kept});
        host.bus.post(EventType::ConfigChanged, Some(changed), None);
        expect(&host.pool, GROUPS, json!(["保留"])).await;
    }

    fn transferred() -> Value {
        let media = json!({"type": "电视剧", "title": "剧甲", "year": "2024",
            "media_source": "themoviedb", "media_id": "100", "tmdb_id": 100});
        let media = MediaInfo::from_dict(media.as_object().unwrap()).unwrap();
        let meta = parse_metainfo("剧甲 S01E02-E03", None, None, &ParseOptions::default());
        json!({"mediainfo": media_to_dict(&media), "meta": meta_to_dict(&meta)})
    }

    /// 准备一条订阅与一条整理完成的父事件，展开后派发到没有可做的消息为止。
    async fn deliver(host: &Host) {
        run(
            &host.pool,
            "INSERT INTO subscribe (name, year, type, media_source, media_id, season, state, \
             total_episode, lack_episode, note) \
             VALUES ('剧甲', '2024', '电视剧', 'themoviedb', '100', 1, 'R', 4, 3, '[1]')",
        )
        .await;
        // 插件等其他处理器的子投递没有登记派发，应留在表中
        let idle = EventHandler::blocking("plugin.other", |_| Ok(()));
        host.bus
            .add_listener(EventType::TransferComplete, idle, None);
        let payload = transferred().as_object().unwrap().clone();
        let intent = OutboxIntent::new("t:1", TRANSFER_COMPLETED_TOPIC, payload);
        let mut conn = host.pool.acquire().await.unwrap();
        mp_outbox::stage(&mut conn, &intent, SystemClock.now())
            .await
            .unwrap();
        drop(conn);
        while host.dispatcher.dispatch_one().await.unwrap() {}
    }

    const CHILDREN: &str = "SELECT json_agg(json_build_array(payload ->> 'handler_id', status, \
        last_error IS NULL) ORDER BY payload ->> 'handler_id')::text \
        FROM outboxmessage WHERE topic LIKE 'event.handler.%' \
        AND payload ->> 'event_type' = 'transfer.complete'";

    #[tokio::test(flavor = "multi_thread")]
    async fn transferred_episodes_reach_the_subscription() {
        let host = host("subscribe_events_transfer", true).await;
        deliver(&host).await;
        expect(
            &host.pool,
            "SELECT json_build_array(note, lack_episode)::text FROM subscribe",
            json!([[1, 2, 3], 1]),
        )
        .await;
        let want = json!([
            [TRANSFER, "completed", true],
            ["plugin.other", "pending", true]
        ]);
        assert_eq!(read(&host.pool, CHILDREN).await, want);
    }

    /// 订阅链不可用时子投递保留并等待重试，不会丢失入库事实。
    #[tokio::test(flavor = "multi_thread")]
    async fn unavailable_chain_keeps_the_delivery() {
        let host = host("subscribe_events_retry", false).await;
        deliver(&host).await;
        let kept = "SELECT json_build_array(note, lack_episode)::text FROM subscribe";
        assert_eq!(read(&host.pool, kept).await, json!([[1], 3]));
        let want = json!([
            [TRANSFER, "pending", false],
            ["plugin.other", "pending", true]
        ]);
        assert_eq!(read(&host.pool, CHILDREN).await, want);
    }
}
