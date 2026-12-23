//! 用真实的插件运行时、事件总线、定时服务、数据库与接口路由运行两个插件；站点按脚本应答并记下请求，时刻与随机数由用例给出。

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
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
use mp_http::DetectMode;
use mp_message::Message;
use mp_plugin::runtime::{PluginRuntime, RuntimeParts};
use mp_plugin::{Host, PluginError, PluginResult, PluginStore};
use mp_plugin_signin::{SigninHost, registrations};
use mp_resource::service::SitesApi;
use mp_runtime::clock::SystemClock;
use mp_runtime::event::{BoxFuture, EventBus, EventHandler, EventType};
use mp_runtime::progress::ProgressStore;
use mp_runtime::scheduler::{Scheduler, SchedulerConfig};
use mp_site::SiteRecord;
use mp_site::throttle::RequestRateLimiter;
use mp_site_access::connection::RenderRequest;
use mp_site_access::{
    AccessDeps, AccessSettings, AdapterRegistry, AdapterSearch, HttpError, SearchArguments,
    SearchFailure, SiteAccess, SiteAdapter, SiteBody, SiteBrowser, SiteHttp, SiteRequest,
    SiteResponse,
};
use mp_sitebridge::BridgeError;
use mp_sitebridge::browser::BrowserCredentials;
use mp_torrent::helper::TokioSleeper;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::database::TestDb;

pub const SIGN: &str = "AutoSignIn";
pub const REFRESH: &str = "SiteRefresh";
/// 停手记录的数据键，原插件没有。
pub const GUARD: &str = "login_guard";
/// 足够让正常情况完成、又不会把卡死拖得太久的上限。
pub const LIMIT: Duration = Duration::from_mins(1);
pub const TOKEN: &str = "signin-api-token-000000";
const OCR: &str = "https://ocr.invalid";
const PASSWORD: &str = "Passw0rd!";

pub static CONTRACT: LazyLock<Value> = LazyLock::new(|| {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/signin/scenarios.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
});

/// 契约里的一个场景。
pub fn scene(group: &Value, name: &str) -> Value {
    let scenes = group.as_array().unwrap();
    let found = scenes.iter().find(|scene| scene["name"] == name);
    found.unwrap_or_else(|| panic!("没有场景 {name}")).clone()
}

/// 站点、浏览器、验证码识别、登录与时钟的替身。
#[derive(Default)]
pub struct Sites {
    pool: Mutex<Option<PgPool>>,
    now: Mutex<Timestamp>,
    random: AtomicUsize,
    sites: Mutex<Vec<Value>>,
    apis: Mutex<Value>,
    /// 方法与地址到依次给出的应答，最后一个一直沿用。
    web: Mutex<HashMap<String, VecDeque<Value>>>,
    captcha: Mutex<VecDeque<String>>,
    /// 依次给出的登录结果；`null` 是出错，没有准备时不应登录。
    pub replies: Mutex<VecDeque<Value>>,
    pub requests: Mutex<Vec<Value>>,
    pub logins: Mutex<Vec<Value>>,
    /// 没有准备应答的请求。
    pub missing: Mutex<Vec<String>>,
    /// 每个请求要多久才有应答。
    pub slow: Mutex<Duration>,
    /// 登录一直不结束。
    pub stuck: AtomicBool,
    pub active: AtomicUsize,
    /// 同时最多有几个请求。
    pub peak: AtomicUsize,
}

impl std::fmt::Debug for Sites {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sites")
    }
}

fn header(request: &SiteRequest, name: &str) -> Option<String> {
    let all = request.headers.iter().chain(&request.extra_headers);
    let mut found = all.filter(|(key, _)| key.eq_ignore_ascii_case(name));
    found.next().map(|(_, value)| value.clone())
}

impl Sites {
    fn next<T: Clone>(queue: &mut VecDeque<T>) -> Option<T> {
        if queue.len() > 1 {
            queue.pop_front()
        } else {
            queue.front().cloned()
        }
    }

