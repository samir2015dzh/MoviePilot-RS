//! 测试装置：一次性数据库、插件运行时、模拟下载器、临时目录里的数据文件与站点的替身。
//!
//! 日志由每个测试自己的线程收集，测试要用单线程运行时。

#![allow(dead_code)]

#[path = "../../../mp-db/tests/support/mod.rs"]
pub mod database;
#[path = "../../../mp-plugin/tests/support/host.rs"]
pub mod host;
pub mod webui;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use database::TestDb;
use host::TestHost;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use mp_downloader::qbittorrent::Qbittorrent;
use mp_downloader::{DownloaderConf, parse_downloader_configs};
use mp_plugin::PluginStore;
use mp_plugin::runtime::{PluginRuntime, RuntimeParts};
use mp_plugin_downloaderhelper::host::{Downloaders, HostResult, Site, Sites};
use mp_plugin_downloaderhelper::{Deps, SERVICE, registration};
use mp_runtime::clock::{ManualClock, SystemClock};
use mp_runtime::event::{BoxFuture, EventBus, EventType};
use mp_runtime::progress::ProgressStore;
use mp_runtime::scheduler::{ScheduleInfo, Scheduler, SchedulerConfig};
use serde_json::{Map, Value, json};
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::layer::SubscriberExt as _;
use webui::{Log, Qb, WebUi, erase};

pub const ID: &str = "DownloaderHelper";
pub const QB: &str = "下载器一";
/// 足够让正常情况完成、又不会把卡死拖得太久的上限。
pub const LIMIT: Duration = Duration::from_mins(1);

pub fn hash(index: u64) -> String {
    format!("{index:040x}")
}

/// 临时目录，用完删除。
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "mp102-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).expect("临时目录");
        Self(path.canonicalize().expect("临时目录"))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn text(&self) -> &str {
        self.0.to_str().expect("路径")
    }

    /// 建一个文件；以 `/` 结尾时建目录。
    pub fn create(&self, name: &str) {
        let path = self.0.join(name);
        if name.ends_with('/') {
            std::fs::create_dir_all(path).expect("建目录");
            return;
        }
        std::fs::create_dir_all(path.parent().expect("上级目录")).expect("建目录");
        std::fs::write(path, "合成数据").expect("建文件");
    }

    pub fn remove(&self, name: &str) {
        erase(&self.0, &self.0.join(name));
    }

    /// 全部文件，按路径排序。
    pub fn files(&self) -> Vec<String> {
        let (mut files, mut waiting) = (Vec::new(), vec![self.0.clone()]);
        while let Some(dir) = waiting.pop() {
            for entry in std::fs::read_dir(dir).expect("读目录") {
                let path = entry.expect("目录项").path();
                if path.is_dir() {
                    waiting.push(path);
                } else {
                    let name = path.strip_prefix(&self.0).expect("在临时目录里");
                    files.push(name.to_str().expect("路径").to_owned());
                }
            }
        }
        files.sort();
        files
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 站点资源的替身；`broken` 表示读取失败。
#[derive(Default)]
pub struct TestSites {
    /// 域名、名称、地址。
    pub sites: Vec<(String, String, String)>,
    pub broken: bool,
}

impl Sites for TestSites {
    fn site<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, HostResult<Option<Site>>> {
        Box::pin(async move {
            if self.broken {
                return Err("合成的站点故障".to_owned());
            }
            let found = self.sites.iter().find(|(known, ..)| known == domain);
            Ok(found.map(|(_, name, url)| Site {
                name: name.clone(),
                url: url.clone(),
            }))
        })
    }
}

struct TestDownloaders(Vec<(DownloaderConf, Arc<Qbittorrent>)>);

impl Downloaders for TestDownloaders {
    fn configs(&self) -> Vec<DownloaderConf> {
        self.0.iter().map(|(conf, _)| conf.clone()).collect()
    }

    fn instance(&self, name: &str) -> Option<Arc<Qbittorrent>> {
        let named = |(conf, _): &&(DownloaderConf, _)| {
            conf.name.as_deref() == Some(name) && conf.is_enabled()
        };
        self.0
            .iter()
            .find(named)
            .map(|(_, client)| Arc::clone(client))
    }
}

/// 一个下载器。
pub struct Client {
    pub name: String,
    pub qb: Qb,
    pub connected: bool,
    /// 覆盖下载器配置里的项。
    pub conf: Value,
}

impl Client {
    pub fn new(name: &str, torrents: Vec<Value>) -> Self {
        Self {
            name: name.to_owned(),
            qb: Qb {
                torrents,
                ..Qb::default()
            },
            connected: true,
            conf: json!({}),
        }
    }
}

/// 场景的材料。
#[derive(Default)]
pub struct Setup {
    pub clients: Vec<Client>,
    pub sites: TestSites,
    pub config: Value,
    pub files: Vec<String>,
    /// 其他插件的标识与配置。
    pub others: Vec<(String, Value)>,
}

/// 收集本线程的日志。
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                write!(self.0, "{}={value:?} ", field.name()).expect("写入");
            }
        }
        let level = *event.metadata().level();
        if level > tracing::Level::INFO && !event.metadata().target().starts_with("mp_") {
            return;
        }
        let mut text = Text(format!("{level} "));
        event.record(&mut text);
        self.0.lock().expect("锁").push(text.0);
    }
}

