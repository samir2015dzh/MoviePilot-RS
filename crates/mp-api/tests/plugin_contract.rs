//! 内置插件的接口、生命周期、事件、定时任务与命令（工单 #98）。
//!
//! `contracts/plugin/scenarios.json` 由 `scripts/export_plugin_contract.py` 用 Python 的真实插件运行时加载合成插件导出：
//! 每个场景先写好安装清单、实例与数据，再逐步发请求、发事件、执行定时任务或命令，记下结果和变化。这里用等价的
//! 替身插件（`crates/mp-plugin/tests/support/doubles.rs`）逐步对拍；有意的差异集中在 [`expected_state`] 与
//! [`expected_result`]，并在后面的测试里直接断言。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod database;
#[path = "../../mp-plugin/tests/support/doubles.rs"]
mod doubles;
#[path = "../../mp-plugin/tests/support/host.rs"]
mod host;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use database::TestDb;
use host::TestHost;
use http_body_util::BodyExt;
use jiff::tz::TimeZone;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, Settings};
use mp_interaction::context::{ChatChannel, Context};
use mp_plugin::runtime::{PluginRuntime, RuntimeParts};
use mp_plugin::{Asset, PluginStore};
use mp_runtime::clock::{ManualClock, SystemClock};
use mp_runtime::event::{EventBus, EventType};
use mp_runtime::progress::ProgressStore;
use mp_runtime::scheduler::{ScheduleInfo, Scheduler, SchedulerConfig};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
/// 导出时记录的响应头。
const HEADERS: [&str; 7] = [
    "content-type",
    "cache-control",
    "content-disposition",
    "x-total-count",
    "x-result-count",
    "x-page",
    "x-page-size",
];