    /// 取下一个应答；`null` 是没有应答。
    async fn fetch(&self, key: String) -> Option<Value> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let slow = *self.slow.lock().unwrap();
        tokio::time::sleep(slow).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        let mut web = self.web.lock().unwrap();
        let Some(reply) = web.get_mut(&key).and_then(Self::next) else {
            self.missing.lock().unwrap().push(key);
            return None;
        };
        Some(reply).filter(|reply| !reply.is_null())
    }

    pub fn set_web(&self, web: &Value) {
        let web = web.as_object().unwrap().iter().map(|(key, replies)| {
            let replies = match replies {
                Value::Array(replies) => replies.clone(),
                reply => vec![reply.clone()],
            };
            (key.clone(), VecDeque::from(replies))
        });
        *self.web.lock().unwrap() = web.collect();
    }

    /// 改资源包里的一个站点字段。
    pub fn set_site(&self, id: i64, key: &str, value: Value) {
        let mut sites = self.sites.lock().unwrap();
        let site = sites.iter_mut().find(|site| site["id"] == id).unwrap();
        site[key] = value;
    }

    pub fn take_requests(&self) -> Vec<Value> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }

    pub fn take_logins(&self) -> Vec<Value> {
        std::mem::take(&mut *self.logins.lock().unwrap())
    }

    fn sorted(&self) -> Vec<Value> {
        let mut sites = self.sites.lock().unwrap().clone();
        sites.sort_by_key(|site| site["pri"].as_i64());
        sites
    }
}

/// 识别服务的替身不记进请求；图片与识别合记成一次。
struct Http(Arc<Sites>);

impl SiteHttp for Http {
    fn send(&self, request: SiteRequest) -> BoxFuture<'_, Result<SiteResponse, HttpError>> {
        Box::pin(async move {
            assert!(!request.follow_redirects || request.url.starts_with(OCR));
            let ok = |content: Vec<u8>| SiteResponse {
                status: 200,
                text: String::from_utf8_lossy(&content).into_owned(),
                content,
                ..SiteResponse::default()
            };
            let cookie = request.cookie.clone().or(header(&request, "cookie"));
            if request.url.starts_with(OCR) {
                assert_eq!(cookie, None, "Cookie 不能给识别服务");
                let text = Sites::next(&mut self.0.captcha.lock().unwrap()).unwrap();
                return Ok(ok(json!({"result": text}).to_string().into_bytes()));
            }
            let image = request.url.contains("/image.php?");
            let method = match (image, request.post) {
                (true, _) => "CAPTCHA",
                (_, true) => "POST",
                _ => "GET",
            };
            let mut record = json!({
                "method": method,
                "url": request.url,
                "cookie": cookie,
                "ua": request.ua.clone().or(header(&request, "user-agent")),
                "referer": request.referer.clone().or(header(&request, "referer")),
                "timeout": request.timeout.filter(|_| !image),
            });
            if let SiteBody::Form(form) = &request.body {
                record["form"] = json!(form);
            }
            self.0.requests.lock().unwrap().push(record);
            if image {
                return Ok(ok(b"image".to_vec()));
            }
            let reply = self.0.fetch(format!("{method} {}", request.url)).await;
            let reply = reply.ok_or(HttpError::NoResponse)?;
            Ok(match reply.as_str() {
                Some(text) => ok(text.as_bytes().to_vec()),
                None => SiteResponse {
                    status: reply["status"].as_u64().unwrap().try_into().unwrap(),
                    headers: reply["location"]
                        .as_str()
                        .map(|to| ("location".to_owned(), to.to_owned()))
                        .into_iter()
                        .collect(),
                    ..ok(reply["text"].as_str().unwrap_or_default().into())
                },
            })
        })
    }
}

