//! 用真实的插件运行时、事件总线、定时服务、数据库与配置写入通道运行两件插件；远程文件由本机的替身代理应答。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{Response, header};
use jiff::tz::TimeZone;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, Settings};
use mp_plugin::runtime::{PluginRuntime, RuntimeParts};
use mp_plugin::{PluginError, PluginResult, PluginStore};
use mp_plugin_identifiers::{Edit, IdentifierHost, Network, registrations};
use mp_runtime::clock::ManualClock;
use mp_runtime::event::{BoxFuture, EventBus, EventType};
use mp_runtime::progress::ProgressStore;
use mp_runtime::scheduler::{Scheduler, SchedulerConfig};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::database::TestDb;
use crate::host::TestHost;

pub const REMOTE: &str = "RemoteIdentifiers";
pub const USYNC: &str = "USyncIdentifiers";
pub const TOKEN: &str = "contract-github-token-0000";
/// 足够让正常情况完成、又不会把卡死拖得太久的上限。
pub const LIMIT: Duration = Duration::from_mins(1);

/// 替身代理的一次应答。
#[derive(Clone)]
pub enum File {
    Text(u16, String),
    /// 一直不应答。
    Stuck,
}

/// 按完整地址应答的替身代理，记下每个请求。
#[derive(Clone, Default)]
pub struct Web {
    pub files: Arc<Mutex<HashMap<String, File>>>,
    pub requests: Arc<Mutex<Vec<Value>>>,
}

impl Web {
    async fn serve(&self) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let web = self.clone();
        let app = axum::Router::new().fallback(move |request| {
            let web = web.clone();
            async move { web.answer(request).await }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    async fn answer(self, request: Request) -> Response<Body> {
        let (request, _) = request.into_parts();
        let url = request.uri.to_string();
        let sent = request.headers.get(header::AUTHORIZATION);
        self.requests.lock().unwrap().push(json!({
            "method": request.method.as_str(),
            "url": url,
            "authorization": sent.map(|value| value.to_str().unwrap()),
        }));
        let file = self.files.lock().unwrap().get(&url).cloned();
        let (status, body) = match file {
            Some(File::Text(status, text)) => (status, Body::from(text)),
            Some(File::Stuck) => std::future::pending().await,
            None => (404, Body::from("没有准备这个地址")),
        };
        Response::builder().status(status).body(body).unwrap()
    }

    pub fn put(&self, url: &str, status: u16, body: &str) {
        let file = File::Text(status, body.to_owned());
        self.files.lock().unwrap().insert(url.to_owned(), file);
    }

    pub fn take(&self) -> Vec<Value> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

/// 宿主：配置经 `AppState` 改写，与正式装配相同；网络走替身代理。
struct Words {
    state: AppState,
    network: Network,
}

impl IdentifierHost for Words {
    fn edit(&self, edit: Edit) -> BoxFuture<'_, PluginResult<()>> {
        Box::pin(async move {
            let done = self
                .state
                .edit_system_config("CustomIdentifiers", |db, current| {
                    Box::pin(async move { edit(db, current).await.map_err(|error| error.0) })
                });
            done.await.map_err(PluginError)
        })
    }

    fn network(&self) -> Network {
        self.network.clone()
    }
}

pub struct World {
    pub runtime: PluginRuntime,
    pub scheduler: Scheduler,
    pub bus: EventBus,
    pub state: AppState,
    pub pool: PgPool,
    pub web: Web,
    pub host: Arc<TestHost>,
    config_dir: std::path::PathBuf,
    _db: TestDb,
}

impl World {
    pub async fn new(label: &str) -> Self {
        let retry = Duration::from_millis(10);
        Self::with(label, Duration::from_secs(15), retry).await
    }

    pub async fn with(label: &str, timeout: Duration, retry_delay: Duration) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let name = format!("mp-identifiers-{label}-{}", std::process::id());
        let config_dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&config_dir).unwrap();
        let directory = config_dir.display().to_string();
        let env = ["CONFIG_DIR", "MOVIEPILOT_SECRETS_DIR", "HOME"];
        let env = Environment::new(env.map(|key| (key.to_owned(), directory.clone())));
        let settings = Settings::load_with(env, Vec::new()).unwrap();
        let service = AuthService::new(pool.clone(), Arc::new(RwLock::new(settings)));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::new(service));
        let bus = EventBus::new();
        bus.start();
        state.set_event_bus(bus.clone());

