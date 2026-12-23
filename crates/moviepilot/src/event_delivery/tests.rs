//! 留给插件的子投递：即时投递成功时没有，中断后只补一次，停用的跳过，没加载好的等着，太久以前的不补。

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Mutex, RwLock};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_api::Health;
use mp_auth::service::AuthService;
use mp_message::Message;
use mp_outbox::{OutboxDispatcher, OutboxIntent, OutboxRecovery, SUBSCRIBE_MODIFIED_TOPIC};
use mp_plugin::runtime::{PluginRuntime, RuntimeParts};
use mp_plugin::{
    Form, Host, Manifest, Plugin, PluginError, PluginResult, PluginStore, Registration,
    Subscription,
};
use mp_runtime::clock::ManualClock;
use mp_runtime::event::{BoxFuture, Event};
use serde_json::{Map, json};
use sqlx::PgPool;

use super::*;
use crate::test_db::TestDb;

const START: &str = "2026-12-10T08:00:00Z";
const EVENT: EventType = EventType::SubscribeModified;

static PLAIN: Manifest = Manifest {
    events: &[Subscription {
        event: EVENT,
        method: "on_modified",
    }],
    ..Manifest::new("Plain", "普通插件", "1.0")
};
static HIGHER: Manifest = Manifest {
    events: PLAIN.events,
    auth_level: 2,
    ..Manifest::new("Higher", "要认证的插件", "1.0")
};

/// 处理过的事件：实例与订阅编号；`fail` 时每次都返回错误。
#[derive(Default)]
struct Seen {
    handled: Mutex<Vec<(String, i64)>>,
    fail: AtomicBool,
    /// 停下插件前等这个开关。
    gate: tokio::sync::Mutex<()>,
    closing: tokio::sync::Notify,
}

struct Double {
    id: String,
    enabled: bool,
    seen: Arc<Seen>,
}

impl Plugin for Double {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        Box::pin(async { Ok(Form::default()) })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            self.seen.closing.notify_one();
            drop(self.seen.gate.lock().await);
        })
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            let id = event.event_data["subscribe_id"].as_i64().unwrap();
            self.seen
                .handled
                .lock()
                .unwrap()
                .push((self.id.clone(), id));
            if self.seen.fail.load(Ordering::SeqCst) {
                return Err(PluginError::new("暂时不行"));
            }
            Ok(())
        })
    }
}

struct Level(Arc<AtomicI64>);

impl Host for Level {
    fn auth_level(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
    fn timezone(&self) -> TimeZone {
        TimeZone::UTC
    }
    fn notify(&self, _: Message) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn alert(&self, _: &str, _: &str) {}
    fn plugin_link(&self, _: &str) -> Option<String> {
        None
    }
}

/// 数据库与时钟，重启前后是同一份。
struct World {
    _db: TestDb,
    pool: PgPool,
    clock: Arc<ManualClock>,
    seen: Arc<Seen>,
    level: Arc<AtomicI64>,
}

/// 一次运行：与 `main` 相同的登记次序。
struct Process {
    state: AppState,
    bus: EventBus,
    plugins: PluginRuntime,
    outbox: OutboxRecovery,
}

impl World {
    async fn new(label: &str) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let start: Timestamp = START.parse().unwrap();
        Self {
            _db: db,
            pool,
            clock: Arc::new(ManualClock::new(start)),
            seen: Arc::default(),
            level: Arc::new(AtomicI64::new(1)),
        }
    }

    async fn run(&self, statement: &str) {
        let statement = sqlx::AssertSqlSafe(statement.to_owned());
        sqlx::raw_sql(statement).execute(&self.pool).await.unwrap();
    }

    /// 装上这些实例：标识、源插件、插件自己的开关。
    async fn install(&self, instances: &[(&str, &str, bool)]) {
        let sources: Vec<&str> = instances.iter().map(|(_, source, _)| *source).collect();
        self.run(&format!(
            "INSERT INTO systemconfig (key, value) VALUES ('UserInstalledPlugins', '{}') \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            json!(sources)
        ))
        .await;
        for (id, source, enabled) in instances {
            self.run(&format!(
                "INSERT INTO plugininstance (instance_id, source_plugin_id, is_default_target, is_enabled, config_data, \
                 created_at, updated_at) VALUES ('{id}', '{source}', false, true, '{{\"enabled\": {enabled}}}', \
                 '{START}', '{START}')"
            ))
            .await;
        }
    }