impl SiteBrowser for Http {
    fn render(&self, request: RenderRequest) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async move {
            self.0.requests.lock().unwrap().push(json!({
                "method": "RENDER", "url": request.url, "cookie": request.cookie, "ua": request.ua,
                "referer": null, "timeout": request.timeout,
            }));
            let reply = self.0.fetch(format!("RENDER {}", request.url)).await;
            match reply {
                Some(Value::Object(error)) => Err(error["error"].as_str().unwrap().to_owned()),
                reply => Ok(reply.and_then(|page| page.as_str().map(str::to_owned))),
            }
        })
    }
}

impl SitesApi for Sites {
    fn auth_level(&self) -> BoxFuture<'_, Result<i64, BridgeError>> {
        Box::pin(async { Ok(2) })
    }

    fn authsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(async { Ok(json!({})) })
    }

    fn indexsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(async { Ok(json!({})) })
    }

    fn indexer<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, Result<Value, BridgeError>> {
        let mut sites = self.sorted().into_iter();
        let site = sites.find(|site| site["domain"] == domain);
        Box::pin(async { Ok(site.unwrap_or_default()) })
    }

    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, BridgeError>> {
        let sites = self.sorted();
        Box::pin(async { Ok(sites) })
    }

    fn check<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(async { Ok((false, String::new())) })
    }

    fn check_user<'a>(
        &'a self,
        _: Option<&'a str>,
        _: Option<Value>,
    ) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(async { Ok((false, String::new())) })
    }
}

/// 专站连接检测的替身。
struct Api(Arc<Sites>);

impl SiteAdapter for Api {
    fn search_page_size(&self, _: Option<&str>) -> Option<i64> {
        None
    }

    fn search<'a>(
        &'a self,
        _: &'a SiteAccess,
        _: &'a Value,
        _: &'a SearchArguments,
    ) -> BoxFuture<'a, Result<AdapterSearch, SearchFailure>> {
        unreachable!("签到不搜索")
    }

    fn test_connection<'a>(
        &'a self,
        _: &'a SiteAccess,
        site: &'a Value,
    ) -> Option<BoxFuture<'a, Result<(bool, String), String>>> {
        let reply = self.0.apis.lock().unwrap()[site["id"].to_string()].clone();
        Some(Box::pin(async move {
            match &reply {
                Value::String(error) => Err(error.clone()),
                reply => {
                    let message = reply[1].as_str().unwrap().to_owned();
                    Ok((reply[0].as_bool().unwrap(), message))
                }
            }
        }))
    }
}

struct Signing(Arc<Sites>);

impl SigninHost for Signing {
    fn now(&self) -> Timestamp {
        *self.0.now.lock().unwrap()
    }

    fn pause(&self, _: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn random(&self, upper: usize) -> usize {
        self.0.random.load(Ordering::SeqCst) % upper
    }

    fn access(&self) -> Arc<SiteAccess> {
        let sites = &self.0;
        Arc::new(SiteAccess::new(AccessDeps {
            sites: Some(Arc::clone(sites) as _),
            pool: sites.pool.lock().unwrap().clone().unwrap(),
            http: Arc::new(Http(Arc::clone(sites))),
            browser: Arc::new(Http(Arc::clone(sites))),
            adapters: AdapterRegistry::empty()
                .with("ContractApi", Arc::new(Api(Arc::clone(sites)))),
            limiter: Arc::new(RequestRateLimiter::default()),
            tz: TimeZone::get("Asia/Shanghai").unwrap(),
            settings: Arc::new(|| AccessSettings {
                site_user_agent: None,
                user_agent: "contract-agent/1.0".to_owned(),
                normal_user_agent: "contract-agent/1.0".to_owned(),
                proxy: Some("http://proxy.invalid:1080".to_owned()),
                detect: DetectMode::Performance,
                site_message: false,
            }),
            sleeper: Arc::new(TokioSleeper),
        }))
    }

    fn ocr_host(&self) -> String {
        OCR.to_owned()
    }

    fn login(
        &self,
        site: SiteRecord,
        credentials: BrowserCredentials,
    ) -> BoxFuture<'_, PluginResult<bool>> {
        self.0.logins.lock().unwrap().push(json!({
            "site": site.id,
            "username": credentials.username,
            "password": credentials.password,
            "code": credentials.two_step_code.unwrap_or_default(),
        }));
        Box::pin(async {
            while self.0.stuck.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let reply = Sites::next(&mut self.0.replies.lock().unwrap());
            match reply.expect("不应登录") {
                Value::Bool(done) => Ok(done),
                _ => Err(PluginError::new("浏览器仿真功能不可用")),
            }
        })
    }
}

