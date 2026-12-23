//! 插件运行时：装载条件、变更互斥、出错与崩溃隔离、停用时收尾、延迟任务、定时服务与日志。
//!
//! 与 Python 的逐步对拍在 `crates/mp-api/tests/plugin_contract.rs`；这里只测契约覆盖不到的部分。
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod database;
#[path = "support/host.rs"]
mod host;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use database::TestDb;
use host::TestHost;
use jiff::tz::TimeZone;
use mp_log::{DEFAULT_FILE_FORMAT, LogBuilder, LogConfig, LogHandle};
use mp_plugin::runtime::{ChangeError, PluginRuntime, RuntimeParts, Status};
use mp_plugin::view::ViewError;
use mp_plugin::{
    Form, Manifest, Plugin, PluginContext, PluginResult, PluginStore, Registration, Service,
    ServiceTrigger, Subscription,
};
use mp_runtime::clock::SystemClock;
use mp_runtime::event::{BoxFuture, Event, EventBus, EventType};
use mp_runtime::progress::ProgressStore;
use mp_runtime::scheduler::{Scheduler, SchedulerConfig};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, Semaphore};
use tracing_subscriber::layer::SubscriberExt as _;

/// 足够让正常情况完成、又不会把卡死拖得太久的上限。
const LIMIT: Duration = Duration::from_mins(1);

/// 测试与替身之间的开关。
#[derive(Default)]
struct Control {
    entered: Notify,
    gate: Option<Semaphore>,
    dropped: AtomicUsize,
}

struct Probe {
    ctx: PluginContext,
    config: Map<String, Value>,
    control: Arc<Control>,
}

struct CountDrop(Arc<Control>);

impl Drop for CountDrop {
    fn drop(&mut self) {
        self.0.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

static PROBE: Manifest = Manifest {
    order: 1,
    events: &[Subscription {
        event: EventType::SiteRefreshed,
        method: "on_site",
    }],
    ..Manifest::new("Probe", "探针", "1.0")
};
static OTHER: Manifest = Manifest {
    order: 2,
    ..Manifest::new("Other", "旁观者", "1.0")
};

impl Probe {
    fn mode(&self) -> &str {
        self.config
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    fn registration(manifest: &'static Manifest, control: &Arc<Control>) -> Registration {
        let control = Arc::clone(control);
        Registration::new(manifest, move |ctx, config| {
            let control = Arc::clone(&control);
            async move {
                match config.get("init").and_then(Value::as_str) {
                    Some("panic") => panic!("初始化崩溃"),
                    Some("wait") => {
                        control.entered.notify_one();
                        let gate = control.gate.as_ref().expect("开关");
                        gate.acquire().await.expect("开关").forget();
                    }
                    _ => {}
                }
                let plugin: Arc<dyn Plugin> = Arc::new(Self {
                    ctx,
                    config,
                    control,
                });
                Ok(plugin)
            }
        })
    }
}

impl Plugin for Probe {
    fn enabled(&self) -> bool {
        true
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        assert_ne!(self.mode(), "panic", "表单崩溃");
        Box::pin(async { Ok(Form::default()) })
    }

    fn services(&self) -> Vec<Service> {
        assert_ne!(self.mode(), "panic", "服务清单崩溃");
        let minutes = self.config.get("minutes").and_then(Value::as_i64);
        vec![Service {
            id: "Work".into(),
            name: "干活".into(),
            trigger: ServiceTrigger::Interval(jiff::SignedDuration::from_mins(
                minutes.unwrap_or(60),
            )),
            timeout: None,
        }]
    }

    fn run_service<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            let _guard = CountDrop(Arc::clone(&self.control));
            self.control.entered.notify_one();
            if self.mode() == "stubborn" {
                std::future::pending::<()>().await;
            }
            self.ctx.stopped().await;
            self.ctx.save_data("finished", &json!(true)).await
        })
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        assert_ne!(self.mode(), "panic", "事件处理崩溃");
        Box::pin(async {
            let text = event.event_data["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let ctx = self.ctx.clone();
            self.ctx
                .later("记录", Duration::from_millis(200), async move {
                    let mut seen = ctx.data("seen").await?.unwrap_or(json!([]));
                    if let Some(seen) = seen.as_array_mut() {
                        seen.push(json!(text));
                    }
                    ctx.save_data("seen", &seen).await
                });
            Ok(())
        })
    }
}

struct Harness {
    runtime: PluginRuntime,
    host: Arc<TestHost>,
    bus: EventBus,
    scheduler: Scheduler,
    control: Arc<Control>,
    _db: TestDb,
}

impl Harness {
    async fn new(label: &str, control: Control) -> Self {
        Self::with_log(label, control, None).await
    }