fn contract() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/plugin/scenarios.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn list(value: &Value) -> &Vec<Value> {
    value.as_array().unwrap()
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|value| value.to_str().unwrap())
    }
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let (parts, body) = app.clone().oneshot(request).await.unwrap().into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    Reply {
        status: parts.status,
        headers: parts.headers,
        text: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

struct User {
    bearer: String,
    cookie: String,
}

async fn login(app: &Router, name: &str) -> User {
    let request = Request::post("/api/v1/login/access-token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!("username={name}&password={PASSWORD}")))
        .unwrap();
    let reply = send(app, request).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let cookie = reply.header("set-cookie").unwrap().split(';').next();
    User {
        bearer: format!("Bearer {}", text(&reply.json()["access_token"])),
        cookie: cookie.unwrap().to_owned(),
    }
}

struct Harness {
    app: Router,
    state: AppState,
    runtime: PluginRuntime,
    host: Arc<TestHost>,
    bus: EventBus,
    scheduler: Scheduler,
    pool: PgPool,
    api_token: String,
    admin: User,
    family: User,
    etag: String,
    _temp: TempDir,
    _db: TestDb,
}

impl Harness {
    async fn new(label: &str, api_token: &str, scenario: &Value) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let temp =
            TempDir(std::env::temp_dir().join(format!("mp-api-{label}-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&temp.0);
        let directory = |name: &str| {
            let path = temp.0.join(name);
            std::fs::create_dir_all(&path).unwrap();
            path.display().to_string()
        };
        let env = Environment::new([
            ("CONFIG_DIR".to_owned(), directory("config")),
            ("MOVIEPILOT_SECRETS_DIR".to_owned(), directory("secrets")),
            ("HOME".to_owned(), directory("home")),
        ]);
        let settings = Settings::load_with(env, Vec::new()).unwrap();
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        let messages = mp_api::messaging::compose(&state, &service, None, Arc::new(SystemClock))
            .await
            .unwrap_or_else(|error| panic!("{}", error.message));
        state.set_messages(&service, messages);
        let bus = EventBus::new();
        bus.start();
        mp_api::interaction::compose(&state, &service, bus.clone(), Arc::new(SystemClock))
            .unwrap_or_else(|error| panic!("{}", error.message));

        seed(&pool, scenario).await;
        let host = TestHost::new(scenario["level"].as_i64().unwrap());
        let (_, log) = mp_log::LogBuilder::new().no_console().build();
        let runtime = PluginRuntime::new(RuntimeParts {
            registrations: if scenario["guarded"] == true {
                vec![guarded::registration()]
            } else {
                doubles::registrations()
            },
            store: PluginStore::new(pool.clone()),
            bus: bus.clone(),
            host: Arc::clone(&host) as _,
            log: Some(log),
        });
        // 固定的时钟：定时任务只在步骤里手动执行。
        let clock = ManualClock::new("2026-01-05T03:01:00Z".parse().unwrap());
        let config = SchedulerConfig {
            timezone: TimeZone::get("Asia/Shanghai").unwrap(),
            workers: 2,
            dev: false,
            default_job_timeout: 0,
        };
        let scheduler = Scheduler::new(config, Arc::new(clock), ProgressStore::default());
        runtime.attach(&scheduler);
        scheduler.init().await.unwrap();
        state.set_plugins(runtime.clone());
        runtime.start().await;

        let app = mp_api::router(state.clone());
        let body = json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": api_token});
        let request = Request::post("/api/v1/login/initialization")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let reply = send(&app, request).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
        sqlx::query(
            "INSERT INTO \"user\" (name, account_type, hashed_password, is_active, is_superuser, is_otp, \
             permissions, notification_identity) SELECT 'family', 'local', hashed_password, true, false, \
             false, '{\"manage\": true}', 'family-identity' FROM \"user\" WHERE name = 'admin'",
        )
        .execute(&pool)
        .await
        .unwrap();
        Self {
            admin: login(&app, "admin").await,
            family: login(&app, "family").await,
            app,
            state,
            runtime,
            host,
            bus,
            scheduler,
            pool,
            api_token: api_token.to_owned(),
            etag: String::new(),
            _temp: temp,
            _db: db,
        }
    }

    async fn request(&mut self, step: &Value) -> Reply {
        let mut query = form_urlencoded::Serializer::new(String::new());
        for (name, value) in step["query"].as_object().into_iter().flatten() {
            let value = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            query.append_pair(name, &value);
        }
        let mut request = Request::builder().method(text(&step["method"]));
        match text(&step["user"]) {
            "apikey" => {
                query.append_pair("apikey", &self.api_token);
            }
            "none" => {}
            name => {
                let user = if name == "admin" {
                    &self.admin
                } else {
                    &self.family
                };
                request = request
                    .header("authorization", &user.bearer)
                    .header("cookie", &user.cookie);
            }
        }
        for (name, value) in step["headers"].as_object().into_iter().flatten() {
            request = request.header(name, text(value).replace("<etag>", &self.etag));
        }
        let body = step
            .get("body")
            .map_or_else(Body::empty, |body| Body::from(body.to_string()));
        if step.get("body").is_some() {
            request = request.header("content-type", "application/json");
        }
        let query = query.finish();
        let mark = if query.is_empty() { "" } else { "?" };
        let uri = format!("/api/v1{}{mark}{query}", text(&step["path"]));
        let reply = send(&self.app, request.uri(uri).body(body).unwrap()).await;
        if let Some(etag) = reply.header("etag") {
            etag.clone_into(&mut self.etag);
        }
        reply
    }

    /// 执行一步，返回与契约同形的结果。
    async fn perform(&mut self, step: &Value) -> Value {
        match text(&step["kind"]) {
            "http" => {
                let reply = self.request(step).await;
                let headers: Map<String, Value> = HEADERS
                    .iter()
                    .filter_map(|name| Some(((*name).to_owned(), json!(reply.header(name)?))))
                    .collect();
                let mut result = json!({"status": reply.status.as_u16(), "headers": headers});
                if reply.header("etag").is_some() {
                    result["etag"] = json!(true);
                }
                if reply.header("content-type") == Some("application/json") {
                    result["json"] = reply.json();
                } else {
                    result["text"] = json!(reply.text);
                }
                result
            }
            "event" => {
                let kind = [
                    EventType::DownloadAdded,
                    EventType::DownloadDeleted,
                    EventType::PluginAction,
                    EventType::SiteRefreshed,
                ]
                .into_iter()
                .find(|kind| format!("{kind:?}") == text(&step["event"]))
                .unwrap();
                let data = Some(step["data"].clone());
                let sent = self.bus.send_event_strict(kind, data, None, None).await;
                json!({"error": sent.is_err().then_some("RuntimeError")})
            }
            "job" => {
                self.scheduler.start(text(&step["id"]), None).await;
                // 插件任务在后台执行，等它结束再看结果。
                let ended = tokio::time::timeout(Duration::from_secs(30), async {
                    let running = |job: &ScheduleInfo| job.status.as_deref() == Some("正在运行");
                    while self.scheduler.list().iter().any(running) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                });
                assert!(ended.await.is_ok(), "定时任务没有结束");
                json!({})
            }
            "command" => {
                let context = Context {
                    channel: Some(ChatChannel::Web),
                    source: Some("机器人".into()),
                    userid: json!("u1"),
                    username: None,
                    message_id: Value::Null,
                    chat_id: None,
                };
                let interaction = self
                    .state
                    .interaction()
                    .unwrap_or_else(|error| panic!("{}", error.message));
                let sent = interaction.commands.dispatch(&context, text(&step["text"]));
                self.bus.drain(None, false).await;
                interaction.running.settle().await;
                self.bus.drain(None, false).await;
                json!({"found": sent.is_ok()})
            }
            kind => {
                assert_eq!(kind, "auth");
                self.host.set_level(step["level"].as_i64().unwrap());
                self.runtime.auth_changed().await;
                json!({})
            }
        }
    }

    /// 与契约同形的快照；数据库里的行原样读出。
    async fn snapshot(&self) -> Value {
        let mut jobs: Vec<Value> = self
            .scheduler
            .list()
            .into_iter()
            .map(|job| json!({"id": job.id, "name": job.name, "provider": job.provider}))
            .collect();
        jobs.sort_by_key(|job| job["id"].to_string());
        let mut running = Vec::new();
        for row in self.runtime.store().instances().await.unwrap() {
            if self.runtime.form(&row.instance_id).await.is_ok() {
                running.push(row.instance_id);
            }
        }
        running.sort();
        let interaction = self
            .state
            .interaction()
            .unwrap_or_else(|error| panic!("{}", error.message));
        let commands: Vec<Value> = interaction
            .commands
            .items()
            .into_iter()
            .filter(|item| !item["pid"].is_null())
            .collect();
        let rows = sqlx::query(
            "SELECT instance_id, source_plugin_id, is_enabled, log_level, log_expires_at, \
             config_data::text AS config FROM plugininstance ORDER BY instance_id",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap();
        let instances: Vec<Value> = rows
            .iter()
            .map(|row| {
                let config: Option<String> = row.get("config");
                let config = config.map(|text| serde_json::from_str::<Value>(&text).unwrap());
                json!({
                    "instance_id": row.get::<String, _>("instance_id"),
                    "source_plugin_id": row.get::<String, _>("source_plugin_id"),
                    "is_enabled": row.get::<bool, _>("is_enabled"),
                    "log_level": row.get::<Option<String>, _>("log_level"),
                    "log_expires_at": row.get::<Option<String>, _>("log_expires_at"),
                    "config_data": config,
                })
            })
            .collect();
        let mut data = Map::new();
        let rows = sqlx::query(
            "SELECT plugin_id, key, value::text AS value FROM plugindata ORDER BY plugin_id, id",
        );
        for row in rows.fetch_all(&self.pool).await.unwrap() {
            let id: String = row.get("plugin_id");
            let value: String = row.get("value");
            let items = data.entry(id).or_insert_with(|| json!({}));
            items[row.get::<String, _>("key")] = serde_json::from_str(&value).unwrap();
        }
        let alerts: Vec<Value> = self
            .host
            .alerts
            .lock()
            .unwrap()
            .iter()
            .map(|(title, text)| json!({"title": title, "message": text}))
            .collect();
        json!({
            "running": running,
            "jobs": jobs,
            "commands": commands,
            "messages": *self.host.messages.lock().unwrap(),
            "alerts": alerts,
            "installed": self.runtime.store().installed().await.unwrap(),
            "instances": instances,
            "data": data,
        })
    }
}

/// 只有一个超级管理员接口的插件；Python 没有这一档，所以不在契约的登记表里。
mod guarded {
    use std::sync::Arc;

    use mp_plugin::{
        Api, ApiAuth, ApiReply, ApiRequest, Form, Manifest, Plugin, PluginResult, Registration,
    };
    use mp_runtime::event::BoxFuture;

    static MANIFEST: Manifest = Manifest {
        apis: &[Api {
            path: "/write",
            auth: ApiAuth::Superuser,
        }],
        ..Manifest::new("Guarded", "合成戊", "1.0")
    };

    struct Guarded;

    impl Plugin for Guarded {
        fn enabled(&self) -> bool {
            true
        }

        fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
            Box::pin(async { Ok(Form::default()) })
        }

        fn call_api<'a>(&'a self, _: &'a ApiRequest) -> BoxFuture<'a, PluginResult<ApiReply>> {
            Box::pin(async { Ok(ApiReply::ok("写好了")) })
        }
    }

    pub fn registration() -> Registration {
        Registration::new(&MANIFEST, |_, _| async {
            let plugin: Arc<dyn Plugin> = Arc::new(Guarded);
            Ok(plugin)
        })
    }
}

/// 写入场景开始前的安装清单、实例与数据。
async fn seed(pool: &PgPool, scenario: &Value) {
    sqlx::query("DELETE FROM systemconfig WHERE key = 'UserInstalledPlugins'")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO systemconfig (key, value) VALUES ('UserInstalledPlugins', CAST($1 AS json))",
    )
    .bind(scenario["installed"].to_string())
    .execute(pool)
    .await
    .unwrap();
    for item in list(&scenario["instances"]) {
        let config = (!item["config"].is_null()).then(|| item["config"].to_string());
        sqlx::query(
            "INSERT INTO plugininstance (instance_id, source_plugin_id, plugin_name, plugin_desc, plugin_icon, \
             is_default_target, is_enabled, log_level, config_data, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, false, $6, $7, CAST($8 AS json), \
             '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
        )
        .bind(item["instance_id"].as_str())
        .bind(item["source_plugin_id"].as_str())
        .bind(item["plugin_name"].as_str())
        .bind(item["plugin_desc"].as_str())
        .bind(item["plugin_icon"].as_str())
        .bind(item["enabled"].as_bool())
        .bind(item["log_level"].as_str())
        .bind(config)
        .execute(pool)
        .await
        .unwrap();
    }
    for (id, items) in scenario["data"].as_object().unwrap() {
        for (key, value) in items.as_object().unwrap() {
            sqlx::query(
                "INSERT INTO plugindata (plugin_id, key, value) VALUES ($1, $2, CAST($3 AS json))",
            )
            .bind(id)
            .bind(key)
            .bind(value.to_string())
            .execute(pool)
            .await
            .unwrap();
        }
    }
}

/// Python 快照换成 Rust 应有的样子；`steps` 是已经执行的步数。
///
/// - 任务的触发器文字由 `/plugin/runtime/capabilities` 的结果核对，定时服务的列表里没有这一项。
/// - Python 停用实例时不移除它的定时任务与命令，下次重载才清掉；这里立即移除，与分身同名的命令归还给本体。
/// - Python 在重载清掉之后再启用，不会重新登记定时任务与命令，要等下一次重载或重启；这里启用时就登记。
fn expected_state(scenario: &Value, steps: usize, state: &Value) -> Value {
    let mut state = state.clone();
    if scenario["name"] == "启停" && steps > 7 {
        for key in ["jobs", "commands"] {
            assert_eq!(state[key], json!([]));
            state[key] = scenario["initial"][key].clone();
        }
    }
    let running = state["running"].clone();
    let running = |id: &str| list(&running).contains(&json!(id));
    let jobs = state["jobs"].as_array_mut().unwrap();
    jobs.retain(|job| running(text(&job["id"]).split('_').next().unwrap()));
    for job in jobs {
        job.as_object_mut().unwrap().remove("trigger");
    }
    let commands = state["commands"].as_array_mut().unwrap();
    for command in commands.iter_mut() {
        if command["pid"] == "AlphaTwo" && !running("AlphaTwo") {
            command["pid"] = json!("Alpha");
        }
    }
    commands.retain(|command| running(text(&command["pid"])));
    state
}

/// 卡片字段的有意差异。
///
/// - 内置插件没有安装来源，不存在“需要绑定来源”。
/// - 没有加载的插件（等级不够、已停用的分身）在 Python 里只剩标识；这里的资料编译在程序里，照常显示。
fn expected_card(card: &Value) -> Value {
    let mut card = card.clone();
    card["source_binding_status"] = json!("bound");
    let known = match text(&card["id"]) {
        "Delta" => {
            json!({"plugin_name": "合成丁", "plugin_desc": "需要更高的认证等级", "plugin_icon": "plain.png",
            "plugin_version": "2.0", "plugin_author": "contract",
            "author_url": "https://example.invalid/contract", "plugin_order": 2, "auth_level": 2})
        }
        "AlphaTwo" if card["is_enabled"] == false => {
            json!({"plugin_name": "甲二号", "plugin_desc": "另一份配置", "plugin_icon": "two.png",
            "plugin_version": "1.2.3", "plugin_author": "contract",
            "author_url": "https://example.invalid/contract", "plugin_order": 5, "auth_level": 1})
        }
        _ => json!({}),
    };
    let fields = known.as_object().unwrap();
    for (key, value) in fields {
        card[key] = value.clone();
    }
    card
}

/// Python 结果换成 Rust 应有的样子。
fn expected_result(scenario: &Value, index: usize, result: &Value) -> Value {
    let step = &list(&scenario["steps"])[index]["step"];
    let path = step["path"].as_str().unwrap_or_default();
    let mut result = result.clone();
    let not_found = |message: &str| {
        json!({
            "status": 404,
            "headers": {"content-type": "application/json"},
            "json": {"success": false, "message": message, "data": null},
        })
    };
    match (text(&scenario["name"]), index) {
        // 等级不够的插件也有名称，按名称查得到。
        ("启动装载", 4) => {
            assert_eq!(result["headers"]["x-total-count"], "3");
            let delta = list(&scenario["steps"])[0]["result"]["json"]["data"][3].clone();
            result["json"]["data"].as_array_mut().unwrap().push(delta);
            for name in ["x-total-count", "x-result-count"] {
                result["headers"][name] = json!("4");
            }
        }
        // 停用后 Python 读不到配置（返回空对象），这里返回已保存的配置。
        ("启停", 3) => {
            assert_eq!(result["json"]["data"], json!({}));
            result["json"]["data"] = json!({"enabled": true, "cookie": "contract-cookie"});
        }
        // 停用后 Python 仍能调用插件自带的接口，这里立即关闭。
        ("自带接口", 13) => {
            assert_eq!(result["status"], 200);
            result = not_found("Not Found");
        }
        // 只提供登记过的资源：目录、末尾斜杠、源码、符号链接都当作不存在。
        ("静态资源", 7 | 9 | 10 | 11) => result = not_found("插件资源不存在"),
        _ => {}
    }
    if path.starts_with("/plugin/file/") && result["status"] == 404 {
        // Python 的文案带服务器上的绝对路径。
        result["json"]["message"] = json!("插件资源不存在");
    }
    if path == "/plugin/runtime" && result["status"] == 200 {
        // 两边的代数各自计数，只表示“变化过”。
        result["json"]["data"]
            .as_object_mut()
            .unwrap()
            .remove("generation");
    }
    if path == "/plugin/" && result["status"] == 200 {
        let cards = result["json"]["data"].as_array_mut().unwrap();
        for card in cards {
            *card = expected_card(card);
        }
    }
    result
}

/// 两个 JSON 的不同之处。
fn differences(path: &str, python: &Value, rust: &Value, found: &mut Vec<String>) {
    match (python, rust) {
        (Value::Object(left), Value::Object(right)) => {
            for (key, value) in left {
                let other = right.get(key).unwrap_or(&Value::Null);
                if right.contains_key(key) {
                    differences(&format!("{path}.{key}"), value, other, found);
                } else {
                    found.push(format!("{path}.{key}: Python {value}，Rust 没有"));
                }
            }
            for (key, value) in right.iter().filter(|(key, _)| !left.contains_key(*key)) {
                found.push(format!("{path}.{key}: Python 没有，Rust {value}"));
            }
        }
        (Value::Array(left), Value::Array(right)) if left.len() == right.len() => {
            for (index, (left, right)) in left.iter().zip(right).enumerate() {
                differences(&format!("{path}[{index}]"), left, right, found);
            }
        }
        _ if python == rust => {}
        _ => found.push(format!("{path}: Python {python}\n      Rust {rust}")),
    }
}

async fn replay(scenario: &Value, api_token: &str, label: &str) -> (usize, Vec<String>) {
    let name = text(&scenario["name"]);
    let mut h = Harness::new(label, api_token, scenario).await;
    let mut state = scenario["initial"].clone();
    let mut found = Vec::new();
    let mut known = Vec::new();
    differences(
        "状态",
        &expected_state(scenario, 0, &state),
        &h.snapshot().await,
        &mut known,
    );
    found.extend(known.iter().map(|item| format!("{name} 开始 {item}")));
    for (index, item) in list(&scenario["steps"]).iter().enumerate() {
        let step = &item["step"];
        let label = format!("{name}#{index} {step}\n    ");
        let mut result = h.perform(step).await;
        let expected = expected_result(scenario, index, &item["result"]);
        if step["path"] == "/plugin/runtime"
            && let Some(data) = result["json"]["data"].as_object_mut()
        {
            assert!(data.remove("generation").unwrap().is_u64());
        }
        differences(&format!("{label}结果"), &expected, &result, &mut found);
        for (key, value) in item["changed"].as_object().into_iter().flatten() {
            state[key] = value.clone();
        }
        // 状态的不同只在第一次出现时报告。
        let mut current = Vec::new();
        differences(
            "状态",
            &expected_state(scenario, index + 1, &state),
            &h.snapshot().await,
            &mut current,
        );
        let fresh = current.iter().filter(|item| !known.contains(item));
        found.extend(fresh.map(|item| format!("{label}{item}")));
        known = current;
    }
    h.scheduler.stop().await;
    h.runtime.stop().await;
    h.bus.stop().await;
    (list(&scenario["steps"]).len(), found)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scenarios_match_python() {
    let contract = contract();
    let expected: Map<String, Value> = doubles::ALPHA
        .assets
        .iter()
        .map(|asset: &Asset| {
            let text = String::from_utf8(asset.bytes.to_vec()).unwrap();
            (asset.path.to_owned(), json!(text))
        })
        .collect();
    assert_eq!(json!(expected), contract["assets"]);
    let token = text(&contract["api_token"]);
    let (mut steps, mut problems) = (0, Vec::new());
    for (index, scenario) in list(&contract["scenarios"]).iter().enumerate() {
        let (count, found) = replay(scenario, token, &format!("plugin_{index}")).await;
        steps += count;
        problems.extend(found);
    }
    assert!(
        problems.is_empty(),
        "{} 处不同：\n{}",
        problems.len(),
        problems.join("\n")
    );
    assert_eq!(json!(steps), contract["meta"]["steps"]);
}

/// 用契约里的某个场景作为开始状态。
async fn scene(name: &str, label: &str) -> Harness {
    let contract = contract();
    let scenarios = list(&contract["scenarios"]);
    let scenario = scenarios.iter().find(|item| item["name"] == name).unwrap();
    Harness::new(label, text(&contract["api_token"]), scenario).await
}

impl Harness {
    async fn call(&mut self, method: &str, path: &str, user: &str, body: Option<Value>) -> Reply {
        let mut step = json!({"method": method, "path": path, "user": user});
        if let Some(body) = body {
            step["body"] = body;
        }
        self.request(&step).await
    }

    async fn get(&mut self, path: &str, user: &str) -> Reply {
        self.call("GET", path, user, None).await
    }

    async fn close(self) {
        self.scheduler.stop().await;
        self.runtime.stop().await;
        self.bus.stop().await;
    }
}

/// 资源只在登记表里按名称查找：换什么写法都到不了别的文件，提示里也没有服务器上的路径。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_files_never_leave_the_registry() {
    let mut h = scene("静态资源", "plugin_files").await;
    for (path, status) in [
        ("Alpha/../../../../etc/passwd", 403),
        ("Alpha/%2e%2e/%2e%2e/etc/passwd", 403),
        ("Alpha/%2E%2E%2F%2E%2E%2Fetc%2Fpasswd", 403),
        ("Alpha/..%5c..%5cetc%5cpasswd", 403),
        ("%2e%2e/Alpha/logo.svg", 403),
        // 只解码一次：解码后的 `%2e%2e` 只是一个不存在的名称。
        ("Alpha/%252e%252e/%252e%252e/etc/passwd", 404),
        ("Alpha/..%252f..%252fetc/passwd", 403),
        ("Alpha//etc/passwd", 404),
        ("Alpha/%2fetc%2fpasswd", 404),
        ("Alpha/file:///etc/passwd", 404),
        ("Alpha/C:%5cWindows%5cwin.ini", 404),
        ("Alpha/logo.svg%00.js", 404),
        ("Alpha/LOGO.SVG", 404),
        ("Alpha/dist", 404),
        ("Alpha/__init__.py", 404),
        ("Alpha/lib.rs", 404),
        ("Beta/logo.svg", 404),
    ] {
        let reply = h.get(&format!("/plugin/file/{path}"), "admin").await;
        assert_eq!(reply.status.as_u16(), status, "{path}：{}", reply.text);
        let message = reply.json()["message"].clone();
        assert!(
            ["Forbidden", "插件资源不存在"].contains(&text(&message)),
            "{path}：{message}"
        );
    }
    let reply = h.get("/plugin/file/Alpha/dist/app.js", "none").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    h.close().await;
}

/// 停用立即移除定时任务、命令与自带接口，配置仍然能看能改；启用立即恢复。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabling_closes_everything_at_once() {
    let mut h = scene("启停", "plugin_toggle").await;
    let before = h.snapshot().await;
    assert_ne!(before["jobs"], json!([]));
    assert_ne!(before["commands"], json!([]));
    let toggle = "/plugin/instance/Alpha/enabled";
    let own = "/plugin/Alpha/ping";

    let reply = h.call("POST", own, "apikey", None).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.header("allow"), Some("GET"));

    let off = json!({"enabled": false});
    assert_eq!(
        h.call("POST", toggle, "admin", Some(off)).await.json()["success"],
        true
    );
    let state = h.snapshot().await;
    for key in ["running", "jobs", "commands"] {
        assert_eq!(state[key], json!([]), "{key}");
    }
    assert_eq!(h.get(own, "apikey").await.status, StatusCode::NOT_FOUND);
    for page in ["form", "page", "dashboard"] {
        let reply = h.get(&format!("/plugin/{page}/Alpha"), "admin").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{page}");
    }
    let config = json!({"enabled": true, "cookie": "changed"});
    let saved = h
        .call("PUT", "/plugin/Alpha", "admin", Some(config.clone()))
        .await;
    assert_eq!(saved.json()["success"], true, "{}", saved.text);
    assert_eq!(h.snapshot().await["running"], json!([]));

    let on = json!({"enabled": true});
    assert_eq!(
        h.call("POST", toggle, "admin", Some(on)).await.json()["success"],
        true
    );
    let state = h.snapshot().await;
    for key in ["running", "jobs", "commands"] {
        assert_eq!(state[key], before[key], "{key}");
    }
    assert_eq!(h.get("/plugin/Alpha", "admin").await.json()["data"], config);
    h.close().await;
}

/// 配置里的凭据只出现在超级管理员读配置与表单的接口里。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn credentials_stay_in_the_configuration() {
    const SECRET: &str = "contract-cookie";
    let mut h = scene("启动装载", "plugin_secrets").await;
    let paths = [
        "/plugin/",
        "/plugin/installed",
        "/plugin/runtime",
        "/plugin/runtime/capabilities",
        "/plugin/runtime/Alpha/data",
        "/plugin/runtime/Alpha/data/summary",
        "/plugin/dashboard/meta",
        "/plugin/dashboard/Alpha",
        "/plugin/loglevel/Alpha",
        "/plugin/page/Alpha",
        "/plugin/form/Alpha",
        "/plugin/Alpha",
        "/plugin/sidebar_nav",
    ];
    for path in paths {
        let reply = h.get(path, "admin").await;
        let shown = ["/plugin/form/Alpha", "/plugin/Alpha"].contains(&path);
        assert_eq!(reply.text.contains(SECRET), shown, "{path}：{}", reply.text);
        let reply = h.get(path, "family").await;
        let open = path == "/plugin/sidebar_nav";
        assert_eq!(reply.status == StatusCode::OK, open, "{path}");
        assert!(!reply.text.contains(SECRET), "{path}");
        assert_eq!(h.get(path, "none").await.status, StatusCode::UNAUTHORIZED);
    }
    for (method, path) in [
        ("PUT", "/plugin/Alpha"),
        ("POST", "/plugin/reload/Alpha"),
        ("GET", "/plugin/reset/Alpha"),
        ("POST", "/plugin/instance/Alpha/enabled"),
        ("PUT", "/plugin/loglevel/Alpha/Alpha"),
        ("DELETE", "/plugin/loglevel/Alpha/Alpha"),
    ] {
        let reply = h.call(method, path, "family", Some(json!({}))).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{method} {path}");
    }
    h.close().await;
}

/// 登记为超级管理员的接口：没有登录与普通用户都进不来；API 密钥在各接口里都等同超级管理员。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guarded_api_needs_a_superuser() {
    let scenario = json!({
        "guarded": true, "level": 1, "installed": ["Guarded"], "data": {},
        "instances": [{"instance_id": "Guarded", "source_plugin_id": "Guarded", "enabled": true, "config": {}}],
    });
    let mut harness = Harness::new("plugin_guarded", "contract-api-token", &scenario).await;
    for (user, status) in [
        ("none", StatusCode::UNAUTHORIZED),
        ("apikey", StatusCode::OK),
        ("family", StatusCode::FORBIDDEN),
        ("admin", StatusCode::OK),
    ] {
        let reply = harness.get("/plugin/Guarded/write", user).await;
        assert_eq!(reply.status, status, "{user}：{}", reply.text);
        let allowed = status == StatusCode::OK;
        assert_eq!(reply.text.contains("写好了"), allowed, "{user}");
    }
    harness.close().await;
}