    /// 启动，插件还没有加载。
    async fn boot(&self) -> Process {
        // 指向不存在的目录，不读取本机配置
        let env = mp_config::Environment::new([(
            "CONFIG_DIR".to_owned(),
            "/nonexistent/moviepilot-test".to_owned(),
        )]);
        let values = mp_config::SettingValues::defaults(&env);
        let settings = mp_config::Settings::from_values(env, values);
        let settings = Arc::new(RwLock::new(settings));
        let auth = Arc::new(AuthService::new(self.pool.clone(), Arc::clone(&settings)));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&auth));
        let bus = EventBus::new();
        bus.start();
        state.set_event_bus(bus.clone());
        state.set_subscriptions(mp_api::subscriptions::SubscriptionRuntime {
            clock: self.clock.clone(),
            ..Default::default()
        });
        let clock: Arc<dyn Clock> = self.clock.clone();
        let messenger = crate::messages::assemble(&state, &auth, &bus, &clock)
            .await
            .unwrap();
        let store = OutboxStore::new(self.pool.clone());
        let handlers =
            crate::outbox_handlers(&state, &self.pool, &bus, &settings, &clock, &messenger);
        let outbox = OutboxRecovery::new(OutboxDispatcher::new(store, handlers, clock));
        let registrations = [&PLAIN, &HIGHER].map(|manifest: &'static Manifest| {
            let seen = Arc::clone(&self.seen);
            Registration::new(manifest, move |ctx, config: Map<String, Value>| {
                let double = Double {
                    id: ctx.id().to_owned(),
                    enabled: config.get("enabled") == Some(&json!(true)),
                    seen: Arc::clone(&seen),
                };
                async move { Ok(Arc::new(double) as Arc<dyn Plugin>) }
            })
        });
        let plugins = PluginRuntime::new(RuntimeParts {
            registrations: registrations.into(),
            store: PluginStore::new(self.pool.clone()),
            bus: bus.clone(),
            host: Arc::new(Level(Arc::clone(&self.level))),
            log: None,
        });
        state.set_plugins(plugins.clone());
        Process {
            state,
            bus,
            plugins,
            outbox,
        }
    }

    /// 业务已经提交、还没来得及投递的事件，`hours` 小时以前入库。
    async fn interrupted(&self, id: i64, hours: i64) {
        let payload = json!({"subscribe_id": id}).as_object().unwrap().clone();
        let intent = OutboxIntent::new(format!("m:{id}"), SUBSCRIBE_MODIFIED_TOPIC, payload);
        let mut conn = self.pool.acquire().await.unwrap();
        let at = self.clock.now() - SignedDuration::from_hours(hours);
        mp_outbox::stage(&mut conn, &intent, at).await.unwrap();
    }

    fn handled(&self) -> Vec<(String, i64)> {
        let mut handled = std::mem::take(&mut *self.seen.handled.lock().unwrap());
        handled.sort();
        handled
    }

    /// 子投递：处理器、状态、认领过几次。
    async fn children(&self) -> Value {
        let rows: Option<String> = sqlx::query_scalar(
            "SELECT json_agg(json_build_array(payload ->> 'handler_id', status, attempt) \
             ORDER BY payload ->> 'handler_id' COLLATE \"C\", id)::text FROM outboxmessage WHERE topic LIKE 'event.handler.%'",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap();
        rows.map_or_else(|| json!([]), |rows| serde_json::from_str(&rows).unwrap())
    }
}

