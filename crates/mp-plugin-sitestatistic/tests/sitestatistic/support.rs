//! 用真实的插件运行时、事件总线、数据库与接口路由运行插件；站点刷新是替身，当前时刻由用例给出。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt as _;
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, Settings};
use mp_plugin::runtime::{PluginRuntime, RuntimeParts};
use mp_plugin::{PluginError, PluginResult, PluginStore};
use mp_plugin_sitestatistic::{Refreshed, SiteHost, registration};
use mp_runtime::event::{BoxFuture, EventBus, EventType};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::database::TestDb;
use crate::host::TestHost;

pub const ID: &str = "SiteStatistic";
/// 足够让正常情况完成、又不会把卡死拖得太久的上限。
pub const LIMIT: Duration = Duration::from_mins(1);
/// 各站点的 Cookie，任何对外内容里都不应出现。
pub const COOKIE: &str = "site-cookie-000000";
const PASSWORD: &str = "Passw0rd!";

pub fn contract() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/site_statistic/scenarios.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 站点刷新的替身。
#[derive(Default)]
pub struct Sites {
    now: Mutex<Timestamp>,
    /// 按域名给出刷新的结果，空值是没有取到数据。
    pub refreshable: Mutex<Map<String, Value>>,
    /// 单个站点刷新时出的错。
    pub error: Mutex<Option<String>>,
    pub refreshed: AtomicUsize,
    /// 全部刷新一直不结束。
    pub stuck: AtomicBool,
    /// 正在执行的全部刷新。
    pub running: Arc<AtomicUsize>,
}

/// 离开作用域时减一。
struct Leave(Arc<AtomicUsize>);

impl Drop for Leave {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl SiteHost for Sites {
    fn now(&self) -> Timestamp {
        *self.now.lock().unwrap()
    }

    fn refresh_all(&self) -> BoxFuture<'_, bool> {
        Box::pin(async {
            self.running.fetch_add(1, Ordering::SeqCst);
            let _leave = Leave(Arc::clone(&self.running));
            self.refreshed.fetch_add(1, Ordering::SeqCst);
            if self.stuck.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            true
        })
    }

    fn refresh<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, PluginResult<Refreshed>> {
        Box::pin(async move {
            if let Some(error) = self.error.lock().unwrap().clone() {
                return Err(PluginError(error));
            }
            Ok(match self.refreshable.lock().unwrap().get(domain) {
                None => Refreshed::Unknown,
                Some(Value::Object(data)) if !data["userid"].is_null() => {
                    Refreshed::Done(data.clone())
                }
                Some(data) => {
                    Refreshed::Failed(data["err_msg"].as_str().unwrap_or_default().to_owned())
                }
            })
        })
    }
}

pub struct World {
    pub runtime: PluginRuntime,
    pub bus: EventBus,
    pub pool: PgPool,
    pub sites: Arc<Sites>,
    pub host: Arc<TestHost>,
    app: Router,
    token: String,
    config_dir: std::path::PathBuf,
    _db: TestDb,
}