    async fn with_log(label: &str, control: Control, log: Option<LogHandle>) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.expect("建表");
        let (host, bus, control) = (TestHost::new(2), EventBus::new(), Arc::new(control));
        bus.start();
        let runtime = PluginRuntime::new(RuntimeParts {
            registrations: vec![
                Probe::registration(&OTHER, &Arc::default()),
                Probe::registration(&PROBE, &control),
            ],
            store: PluginStore::new(pool),
            bus: bus.clone(),
            host: Arc::clone(&host) as _,
            log,
        });
        let config = SchedulerConfig {
            timezone: TimeZone::UTC,
            workers: 4,
            dev: false,
            default_job_timeout: 0,
        };
        let scheduler = Scheduler::new(config, Arc::new(SystemClock), ProgressStore::default());
        runtime.attach(&scheduler);
        scheduler.init().await.expect("定时服务");
        Self {
            runtime,
            host,
            bus,
            scheduler,
            control,
            _db: db,
        }
    }

    async fn install(&self, id: &str, config: Value) {
        let store = self.runtime.store();
        let Value::Object(config) = config else {
            panic!("配置应为对象");
        };
        store.enable_host(id).await.expect("安装");
        store.save_config(id, id, &config).await.expect("配置");
    }

    async fn configure(&self, config: Value) -> Result<(), ChangeError> {
        let Value::Object(config) = config else {
            panic!("配置应为对象");
        };
        self.runtime.update_config("Probe", config).await
    }

    fn jobs(&self) -> Vec<String> {
        let mut jobs: Vec<_> = self
            .scheduler
            .list()
            .into_iter()
            .filter_map(|job| job.id)
            .collect();
        jobs.sort();
        jobs
    }

    async fn data(&self, key: &str) -> Option<Value> {
        self.runtime.store().data("Probe", key).await.expect("数据")
    }

    /// 等到数据项变成期望的值。
    async fn eventually(&self, key: &str, wanted: Value) {
        let reached = tokio::time::timeout(LIMIT, async {
            while self.data(key).await.as_ref() != Some(&wanted) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        assert!(reached.await.is_ok(), "{key} 没有变成 {wanted}");
    }

    async fn refreshed(&self, name: &str) -> bool {
        let data = json!({"name": name});
        let sent = self
            .bus
            .send_event_strict(EventType::SiteRefreshed, Some(data), None, None);
        sent.await.is_ok()
    }

    async fn finish(self) {
        self.scheduler.stop().await;
        self.runtime.stop().await;
        self.bus.stop().await;
    }
}

/// 没有装过的内置插件默认停用；启用即安装，之后重启仍然启用。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unused_builtin_stays_disabled_until_enabled() {
    let h = Harness::new("plugin_install", Control::default()).await;
    // 卸载后留下的行仍标着启用，但不在安装清单里。
    let store = h.runtime.store();
    store
        .save_config("Probe", "Probe", &Map::from_iter([("a".into(), json!(1))]))
        .await
        .expect("残留");
    h.runtime.start().await;
    assert!(matches!(
        h.runtime.form("Probe").await,
        Err(ViewError::NotLoaded(_))
    ));
    assert!(h.jobs().is_empty());
    let listed = |cards: Vec<mp_plugin::view::Card>| -> Vec<String> {
        cards.into_iter().map(|card| card.id).collect()
    };
    assert_eq!(
        listed(h.runtime.cards("market").await.expect("列表")),
        ["Probe", "Other"]
    );
    assert!(h.runtime.cards("installed").await.expect("列表").is_empty());

    assert!(h.runtime.set_enabled("Probe", true).await.expect("启用"));
    assert!(
        !h.runtime
            .set_enabled("Probe", true)
            .await
            .expect("重复启用")
    );
    assert_eq!(store.installed().await.expect("清单"), ["Probe"]);
    assert_eq!(store.config("Probe").await.expect("配置")["a"], 1);
    assert_eq!(h.jobs(), ["Probe_Work"]);
    assert_eq!(
        listed(h.runtime.cards("all").await.expect("列表")),
        ["Probe", "Other"]
    );

    // 没有内置的标识不能启用，也不留下记录。
    assert!(!h.runtime.set_enabled("Missing", true).await.expect("启用"));
    assert_eq!(store.installed().await.expect("清单"), ["Probe"]);
    // 等级不够时不加载，也不向没有装过的人展示。
    h.host.set_level(0);
    h.runtime.auth_changed().await;
    assert!(matches!(
        h.runtime.form("Probe").await,
        Err(ViewError::NotLoaded(_))
    ));
    assert_eq!(
        h.runtime.reload("Probe").await.expect("重载"),
        Status::BlockedByPolicy
    );
    assert!(listed(h.runtime.cards("market").await.expect("列表")).is_empty());
    h.host.set_level(1);
    h.runtime.auth_changed().await;
    assert!(h.runtime.form("Probe").await.is_ok());
    h.finish().await;
}

/// 一个插件在任何地方崩溃，都只影响它自己的这一次调用。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crashing_plugin_does_not_affect_others() {
    let h = Harness::new("plugin_crash", Control::default()).await;
    h.install("Probe", json!({"init": "panic"})).await;
    h.install("Other", json!({"x": 1})).await;
    h.runtime.start().await;
    assert_eq!(h.jobs(), ["Other_Work"]);
    assert_eq!(h.runtime.summary()["failed_count"], 1);
    assert_eq!(
        h.runtime.reload("Probe").await.expect("重载"),
        Status::LoadFailed
    );