/// 记下通知的插件宿主。
#[derive(Default)]
struct Notices(Mutex<Vec<Value>>);

impl Host for Notices {
    fn auth_level(&self) -> i64 {
        2
    }

    fn timezone(&self) -> TimeZone {
        TimeZone::get("Asia/Shanghai").unwrap()
    }

    fn notify(&self, message: Message) -> BoxFuture<'_, ()> {
        self.0.lock().unwrap().push(json!({
            "mtype": message.mtype,
            "title": message.title,
            "text": message.text,
            "channel": message.channel,
            "userid": message.userid,
            "rich": message.rich_content,
        }));
        Box::pin(async {})
    }

    fn alert(&self, _: &str, _: &str) {}

    fn plugin_link(&self, id: &str) -> Option<String> {
        Some(format!("https://mp.example/#/plugins?id={id}"))
    }
}

pub struct World {
    pub runtime: PluginRuntime,
    pub bus: EventBus,
    pub pool: PgPool,
    pub sites: Arc<Sites>,
    /// 签到插件发出的自动更新事件。
    pub events: Arc<Mutex<Vec<Value>>>,
    notices: Arc<Notices>,
    scheduler: Scheduler,
    app: Router,
    config_dir: std::path::PathBuf,
    _db: TestDb,
}

impl World {
    pub async fn new(label: &str) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let name = format!("mp-signin-{label}-{}", std::process::id());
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
        *sites.pool.lock().unwrap() = Some(pool.clone());
        let notices = Arc::new(Notices::default());
        let host = Arc::new(Signing(Arc::clone(&sites)));
        let runtime = PluginRuntime::new(RuntimeParts {
            registrations: registrations(pool.clone(), host),
            store: PluginStore::new(pool.clone()),
            bus: bus.clone(),
            host: Arc::clone(&notices) as _,
            log: None,
        });
        let config = SchedulerConfig {
            timezone: TimeZone::get("Asia/Shanghai").unwrap(),
            workers: 4,
            dev: false,
            default_job_timeout: 0,
        };
        let scheduler = Scheduler::new(config, Arc::new(SystemClock), ProgressStore::default());
        runtime.attach(&scheduler);
        scheduler.init().await.unwrap();
        state.set_plugins(runtime.clone());
        let events = Arc::<Mutex<Vec<Value>>>::default();
        let seen = Arc::clone(&events);
        let listener = EventHandler::asynchronous("contract", move |event| {
            if event.event_data["action"] == "site_refresh" {
                let data = event.event_data.clone();
                seen.lock()
                    .unwrap()
                    .push(json!({"event": "plugin.action", "data": data}));
            }
            Box::pin(async { Ok(()) })
        });
        bus.add_listener(EventType::PluginAction, listener, None);
        let world = Self {
            app: mp_api::router(state),
            runtime,
            bus,
            pool,
            sites,
            events,
            notices,
            scheduler,
            config_dir,
            _db: db,
        };
        let body = json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": TOKEN});
        let reply = world.post("/api/v1/login/initialization", &body).await;
        assert_eq!(reply.0, 200);
        world
    }

    /// 发一个请求；`token` 是登录凭据。
    pub async fn send(&self, request: Request<Body>) -> (u16, Value) {
        let reply = self.app.clone().oneshot(request).await.unwrap();
        let (parts, body) = reply.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap();
        (parts.status.as_u16(), body)
    }

    pub async fn post(&self, path: &str, body: &Value) -> (u16, Value) {
        let request = Request::post(path).header("content-type", "application/json");
        self.send(request.body(Body::from(body.to_string())).unwrap())
            .await
    }

    /// 清空上一个场景，按给出的初始内容写好，重新加载插件。
    pub async fn seed(&self, scene: &Value) {
        for id in [SIGN, REFRESH] {
            self.runtime.set_enabled(id, false).await.ok();
        }
        sqlx::raw_sql(
            "DELETE FROM plugindata; DELETE FROM plugininstance; DELETE FROM site; \
             DELETE FROM sitestatistic; DELETE FROM systemconfig WHERE key = 'UserInstalledPlugins'",
        )
        .execute(&self.pool)
        .await
        .unwrap();
        self.set_sites(&scene["sites"]).await;
        self.set_now(scene["now"].as_str().unwrap());
        self.sites.set_web(&scene["web"]);
        let texts = |key: &str| scene[key].as_array().unwrap().iter();
        *self.sites.captcha.lock().unwrap() = texts("captcha")
            .map(|text| text.as_str().unwrap().to_owned())
            .collect();
        *self.sites.replies.lock().unwrap() = texts("logins").cloned().collect();
        *self.sites.apis.lock().unwrap() = scene["apis"].clone();
        let random = usize::try_from(scene["random"].as_u64().unwrap()).unwrap();
        self.sites.random.store(random, Ordering::SeqCst);
        let store = self.runtime.store();
        if let Value::Object(custom) = &scene["custom"] {
            store
                .save_config("CustomSites", "CustomSites", custom)
                .await
                .unwrap();
        }
        for (key, value) in scene["data"].as_object().unwrap() {
            store.save_data(SIGN, key, value).await.unwrap();
        }
        for id in installed(scene) {
            let config = if id == SIGN { "config" } else { "refresh" };
            store.enable_host(id).await.unwrap();
            let config = scene[config].as_object().unwrap();
            store.save_config(id, id, config).await.unwrap();
            self.runtime.reload(id).await.unwrap();
        }
        self.take_messages();
        self.sites.take_requests();
        self.sites.take_logins();
        self.sites.missing.lock().unwrap().clear();
        self.events.lock().unwrap().clear();
    }

    async fn set_sites(&self, sites: &Value) {
        *self.sites.sites.lock().unwrap() = sites.as_array().unwrap().clone();
        sqlx::query(
            "INSERT INTO site (id, name, domain, url, pri, cookie, ua, apikey, proxy, render, timeout, \
             is_active, public) OVERRIDING SYSTEM VALUE \
             SELECT id, name, domain, url, pri, cookie, ua, apikey, proxy, render, timeout, is_active, public \
             FROM jsonb_populate_recordset(NULL::site, $1)",
        )
        .bind(sites)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// 改站点表里的 Cookie，资源包不变。
    pub async fn set_cookie(&self, id: i64, cookie: &str) {
        sqlx::query("UPDATE site SET cookie = $1 WHERE id = $2")
            .bind(cookie)
            .bind(id)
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
    pub async fn configure(&self, id: &str, config: &Value) {
        let config = config.as_object().unwrap().clone();
        self.runtime.update_config(id, config).await.unwrap();
    }

    /// 发一个事件，等处理完；返回处理器是否成功。
    pub async fn event(&self, event: EventType, data: &Value) -> bool {
        let sent = self
            .bus
            .send_event_strict(event, Some(data.clone()), None, None);
        sent.await.is_ok()
    }

    /// 触发站点自动更新。
    pub async fn refresh(&self, site: i64) {
        let data = json!({"action": "site_refresh", "site_id": site});
        assert!(self.event(EventType::PluginAction, &data).await);
        self.settle().await;
    }

    /// 签到插件登记的定时服务。
    pub fn jobs(&self) -> Vec<String> {
        let jobs = self.scheduler.list().into_iter();
        let jobs = jobs.filter_map(|job| job.id);
        jobs.filter(|id| id.starts_with(SIGN)).collect()
    }

    /// 执行一次定时服务，不等它结束。
    pub async fn start(&self) {
        let job = self.jobs().into_iter().next().expect("定时服务");
        assert!(self.scheduler.start(&job, None).await);
    }

    fn is_running(&self) -> bool {
        let jobs = self.scheduler.list();
        jobs.iter()
            .any(|job| job.status.as_deref() == Some("正在运行"))
    }

    /// 执行一次定时服务，等它与它引起的事件都处理完。
    pub async fn run(&self) {
        self.start().await;
        self.until("定时服务", |world| !world.is_running()).await;
        self.settle().await;
    }

    /// 等事件都处理完。
    pub async fn settle(&self) {
        assert!(self.bus.drain(Some(LIMIT), false).await);
    }

    /// 签到一个站点的接口。
    pub async fn sign(&self, query: &Value, token: Option<&str>) -> (u16, Value) {
        let mut pairs = form_urlencoded::Serializer::new(String::new());
        for (name, value) in query.as_object().unwrap() {
            pairs.append_pair(name, value.as_str().unwrap());
        }
        if let Some(token) = token {
            pairs.append_pair("apikey", token);
        }
        let uri = format!("/api/v1/plugin/{SIGN}/signin_by_domain?{}", pairs.finish());
        self.send(Request::get(uri).body(Body::empty()).unwrap())
            .await
    }

    pub async fn page(&self) -> Value {
        self.runtime.page(SIGN).await.unwrap()["page"].take()
    }

    pub async fn enabled(&self, id: &str) -> bool {
        let cards = self.runtime.cards("installed").await.unwrap();
        let mut cards = cards.into_iter().map(mp_plugin::view::Card::into_value);
        cards.find(|card| card["id"] == id).unwrap()["state"] == true
    }

    pub async fn data(&self, id: &str) -> Map<String, Value> {
        let data = self.runtime.store().all_data(id).await.unwrap();
        data.into_iter().collect()
    }

    pub async fn config(&self, id: &str) -> Value {
        json!(self.runtime.store().config(id).await.unwrap())
    }

    pub async fn statistics(&self) -> Value {
        let rows: Vec<(String, Option<i32>, Option<i32>)> = sqlx::query_as(
            "SELECT domain, success::int4, fail::int4 FROM sitestatistic ORDER BY domain COLLATE \"C\"",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap();
        let rows = rows.into_iter().map(|(domain, success, fail)| {
            (domain, json!([success.unwrap_or(0), fail.unwrap_or(0)]))
        });
        Value::Object(rows.collect())
    }

    pub fn take_messages(&self) -> Vec<Value> {
        std::mem::take(&mut *self.notices.0.lock().unwrap())
    }

    pub fn message_count(&self) -> usize {
        self.notices.0.lock().unwrap().len()
    }

    /// 等到条件成立。
    pub async fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let until = Instant::now() + LIMIT;
        while !done(self) {
            assert!(Instant::now() < until, "等待超时：{what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub async fn finish(self) {
        self.scheduler.stop().await;
        self.runtime.stop().await;
        self.bus.stop().await;
        let _ = std::fs::remove_dir_all(&self.config_dir);
    }
}

/// 场景里装了哪些插件。
pub fn installed(scene: &Value) -> Vec<&str> {
    let ids = scene["installed"].as_array().unwrap().iter();
    ids.map(|id| id.as_str().unwrap()).collect()
}

/// 进程里全部用例的日志。
#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// 装成进程级的：事件与任务在别的线程里处理。
    pub fn install() -> Self {
        static LOG: LazyLock<Log> = LazyLock::new(|| {
            let log = Log::default();
            let writer = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            tracing::subscriber::set_global_default(subscriber).unwrap();
            log
        });
        LOG.clone()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}