impl Process {
    /// 执行几轮定时派发，每一轮都等启动的主题做完。每轮推进时钟，退避中的也会到期。
    async fn dispatch(&self, world: &World) {
        let ready = ready(&self.state);
        for _ in 0..12 {
            world.clock.advance(SignedDuration::from_secs(20));
            assert!(self.outbox.tick_when(&ready).await.unwrap());
            while !self.outbox.active_topics().is_empty() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    }

    /// 修改订阅，走正式的即时投递；返回是否已经发布。
    async fn modify(&self) -> Option<bool> {
        let service = self.state.auth().unwrap();
        let service = self.state.subscription_service(&service).await;
        let actor = mp_subscribe::service::SubscriptionActor {
            name: "admin".into(),
            is_superuser: true,
        };
        let changed = service.update_status(7, "P", &actor).await.ok()?;
        changed.map(|changed| changed.event_published)
    }

    /// 停机：先停插件，再停总线。
    async fn stop(self) {
        self.plugins.stop().await;
        self.bus.stop().await;
    }
}

fn once(ids: &[&str], event: i64) -> Vec<(String, i64)> {
    ids.iter().map(|id| ((*id).to_owned(), event)).collect()
}

const PLAIN_ID: &str = "app.plugins.plain.Plain.on_modified";
const COPY_ID: &str = "app.plugins.plaincopy.PlainCopy.on_modified";
const HIGHER_ID: &str = "app.plugins.higher.Higher.on_modified";
const SUBSCRIPTION: &str =
    "INSERT INTO subscribe (id, name, type, state) VALUES (7, '甲', '电影', 'R')";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delivered_event_is_handled_once() {
    let world = World::new("delivery_once").await;
    world.install(&[("Plain", "Plain", true)]).await;
    world.run(SUBSCRIPTION).await;
    let process = world.boot().await;
    process.plugins.start().await;
    assert_eq!(process.modify().await, Some(true));
    assert!(
        process
            .bus
            .drain(Some(Duration::from_secs(30)), false)
            .await
    );
    assert_eq!(world.handled(), once(&["Plain"], 7));
    process.dispatch(&world).await;
    assert_eq!(world.handled(), []);
    assert_eq!(world.children().await, json!([]));
    process.stop().await;
}

/// 总线已经停下时发不出去，事件留着，重启后补一次。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_event_is_delivered_after_the_restart() {
    let world = World::new("delivery_refused").await;
    world.install(&[("Plain", "Plain", true)]).await;
    world.run(SUBSCRIPTION).await;
    let process = world.boot().await;
    process.plugins.start().await;
    process.bus.stop().await;
    assert_eq!(process.modify().await, None);
    assert_eq!(world.handled(), []);

    let process = world.boot().await;
    process.plugins.start().await;
    process.dispatch(&world).await;
    assert_eq!(world.handled(), once(&["Plain"], 7));
    assert_eq!(world.children().await, json!([[PLAIN_ID, "completed", 1]]));
    process.stop().await;
}

/// 进程在投递前中断。重启时派发先跑起来：要等插件加载好才展开，不然名单里没有它们。分身、正在等认证的插件也都补到，各一次。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_event_waits_for_the_plugins() {
    let world = World::new("delivery_interrupted").await;
    world
        .install(&[
            ("Plain", "Plain", true),
            ("PlainCopy", "Plain", true),
            ("Higher", "Higher", true),
        ])
        .await;
    world.interrupted(1, 0).await;
    let process = world.boot().await;
    let (outbox, ready) = (process.outbox.clone(), ready(&process.state));
    let round = tokio::spawn(async move { outbox.tick_when(&ready).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!round.is_finished(), "没有等插件加载");
    assert_eq!(world.children().await, json!([]));

    process.plugins.start().await;
    assert!(round.await.unwrap());
    process.dispatch(&world).await;
    assert_eq!(world.handled(), once(&["Plain", "PlainCopy"], 1));
    // 等级不够的一直等着，不消耗次数。
    let done = json!([[PLAIN_ID, "completed", 1], [COPY_ID, "completed", 1]]);
    let mut waiting = done.clone();
    waiting
        .as_array_mut()
        .unwrap()
        .insert(0, json!([HIGHER_ID, "pending", 0]));
    assert_eq!(world.children().await, waiting);

    world.level.store(2, Ordering::SeqCst);
    process.plugins.auth_changed().await;
    process.dispatch(&world).await;
    assert_eq!(world.handled(), once(&["Higher"], 1));
    assert_eq!(
        world.children().await[0],
        json!([HIGHER_ID, "completed", 1])
    );
    process.stop().await;
}