    // 保存新配置时再加载一次：仍然有误的说明原因，改对了就开始运行。
    let failed = h.configure(json!({"init": "panic", "x": 1})).await;
    assert!(matches!(failed, Err(ChangeError::Refused(_))), "{failed:?}");
    assert_eq!(h.jobs(), ["Other_Work"]);
    h.configure(json!({"x": 1})).await.expect("配置");
    assert_eq!(h.jobs(), ["Other_Work", "Probe_Work"]);
    assert_eq!(h.runtime.summary()["failed_count"], 0);

    h.runtime.reset("Probe").await.expect("重置");
    assert_eq!(h.jobs(), ["Other_Work", "Probe_Work"]);
    h.configure(json!({"mode": "panic"})).await.expect("配置");
    assert_eq!(h.jobs(), ["Other_Work"]);
    assert_eq!(h.runtime.form("Probe").await, Ok(json!({})));
    assert!(!h.refreshed("崩溃").await);
    assert!(h.runtime.form("Other").await.is_ok());

    // 新配置构造失败时保留原来的对象继续运行，配置已经保存。
    h.configure(json!({"minutes": 5})).await.expect("配置");
    let failed = h.configure(json!({"init": "panic"})).await;
    assert!(matches!(failed, Err(ChangeError::Refused(_))), "{failed:?}");
    assert_eq!(h.jobs(), ["Other_Work", "Probe_Work"]);
    assert_eq!(
        h.runtime.store().config("Probe").await.expect("配置")["init"],
        "panic"
    );
    h.finish().await;
}