impl World {
    /// `token` 是接口密钥。
    pub async fn new(label: &str, token: &str) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let name = format!("mp-sitestatistic-{label}-{}", std::process::id());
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
        let sites = Arc::new(Sites::default());
        let host = TestHost::new(2);
        let runtime = PluginRuntime::new(RuntimeParts {
            registrations: vec![registration(pool.clone(), Arc::clone(&sites) as _)],
            store: PluginStore::new(pool.clone()),
            bus: bus.clone(),
            host: Arc::clone(&host) as _,
            log: None,
        });
        state.set_plugins(runtime.clone());
        let world = Self {
            app: mp_api::router(state),
            runtime,
            bus,
            pool,
            sites,
            host,
            token: token.to_owned(),
            config_dir,
            _db: db,
        };
        let body = json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": token});
        let request = Request::post("/api/v1/login/initialization")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        assert_eq!(world.send(request).await.0, 200);
        world
    }

    async fn send(&self, request: Request<Body>) -> (u16, Value) {
        let reply = self.app.clone().oneshot(request).await.unwrap();
        let (parts, body) = reply.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap();
        (parts.status.as_u16(), body)
    }

    /// 清空上一个场景，按给出的初始内容写好，重新加载插件。
    pub async fn seed(&self, scene: &Value) {
        sqlx::raw_sql("DELETE FROM plugindata; DELETE FROM plugininstance; DELETE FROM site")
            .execute(&self.pool)
            .await
            .unwrap();
        for (number, site) in (1..).zip(scene["sites"].as_array().unwrap()) {
            let domain = site["domain"].as_str().unwrap();
            sqlx::query(
                "INSERT INTO site (id, name, domain, url, cookie, is_active) \
                 OVERRIDING SYSTEM VALUE VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(number)
            .bind(site["name"].as_str())
            .bind(domain)
            .bind(format!("https://{domain}/"))
            .bind(COOKIE)
            .bind(site["active"].as_bool())
            .execute(&self.pool)
            .await
            .unwrap();
        }
        self.set_rows(&scene["rows"]).await;
        self.set_now(scene["now"].as_str().unwrap());
        let store = self.runtime.store();
        store.enable_host(ID).await.unwrap();
        let config = scene["config"].as_object().unwrap();
        store.save_config(ID, ID, config).await.unwrap();
        for (key, value) in scene["data"].as_object().unwrap() {
            store.save_data(ID, key, value).await.unwrap();
        }
        let refreshable = scene["refreshable"].as_object().unwrap().clone();
        *self.sites.refreshable.lock().unwrap() = refreshable;
        self.sites.refreshed.store(0, Ordering::SeqCst);
        self.host.messages.lock().unwrap().clear();
        self.runtime.reload(ID).await.unwrap();
    }

    /// 换掉全部读数。
    pub async fn set_rows(&self, rows: &Value) {
        sqlx::raw_sql("DELETE FROM siteuserdata")
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO siteuserdata (domain, name, username, userid, user_level, bonus, upload, \
             download, ratio, seeding, seeding_size, err_msg, updated_day, updated_time) \
             SELECT domain, name, username, userid, user_level, bonus, upload, download, ratio, \
             seeding, seeding_size, err_msg, updated_day, updated_time \
             FROM jsonb_array_elements($1) WITH ORDINALITY AS item(value, number), \
             jsonb_populate_record(NULL::siteuserdata, value) ORDER BY number",
        )
        .bind(rows)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// 设定当前时刻，给出的是程序时区的钟面时间。
    pub fn set_now(&self, now: &str) {
        let zone = TimeZone::get("Asia/Shanghai").unwrap();
        let now: DateTime = now.parse().unwrap();
        *self.sites.now.lock().unwrap() = now.to_zoned_datetime(zone).unwrap().timestamp();
    }

    /// 保存配置并重新加载。
    pub async fn configure(&self, config: &Value) {
        let config = config.as_object().unwrap().clone();
        self.runtime.update_config(ID, config).await.unwrap();
    }

    /// 发一个站点刷新事件，返回处理器是否成功。
    pub async fn event(&self, site_id: &Value) -> bool {
        let data = Some(json!({"site_id": site_id}));
        let sent = self
            .bus
            .send_event_strict(EventType::SiteRefreshed, data, None, None);
        sent.await.is_ok()
    }

    /// 刷新单个站点的接口；`user` 同导出脚本。
    pub async fn refresh(&self, user: &str, query: &Value) -> (u16, Value) {
        let mut pairs = form_urlencoded::Serializer::new(String::new());
        for (name, value) in query.as_object().unwrap() {
            pairs.append_pair(name, value.as_str().unwrap());
        }
        match user {
            "query" | "both" => drop(pairs.append_pair("apikey", &self.token)),
            "wrong" => drop(pairs.append_pair("apikey", "contract-wrong-0000")),
            _ => {}
        }
        let uri = format!("/api/v1/plugin/{ID}/refresh_by_domain?{}", pairs.finish());
        let mut request = Request::get(uri);
        if matches!(user, "header" | "both") {
            request = request.header("x-api-key", &self.token);
        }
        self.send(request.body(Body::empty()).unwrap()).await
    }

    pub async fn page(&self) -> Value {
        self.runtime.page(ID).await.unwrap()["page"].take()
    }

    pub async fn dashboard(&self) -> Value {
        let mut shown = self.runtime.dashboard(ID, "").await.unwrap();
        json!({"cols": shown["cols"].take(), "attrs": shown["attrs"].take(), "elements": shown["elements"].take()})
    }

    pub async fn data(&self) -> Map<String, Value> {
        let data = self.runtime.store().all_data(ID).await.unwrap();
        data.into_iter().collect()
    }

    pub fn take_messages(&self) -> Vec<Value> {
        std::mem::take(&mut *self.host.messages.lock().unwrap())
    }

    /// 等到条件成立。
    pub async fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let until = Instant::now() + LIMIT;
        while !done(self) {
            assert!(Instant::now() < until, "等待超时：{what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub async fn finish(self) {
        self.runtime.stop().await;
        self.bus.stop().await;
        let _ = std::fs::remove_dir_all(&self.config_dir);
    }
}