/// 展开之后插件停用、卸载：跳过并结清，再启用也不补。第三方插件留下的不动。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_plugins_are_skipped_and_others_untouched() {
    let world = World::new("delivery_skipped").await;
    world.install(&[("Plain", "Plain", false)]).await;
    let mut conn = world.pool.acquire().await.unwrap();
    let third = "app.plugins.third.Third.on_modified";
    // Python 版展开好、没投完的：一个插件停用了，一个没有安装，一个是第三方的。
    for id in [PLAIN_ID, HIGHER_ID, third] {
        let payload = json!({
            "event_type": EVENT.value(), "event_key": "m:gone", "handler_id": id, "event_payload": {"subscribe_id": 3},
        });
        let payload = payload.as_object().unwrap().clone();
        let intent = OutboxIntent::new(format!("event.handler:{id}"), topic(id), payload);
        mp_outbox::stage(&mut conn, &intent, world.clock.now())
            .await
            .unwrap();
    }
    drop(conn);
    let process = world.boot().await;
    process.plugins.start().await;
    process.dispatch(&world).await;
    assert_eq!(world.handled(), []);
    let want = json!([
        [HIGHER_ID, "completed", 1],
        [PLAIN_ID, "completed", 1],
        [third, "pending", 0]
    ]);
    assert_eq!(world.children().await, want);
    let config = json!({"enabled": true}).as_object().unwrap().clone();
    process
        .plugins
        .update_config("Plain", config)
        .await
        .unwrap();
    process.dispatch(&world).await;
    assert_eq!(world.handled(), []);
    process.stop().await;
}

/// 按父事件的年龄算：一天以内的补发，更早的跳过并结清，不管是哪一版、什么时候展开的。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_of_long_ago_are_not_replayed() {
    let world = World::new("delivery_old").await;
    world.install(&[("Plain", "Plain", true)]).await;
    for id in 1..=30 {
        world.interrupted(id, 25 + id).await;
    }
    world.interrupted(31, 23).await;
    let process = world.boot().await;
    process.plugins.start().await;
    process.dispatch(&world).await;
    assert_eq!(world.handled(), once(&["Plain"], 31));
    let children = world.children().await;
    let children = children.as_array().unwrap();
    assert_eq!(children.len(), 31);
    assert!(
        children.iter().all(|child| child[1] == "completed"),
        "{children:?}"
    );
    process.stop().await;
}

/// 处理器一直出错：有限次重试后进死信。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failing_plugins_are_retried_a_few_times() {
    let world = World::new("delivery_failing").await;
    world.install(&[("Plain", "Plain", true)]).await;
    world.interrupted(1, 0).await;
    world.seen.fail.store(true, Ordering::SeqCst);
    let process = world.boot().await;
    process.plugins.start().await;
    process.dispatch(&world).await;
    assert_eq!(world.handled(), once(&["Plain"; 5], 1));
    assert_eq!(world.children().await, json!([[PLAIN_ID, "dead", 5]]));
    process.stop().await;
}

/// 一轮派发进行中插件才开始重载：那一刻它是停用的，既不能漏掉展开，也不能当成停用跳过。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_in_the_middle_of_a_round_loses_nothing() {
    let world = World::new("delivery_reload").await;
    world.install(&[("Plain", "Plain", true)]).await;
    let process = world.boot().await;
    process.plugins.start().await;
    // 每次都在停下旧实例的途中派发；`tick` 不等插件，相当于已经过了检查。
    let round = async || {
        let held = world.seen.gate.lock().await;
        let plugins = process.plugins.clone();
        let reload = tokio::spawn(async move { plugins.reload("Plain").await.unwrap() });
        world.seen.closing.notified().await;
        world.clock.advance(SignedDuration::from_secs(20));
        process.outbox.tick().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(world.handled(), []);
        drop(held);
        reload.await.unwrap();
    };
    world.interrupted(1, 0).await;
    round().await;
    assert_eq!(world.children().await, json!([]), "重载途中展开了");
    // 只做一条：展开好，子投递还没有执行。
    world.clock.advance(SignedDuration::from_mins(5));
    let expanded = process.outbox.dispatcher().dispatch_one().await;
    assert!(expanded.unwrap());
    assert_eq!(world.children().await, json!([[PLAIN_ID, "pending", 0]]));
    assert_eq!(world.handled(), []);
    round().await;
    process.dispatch(&world).await;
    assert_eq!(world.handled(), once(&["Plain"], 1));
    assert_eq!(world.children().await[0][1], "completed");
    process.stop().await;
}