/// 一次只做一个变更；请求中途断开，变更仍会做完；停机后不再接受。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_are_exclusive_and_survive_a_dropped_request() {
    let control = Control {
        gate: Some(Semaphore::new(0)),
        ..Control::default()
    };
    let h = Harness::new("plugin_busy", control).await;
    h.runtime.start().await;
    h.install("Probe", json!({"init": "wait"})).await;
    let runtime = h.runtime.clone();
    let request = tokio::spawn(async move { runtime.reload("Probe").await });
    h.control.entered.notified().await;
    request.abort();
    let _ = request.await;

    let busy = h
        .runtime
        .set_enabled("Other", true)
        .await
        .expect_err("应当拒绝")
        .to_string();
    assert!(
        busy.starts_with("插件变更正忙：Probe init_plugin 已执行 "),
        "{busy}"
    );
    assert!(busy.ends_with("，拒绝启用插件实例 Other"), "{busy}");
    let summary = h.runtime.summary();
    assert_eq!(summary["ready"], false);
    assert_eq!(summary["pending_count"], 1);
    assert_eq!(summary["active_operation"]["operation"], "重载插件 Probe");

    h.control.gate.as_ref().expect("开关").add_permits(1);
    let done = tokio::time::timeout(LIMIT, async {
        while h.runtime.summary()["ready"] != true {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    assert!(done.await.is_ok());
    assert_eq!(h.jobs(), ["Probe_Work"]);

    h.runtime.stop().await;
    let sealed = h
        .runtime
        .reload("Probe")
        .await
        .expect_err("应当拒绝")
        .to_string();
    assert_eq!(sealed, "插件运行时已进入停机阶段，拒绝重载插件 Probe");
    h.finish().await;
}

/// 停用时在途任务收到停止信号可以收尾；不理会的到时限后取消。之后任务从列表消失，也不能再执行。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabling_ends_running_work() {
    let h = Harness::new("plugin_stop", Control::default()).await;
    h.install("Probe", json!({})).await;
    h.runtime.start().await;
    for (mode, finished) in [("polite", true), ("stubborn", false)] {
        h.configure(json!({"mode": mode})).await.expect("配置");
        h.runtime
            .store()
            .delete_data("Probe", "finished")
            .await
            .expect("数据");
        let before = h.control.dropped.load(Ordering::SeqCst);
        let scheduler = h.scheduler.clone();
        let run = tokio::spawn(async move { scheduler.start("Probe_Work", None).await });
        h.control.entered.notified().await;
        let disabled = tokio::time::timeout(LIMIT, h.runtime.set_enabled("Probe", false));
        assert!(disabled.await.expect("停用卡住").expect("停用"));
        assert_eq!(
            h.control.dropped.load(Ordering::SeqCst),
            before + 1,
            "{mode}"
        );
        assert_eq!(h.data("finished").await.is_some(), finished, "{mode}");
        assert!(tokio::time::timeout(LIMIT, run).await.is_ok());
        assert!(h.jobs().is_empty());
        assert!(h.refreshed("停用后").await, "停用后事件直接跳过");
        assert!(h.runtime.set_enabled("Probe", true).await.expect("启用"));
    }
    h.finish().await;
}

/// 延迟任务：同名的依次执行；重新保存配置或停用后，还没开始的不再执行。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_work_is_queued_and_cancelled() {
    let h = Harness::new("plugin_later", Control::default()).await;
    h.install("Probe", json!({})).await;
    h.runtime.start().await;
    for name in ["一", "二", "三"] {
        assert!(h.refreshed(name).await);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.eventually("seen", json!(["一", "二", "三"])).await;

    assert!(h.refreshed("旧配置").await);
    h.configure(json!({"minutes": 1})).await.expect("配置");
    assert!(h.refreshed("新配置").await);
    h.eventually("seen", json!(["一", "二", "三", "新配置"]))
        .await;
    assert!(h.refreshed("停用前").await);
    h.runtime.set_enabled("Probe", false).await.expect("停用");
    h.runtime.set_enabled("Probe", true).await.expect("启用");
    assert!(h.refreshed("最后").await);
    h.eventually("seen", json!(["一", "二", "三", "新配置", "最后"]))
        .await;
    h.finish().await;
}

/// 改配置立即重排；重建定时服务时插件任务仍在；自带内容不同的分身互不影响。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jobs_follow_configuration_and_scheduler_reload() {
    let h = Harness::new("plugin_jobs", Control::default()).await;
    h.install("Probe", json!({"minutes": 60})).await;
    h.runtime.start().await;
    let next = || {
        let at = h.scheduler.next_run_time("Probe_Work").expect("下次执行");
        at.duration_since(jiff::Timestamp::now()).as_mins()
    };
    assert!((58..=60).contains(&next()));
    h.configure(json!({"minutes": 600})).await.expect("配置");
    assert!((598..=600).contains(&next()));
    h.scheduler
        .reload(h.scheduler.config())
        .await
        .expect("重建");
    assert_eq!(h.jobs(), ["Probe_Work"]);
    assert!((598..=600).contains(&next()));
    let job = h.scheduler.list().remove(0);
    assert_eq!(
        (job.name.as_deref(), job.provider.as_deref()),
        (Some("干活"), Some("探针"))
    );
    h.finish().await;
}

/// 标识不分大小写也不能重复：日志文件与资源路径按小写区分插件。
#[tokio::test]
#[should_panic(expected = "插件标识不合法或重复：PROBE")]
async fn duplicate_ids_are_rejected() {
    static SAME: Manifest = Manifest::new("PROBE", "重复", "1.0");
    let pool = sqlx::PgPool::connect_lazy("postgresql://localhost/none").expect("惰性连接");
    let _ = PluginRuntime::new(RuntimeParts {
        registrations: vec![
            Probe::registration(&PROBE, &Arc::default()),
            Probe::registration(&SAME, &Arc::default()),
        ],
        store: PluginStore::new(pool),
        bus: EventBus::new(),
        host: TestHost::new(0),
        log: None,
    });
}