        let web = Web::default();
        let network = Network {
            proxy: Some(web.serve().await),
            github_headers: vec![("Authorization".into(), format!("Bearer {TOKEN}"))],
            timeout,
            retry_delay,
        };
        let words: Arc<dyn IdentifierHost> = Arc::new(Words {
            state: state.clone(),
            network,
        });
        let host = TestHost::new(2);
        let runtime = PluginRuntime::new(RuntimeParts {
            registrations: registrations(&words),
            store: PluginStore::new(pool.clone()),
            bus: bus.clone(),
            host: Arc::clone(&host) as _,
            log: None,
        });
        // 固定的时钟：定时任务只在步骤里手动执行。
        let clock = ManualClock::new("2026-01-05T03:01:00Z".parse().unwrap());
        let config = SchedulerConfig {
            timezone: TimeZone::get("Asia/Shanghai").unwrap(),
            workers: 4,
            dev: false,
            default_job_timeout: 0,
        };
        let scheduler = Scheduler::new(config, Arc::new(clock), ProgressStore::default());
        runtime.attach(&scheduler);
        scheduler.init().await.unwrap();
        Self {
            runtime,
            scheduler,
            bus,
            state,
            pool,
            web,
            host,
            config_dir,
            _db: db,
        }
    }

    async fn execute(&self, sql: &'static str) {
        sqlx::raw_sql(sql).execute(&self.pool).await.unwrap();
    }

    /// 清空上一个场景，按给出的初始内容写好，重新加载插件。
    pub async fn seed(&self, scene: &Value) {
        self.execute("DELETE FROM plugindata; DELETE FROM plugininstance; DELETE FROM subscribe; DELETE FROM systemconfig")
            .await;
        if !scene["words"].is_null() {
            self.set_words(&scene["words"]).await;
        }
        let id = scene["plugin"].as_str().unwrap();
        self.install(id, id, &scene["config"]).await;
        for (key, value) in scene["data"].as_object().into_iter().flatten() {
            let store = self.runtime.store();
            store.save_data(id, key, value).await.unwrap();
        }
        for item in scene["subscriptions"].as_array().into_iter().flatten() {
            self.subscribe(item["id"].as_i64().unwrap(), item["custom_words"].as_str())
                .await;
        }
        self.runtime.reload(id).await.unwrap();
    }

    pub async fn install(&self, source: &str, id: &str, config: &Value) {
        let store = self.runtime.store();
        store.enable_host(source).await.unwrap();
        let config = config.as_object().unwrap();
        store.save_config(id, source, config).await.unwrap();
        if id != source {
            store.enable(id).await.unwrap();
        }
    }

    /// 直接改库里的识别词，相当于所有者另外保存了一次。
    pub async fn set_words(&self, words: &Value) {
        sqlx::query(
            "INSERT INTO systemconfig (key, value) VALUES ('CustomIdentifiers', $1) \
             ON CONFLICT (key) DO UPDATE SET value = $1",
        )
        .bind(words)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    pub async fn words(&self) -> Value {
        let sql = "SELECT value::jsonb FROM systemconfig WHERE key = 'CustomIdentifiers'";
        let row: Option<Value> = sqlx::query_scalar(sql)
            .fetch_optional(&self.pool)
            .await
            .unwrap();
        row.unwrap_or_default()
    }

    pub async fn data(&self, id: &str) -> Map<String, Value> {
        let data = self.runtime.store().all_data(id).await.unwrap();
        data.into_iter().collect()
    }

    pub async fn subscribe(&self, id: i64, words: Option<&str>) {
        sqlx::query(
            "INSERT INTO subscribe (id, name, state, custom_words) VALUES ($1, '订阅', 'R', $2) \
             ON CONFLICT (id) DO UPDATE SET custom_words = $2",
        )
        .bind(i32::try_from(id).unwrap())
        .bind(words)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    pub async fn unsubscribe(&self, id: i64) {
        sqlx::query("DELETE FROM subscribe WHERE id = $1")
            .bind(i32::try_from(id).unwrap())
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// 发一个订阅事件，返回处理器是否成功。
    pub async fn event(&self, name: &str, id: i64, words: Option<&str>) -> bool {
        let event = match name {
            "SubscribeAdded" => EventType::SubscribeAdded,
            "SubscribeModified" => EventType::SubscribeModified,
            "SubscribeDeleted" => EventType::SubscribeDeleted,
            "SubscribeComplete" => EventType::SubscribeComplete,
            name => panic!("没有准备事件 {name}"),
        };
        let mut data = json!({"subscribe_id": id});
        if name != "SubscribeAdded" {
            data["subscribe_info"] = json!({"id": id, "custom_words": words});
        }
        let sent = self.bus.send_event_strict(event, Some(data), None, None);
        sent.await.is_ok()
    }

    /// 执行共享识别词的定时任务，等它结束，返回是否成功；停用取消的算失败。
    pub async fn sync(&self, instance: &str) -> bool {
        let job = format!("{instance}_RemoteIdentifiers");
        let until = Instant::now() + LIMIT;
        while !self.scheduler.start(&job, None).await {
            assert!(Instant::now() < until, "没有任务 {job}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        loop {
            match self.scheduler.get_progress(&job).unwrap().status.as_deref() {
                Some("running" | "waiting") | None => {}
                status => return status == Some("success"),
            }
            assert!(Instant::now() < until, "{job} 没有结束");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub async fn finish(self) {
        self.scheduler.stop().await;
        self.runtime.stop().await;
        self.bus.stop().await;
        let _ = std::fs::remove_dir_all(&self.config_dir);
    }
}
