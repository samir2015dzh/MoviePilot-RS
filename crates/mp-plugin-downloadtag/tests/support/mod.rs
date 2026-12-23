//! 测试装置：一次性数据库、插件运行时、模拟下载器，以及站点与识别的替身。

#![allow(dead_code)]

#[path = "../../../mp-db/tests/support/mod.rs"]
pub mod database;
#[path = "../../../mp-plugin/tests/support/host.rs"]
pub mod host;
pub mod webui;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use database::TestDb;
use host::TestHost;
use jiff::tz::TimeZone;
use mp_downloader::qbittorrent::Qbittorrent;
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_plugin::runtime::{PluginRuntime, RuntimeParts};
use mp_plugin::{PluginStore, Service};
use mp_plugin_downloadtag::host::{Downloaders, HostResult, HostSettings, Media, Sites, Titles};
use mp_plugin_downloadtag::{Deps, registration};
use mp_runtime::clock::SystemClock;
use mp_runtime::event::{BoxFuture, EventBus, EventType};
use mp_runtime::progress::ProgressStore;
use mp_runtime::scheduler::{ScheduleInfo, Scheduler, SchedulerConfig};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use webui::{Log, Qb, WebUi};

pub const ID: &str = "DownloadSiteTag";
/// 足够让正常情况完成、又不会把卡死拖得太久的上限。
pub const LIMIT: Duration = Duration::from_mins(1);

/// 站点资源的替身；`broken` 表示读取失败。
#[derive(Default)]
pub struct TestSites {
    pub sites: Vec<(String, String)>,
    pub broken: bool,
    /// 按域名查询的次数。
    pub lookups: Mutex<Vec<String>>,
}

impl Sites for TestSites {
    fn names(&self) -> BoxFuture<'_, HostResult<Vec<String>>> {
        Box::pin(async {
            if self.broken {
                return Err("合成的站点故障".to_owned());
            }
            Ok(self.sites.iter().map(|(_, name)| name.clone()).collect())
        })
    }

    fn name_of<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, HostResult<Option<String>>> {
        self.lookups.lock().expect("锁").push(domain.to_owned());
        let found = self.sites.iter().find(|(known, _)| known == domain);
        Box::pin(async move { Ok(found.map(|(_, name)| name.clone())) })
    }
}

/// 识别与 TMDB 的替身，取值与契约里的 `media` 同形；`"error"` 表示暂时出错。
pub struct TestMedia {
    pub answers: Mutex<Value>,
    pub calls: Mutex<Vec<Value>>,
}

impl TestMedia {
    pub fn new(answers: Value) -> Self {
        Self {
            answers: Mutex::new(answers),
            calls: Mutex::default(),
        }
    }
}

fn kind(kind: MediaType) -> &'static str {
    match kind {
        MediaType::Movie => "MediaType.MOVIE",
        MediaType::Tv => "MediaType.TV",
        MediaType::Collection => "MediaType.COLLECTION",
        MediaType::Unknown => "MediaType.UNKNOWN",
    }
}

impl Media for TestMedia {
    fn parse_options(&self) -> Arc<ParseOptions> {
        Arc::default()
    }

    fn recognize<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
    ) -> BoxFuture<'a, HostResult<Option<Titles>>> {
        let call = json!({"recognize": [meta.name(), meta.year, kind(meta.media_type)]});
        self.calls.lock().expect("锁").push(call);
        let answer = self.answers.lock().expect("锁")["recognize"][meta.name()].clone();
        Box::pin(async move {
            if answer == "error" {
                return Err("合成的识别故障".to_owned());
            }
            let names = answer["names"].as_array().into_iter().flatten();
            Ok(answer["title"].as_str().map(|title| Titles {
                title: title.to_owned(),
                names: names
                    .filter_map(|name| name.as_str().map(str::to_owned))
                    .collect(),
            }))
        })
    }

    fn tv_genres<'a>(&'a self, tmdb_id: &'a str) -> BoxFuture<'a, HostResult<Option<Vec<i64>>>> {
        let call = json!({"genres": [tmdb_id, "MediaType.TV"]});
        self.calls.lock().expect("锁").push(call);
        let answer = self.answers.lock().expect("锁")["genres"][tmdb_id].clone();
        Box::pin(async move {
            if answer == "error" {
                return Err("合成的查询故障".to_owned());
            }
            Ok(answer
                .as_array()
                .map(|genres| genres.iter().filter_map(Value::as_i64).collect()))
        })
    }
}

struct TestDownloaders(Vec<(String, Arc<Qbittorrent>)>);

impl Downloaders for TestDownloaders {
    fn names(&self) -> Vec<String> {
        self.0.iter().map(|(name, _)| name.clone()).collect()
    }

    fn instances(&self) -> Vec<(String, Arc<Qbittorrent>)> {
        self.0.clone()
    }
}