/// 插件的日志写进自己的文件，等级按实例立即生效，出错也不带配置里的凭据。
#[tokio::test]
async fn logs_go_to_the_plugin_file() {
    const COOKIE: &str = "log-cookie-000000";
    let root = std::env::temp_dir().join(format!("mp-plugin-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (layer, log) = LogBuilder::new().no_console().build();
    // 只有一个订阅者时，别的测试线程先走到的日志语句会被记成永不输出，再留一个空的避开。
    let _spare = tracing::Dispatch::new(tracing_subscriber::registry::Registry::default());
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::registry::Registry::default().with(layer),
    );
    log.configure(&LogConfig {
        debug: false,
        log_level: "INFO".into(),
        max_file_size_bytes: 1 << 20,
        backup_count: 1,
        console_format: DEFAULT_FILE_FORMAT.into(),
        file_format: DEFAULT_FILE_FORMAT.into(),
        queue_size: 1000,
        log_path: root.clone(),
    });
    let read = |name: &str| {
        assert!(log.flush(LIMIT));
        std::fs::read_to_string(root.join(name)).unwrap_or_default()
    };
    let h = Harness::with_log("plugin_log", Control::default(), Some(log.clone())).await;
    h.install("Probe", json!({"mode": "panic", "cookie": COOKIE}))
        .await;
    h.runtime.start().await;
    assert!(!h.refreshed("a").await);
    let own = read("plugins/probe.log");
    assert!(own.contains("加载插件：Probe"), "{own}");
    assert!(own.contains("内部错误"), "{own}");
    assert!(!read("moviepilot.log").contains("加载插件：Probe"));

    let level = h.runtime.set_log_level("Probe", "Probe", "CRITICAL", None);
    level.await.expect("等级");
    let before = read("plugins/probe.log");
    h.runtime.reload("Probe").await.expect("重载");
    assert_eq!(read("plugins/probe.log"), before);
    h.runtime
        .clear_log_level("Probe", "Probe")
        .await
        .expect("恢复");
    h.runtime.reload("Probe").await.expect("重载");
    assert!(read("plugins/probe.log").len() > before.len());
    for name in ["plugins/probe.log", "moviepilot.log"] {
        assert!(!read(name).contains(COOKIE), "{name}");
    }
    h.finish().await;
    log.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

/// 给 Outbox 用的名单：加载完成前不就绪；停用的照样收（收到时跳过），等级不够的留着等，分身按自己的标识。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbox_deliveries_follow_the_loaded_instances() {
    let harness = Harness::new("plugin_outbox", Control::default()).await;
    let runtime = harness.runtime.clone();
    let (own, copy) = (
        "app.plugins.probe.Probe.on_site",
        "app.plugins.probecopy.ProbeCopy.on_site",
    );
    let ready = || {
        let mut handlers = runtime.deliverable_handlers();
        handlers.sort();
        handlers
    };
    let waiting = || {
        let mut handlers = runtime.waiting_handlers(EventType::SiteRefreshed);
        handlers.sort();
        handlers
    };
    harness.install("Probe", json!({})).await;
    let store = runtime.store();
    for id in ["ProbeCopy", "ProbeIdle"] {
        let saved = store.save_config(id, "Probe", &Map::new()).await;
        saved.expect("分身");
    }
    store.enable("ProbeCopy").await.expect("启用分身");
    assert!(!runtime.settled(Duration::from_millis(50)).await);
    assert!(ready().is_empty());

    // 停用的分身不等。
    harness.host.set_level(0);
    runtime.start().await;
    assert!(runtime.settled(LIMIT).await);
    let idle = "app.plugins.probeidle.ProbeIdle.on_site";
    assert_eq!(ready(), [idle]);
    assert_eq!(waiting(), [own, copy]);
    assert!(runtime.waiting_handlers(EventType::UserMessage).is_empty());

    // 等着的时候停用，也不再等。
    runtime.set_enabled("ProbeCopy", false).await.expect("停用");
    assert_eq!(ready(), [copy, idle]);
    assert_eq!(waiting(), [own]);

    harness.host.set_level(2);
    runtime.auth_changed().await;
    assert_eq!(ready(), [own, copy, idle]);
    assert!(waiting().is_empty());

    runtime.set_enabled("Probe", false).await.expect("停用");
    assert_eq!(ready(), [own, copy, idle]);
    harness.finish().await;
}