/// 加载好的插件与它的外围。
pub struct Harness {
    pub root: TempDir,
    pub runtime: PluginRuntime,
    pub bus: EventBus,
    pub scheduler: Scheduler,
    pub host: Arc<TestHost>,
    pub clock: Arc<ManualClock>,
    pub clients: Vec<WebUi>,
    log: Log,
    captured: Captured,
    _guard: DefaultGuard,
    _db: TestDb,
}

impl Harness {
    /// 建库、写入材料并加载插件。任务与配置里的 `{root}` 换成临时目录。
    pub async fn new(label: &str, setup: Setup) -> Self {
        // 没有进程级的收集器时，日志点可能被别的测试先走到而缓存成关闭。
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        let captured = Captured::default();
        let subscriber = tracing_subscriber::registry().with(captured.clone());
        let guard = tracing::subscriber::set_default(subscriber);
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.expect("建表");
        let root = TempDir::new();
        for file in &setup.files {
            root.create(file);
        }
        let log = Log::default();
        let (mut clients, mut instances) = (Vec::new(), Vec::new());
        for mut client in setup.clients {
            client.qb.torrents = rooted(&json!(client.qb.torrents), root.text())
                .as_array()
                .cloned()
                .expect("任务");
            client.qb.root = Some(root.path().to_owned());
            let webui = WebUi::start(&client.name, client.qb, &log).await;
            if !client.connected {
                webui.stop();
            }
            let mut conf = json!({"name": client.name, "type": "qbittorrent", "enabled": true, "default": false, "config": {"host": "x"}});
            for (key, value) in rooted(&client.conf, root.text()).as_object().expect("配置") {
                conf[key] = value.clone();
            }
            let conf = parse_downloader_configs(&json!([conf])).remove(0);
            instances.push((conf, webui.client().await));
            clients.push(webui);
        }
        let clock = Arc::new(ManualClock::new(now()));
        let deps = Deps {
            downloaders: Arc::new(TestDownloaders(instances)),
            sites: Arc::new(setup.sites),
            system_tags: Arc::new(|| "MOVIEPILOT, 站点/系统".to_owned()),
            clock: Arc::clone(&clock) as _,
            delay: Duration::from_millis(1),
        };
        let store = PluginStore::new(pool.clone());
        store.enable_host(ID).await.expect("安装");
        for (id, config) in setup
            .others
            .iter()
            .map(|(id, config)| (id.as_str(), config))
            .chain([(ID, &setup.config)])
        {
            if let Value::Object(config) = config {
                store.save_config(id, id, config).await.expect("配置");
            }
        }
        let bus = EventBus::new();
        bus.start();
        let host = TestHost::new(1);
        let runtime = PluginRuntime::new(RuntimeParts {
            registrations: vec![registration(deps)],
            store,
            bus: bus.clone(),
            host: Arc::clone(&host) as _,
            log: None,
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
        runtime.start().await;
        Self {
            root,
            runtime,
            bus,
            scheduler,
            host,
            clock,
            clients,
            log,
            captured,
            _guard: guard,
            _db: db,
        }
    }

    pub fn client(&self, name: &str) -> &WebUi {
        let found = self.clients.iter().find(|client| client.name() == name);
        found.expect("下载器")
    }

    pub fn qb(&self) -> std::sync::MutexGuard<'_, Qb> {
        self.clients[0].qb()
    }

    /// 取走目前为止的修改请求。
    pub fn writes(&self) -> Vec<Value> {
        std::mem::take(&mut *self.log.lock().expect("锁"))
    }

    /// 取走删除请求：任务编号与是否删数据。
    pub fn deleted(&self) -> Vec<(u64, bool)> {
        let deleted = self
            .writes()
            .into_iter()
            .filter(|write| write["path"] == "delete");
        deleted
            .map(|write| {
                let hash = write["hashes"].as_str().expect("哈希");
                (
                    u64::from_str_radix(hash, 16).expect("编号"),
                    write["files"] == true,
                )
            })
            .collect()
    }

    pub fn messages(&self) -> Vec<Value> {
        std::mem::take(&mut *self.host.messages.lock().expect("锁"))
    }

    pub fn alerts(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.host.alerts.lock().expect("锁"))
    }