/// 场景的材料。
#[derive(Default)]
pub struct Setup {
    /// 下载器名称、状态与是否连得上。
    pub clients: Vec<(String, Qb, bool)>,
    pub sites: TestSites,
    pub media: Value,
    pub history: Vec<Value>,
    pub config: Value,
    pub data: Value,
}

/// 加载好的插件与它的外围。
pub struct Harness {
    pub runtime: PluginRuntime,
    pub bus: EventBus,
    pub scheduler: Scheduler,
    pub pool: PgPool,
    pub clients: Vec<WebUi>,
    pub sites: Arc<TestSites>,
    pub media: Arc<TestMedia>,
    pub log: Log,
    _db: TestDb,
}

pub async fn insert_history(pool: &PgPool, record: &Value) {
    let text = |key: &str| record[key].as_str();
    sqlx::query(
        "INSERT INTO downloadhistory (path, type, title, torrent_site, media_source, media_id, download_hash, date) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(text("path").unwrap_or("/downloads"))
    .bind(text("type").unwrap_or("电影"))
    .bind(text("title"))
    .bind(text("torrent_site"))
    .bind(text("media_source"))
    .bind(text("media_id"))
    .bind(text("download_hash"))
    .bind(text("date").unwrap_or("2026-01-01 00:00:00"))
    .execute(pool)
    .await
    .expect("下载历史");
}

impl Harness {
    /// 建库、写入材料并加载插件。
    pub async fn new(label: &str, setup: Setup) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.expect("建表");
        for record in &setup.history {
            insert_history(&pool, record).await;
        }
        let log = Log::default();
        let (mut clients, mut instances) = (Vec::new(), Vec::new());
        for (name, qb, connected) in setup.clients {
            let webui = WebUi::start(&name, qb, &log).await;
            if !connected {
                webui.stop();
            }
            instances.push((name, webui.client().await));
            clients.push(webui);
        }
        let sites = Arc::new(setup.sites);
        let media = Arc::new(TestMedia::new(setup.media));
        let deps = Deps {
            pool: pool.clone(),
            downloaders: Arc::new(TestDownloaders(instances)),
            sites: Arc::clone(&sites) as _,
            media: Arc::clone(&media) as _,
            settings: Arc::new(|| HostSettings {
                anime_genres: vec![16],
                torrent_tag: "MOVIEPILOT, 系统".to_owned(),
            }),
        };
        let store = PluginStore::new(pool.clone());
        store.enable_host(ID).await.expect("安装");
        if let Value::Object(config) = &setup.config {
            store.save_config(ID, ID, config).await.expect("配置");
        }
        for (key, value) in setup.data.as_object().into_iter().flatten() {
            store.save_data(ID, key, value).await.expect("数据");
        }
        let bus = EventBus::new();
        bus.start();
        let runtime = PluginRuntime::new(RuntimeParts {
            registrations: vec![registration(deps)],
            store,
            bus: bus.clone(),
            host: TestHost::new(1),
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
            runtime,
            bus,
            scheduler,
            pool,
            clients,
            sites,
            media,
            log,
            _db: db,
        }
    }

    pub fn client(&self, name: &str) -> &WebUi {
        let found = self.clients.iter().find(|client| client.name() == name);
        found.expect("下载器")
    }

    /// 取走目前为止的请求。
    pub fn requests(&self) -> Vec<Value> {
        std::mem::take(&mut *self.log.lock().expect("锁"))
    }

    /// 执行一个定时服务并等它结束。
    pub async fn run(&self, service: &str) {
        let job = format!("{ID}_{service}");
        self.scheduler.start(&job, None).await;
        self.settled().await;
    }

    /// 等正在执行的定时服务都结束。
    pub async fn settled(&self) {
        let ended = tokio::time::timeout(LIMIT, async {
            let running = |job: &ScheduleInfo| job.status.as_deref() == Some("正在运行");
            while self.scheduler.list().iter().any(running) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        assert!(ended.await.is_ok(), "定时服务没有结束");
    }

    pub async fn added(&self, data: Value) {
        let sent = self
            .bus
            .send_event_strict(EventType::DownloadAdded, Some(data), None, None);
        sent.await.expect("事件");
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

    pub async fn data(&self) -> Value {
        let data = self.runtime.store().all_data(ID).await.expect("数据");
        Value::Object(data.into_iter().collect())
    }

    /// 等到至少有 `count` 个请求。
    pub async fn wait_requests(&self, count: usize) {
        let reached = tokio::time::timeout(LIMIT, async {
            while self.log.lock().expect("锁").len() < count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        assert!(reached.await.is_ok(), "没有等到 {count} 个请求");
    }

    pub async fn finish(self) {
        self.scheduler.stop().await;
        self.runtime.stop().await;
        self.bus.stop().await;
    }
}

/// 定时服务的可比较形式。
pub fn describe(service: &Service) -> Value {
    json!({"id": service.id, "name": service.name, "trigger": service.trigger.to_string()})
}