    pub fn logs(&self) -> Vec<String> {
        self.captured.0.lock().expect("锁").clone()
    }

    pub fn logged(&self, parts: &[&str]) -> bool {
        self.logs()
            .iter()
            .any(|line| parts.iter().all(|part| line.contains(part)))
    }

    fn count(&self, text: &str) -> usize {
        self.logs()
            .iter()
            .filter(|line| line.contains(text))
            .count()
    }

    async fn wait_for(&self, text: &str, count: usize) {
        let reached = tokio::time::timeout(LIMIT, async {
            while self.count(text) < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        assert!(
            reached.await.is_ok(),
            "没有等到日志：{text}\n{:#?}",
            self.logs()
        );
    }

    /// 等“立即运行一次”结束。
    pub async fn once(&self) {
        self.wait_for("立即运行一次完成", 1).await;
    }

    /// 执行定时服务并等它结束。
    pub async fn round(&self) {
        let job = format!("{ID}_{SERVICE}");
        self.scheduler.start(&job, None).await;
        let ended = tokio::time::timeout(LIMIT, async {
            let running = |job: &ScheduleInfo| job.status.as_deref() == Some("正在运行");
            while self.scheduler.list().iter().any(running) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        assert!(ended.await.is_ok(), "定时服务没有结束");
    }

    pub fn wait(&self, minutes: i64) {
        self.clock.advance(SignedDuration::from_mins(minutes));
    }

    /// 发出事件并等它的处理函数返回；`{root}` 换成临时目录。
    pub async fn send(&self, kind: EventType, data: &Value) {
        let data = rooted(data, self.root.text());
        let sent = self.bus.send_event_strict(kind, Some(data), None, None);
        sent.await.expect("事件");
    }

    /// 发出删除事件并等它处理完。
    pub async fn deletion(&self, kind: EventType, data: &Value) {
        let done = self.count("删除事件处理完成");
        self.send(kind, data).await;
        self.wait_for("删除事件处理完成", done + 1).await;
    }

    /// 源文件删除事件。
    pub async fn source(&self, path: &str) {
        let data = json!({"src": format!("{{root}}/{path}"), "hash": hash(999)});
        self.deletion(EventType::DownloadFileDeleted, &data).await;
    }

    pub async fn configure(&self, config: Value) {
        let Value::Object(config) = config else {
            panic!("配置应为对象");
        };
        self.runtime
            .update_config(ID, config)
            .await
            .expect("保存配置");
    }

    pub async fn config(&self) -> Map<String, Value> {
        self.runtime.store().config(ID).await.expect("配置")
    }

    pub async fn finish(self) {
        self.scheduler.stop().await;
        self.runtime.stop().await;
        self.bus.stop().await;
    }
}

/// 测试里的当前时刻；任务的添加时间都在这之前很久。
pub fn now() -> Timestamp {
    Timestamp::from_second(1_800_000_000).expect("时刻")
}

pub fn rooted(value: &Value, root: &str) -> Value {
    serde_json::from_str(&value.to_string().replace("{root}", root)).expect("JSON")
}

/// 一个已经打好标签、正在做种的公共任务，数据在 `{root}/tv`。
pub fn torrent(index: u64, name: &str) -> Value {
    json!({
        "hash": hash(index), "name": name, "size": 1000 + index, "total_size": 1000 + index, "completed": 1000 + index,
        "added_on": 1_700_000_000 + index, "tags": "BT", "state": "stalledUP", "progress": 1, "availability": 1.0,
        "tracker": "", "magnet_uri": "", "save_path": "{root}/tv", "content_path": format!("{{root}}/tv/{name}"),
        "trackers": [{"url": "** [DHT] **", "status": 2}],
    })
}

/// 覆盖几个字段。
pub fn with(mut base: Value, more: &Value) -> Value {
    for (key, value) in more.as_object().expect("对象") {
        base[key] = value.clone();
    }
    base
}

/// 一个下载器只开自动删种的配置。
pub fn delete_only(more: &Value) -> Value {
    let base = json!({
        "enable": true, "enable_notify": true, "cron": "0/30 * * * *", "listen_download_event": true, "listen_source_file_event": true,
        "下载器一_enable": true, "下载器一_enable_delete": true,
    });
    with(base, more)
}
