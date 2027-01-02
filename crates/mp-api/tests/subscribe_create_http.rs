//! 新增订阅、Seerr 通知与元数据检查接口的契约回放（工单 #79），以及共用同一套环境的文件明细接口（工单 #80，
//! 见 `subscribe_files`）与刷新接口（工单 #81，`contracts/subscribe_refresh/api.json`）。
//!
//! `contracts/subscribe_create/api.json` 由 `scripts/export_subscribe_create_contract.py` 在 Python 版上导出。逐项
//! 比较状态码、`WWW-Authenticate`、响应体与越过边界的调用（识别、通知、事件、自动搜索与定时任务的启动参数），场景
//! 结束后比较四张表。契约之外另验证归属不可冒充、权限、Seerr 令牌鉴权，以及日志与响应不带凭据。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-subscribe/tests/chain_support/mod.rs"]
mod chain_support;
#[path = "../../mp-subscribe/tests/scenario/mod.rs"]
mod scenario;
mod subscribe_files;
#[path = "../../mp-db/tests/support/mod.rs"]
mod test_db;

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use chain_support::{Fakes, Port, comparable, compare_tables, configure};
use http_body_util::BodyExt;
use mp_api::subscriptions::SubscriptionRuntime;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_classify::model::Category;
use mp_config::{Environment, PyValue, Settings};
use mp_recognize::mapping::tasks::BackgroundTasks;
use mp_runtime::clock::SystemClock;
use mp_runtime::progress::ProgressStore;
use mp_runtime::scheduler::{CatalogEntry, JobFn, JobSpec, Scheduler, SchedulerConfig};
use scenario::{FixedClock, localize, mask, reset, tables};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use test_db::TestDb;
use tower::ServiceExt;
use tracing_subscriber::layer::{Context, SubscriberExt};

const PASSWORD: &str = "Passw0rd!";
const API_KEY: &str = "test-api-key-0123456789";
/// 后台任务与定时任务启动的等待上限；正常在毫秒级完成。
const PATIENCE: Duration = Duration::from_secs(30);

/// `contracts/` 下的文件。
fn contract_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts")
        .join(name)
}

fn contract() -> Value {
    let path = contract_path("subscribe_create/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn send(app: &Router, request: Request<Body>) -> Value {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let mut headers = Map::new();
    if let Some(value) = response.headers().get("www-authenticate") {
        headers.insert("www-authenticate".into(), json!(value.to_str().unwrap()));
    }
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&bytes)}));
    json!({"status": status, "headers": headers, "json": body})
}

async fn login(app: &Router, username: &str) -> String {
    let form = format!("username={username}&password={PASSWORD}");
    let request = Request::post("/api/v1/login/access-token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let reply = send(app, request).await;
    assert_eq!(reply["status"], 200, "{username}: {reply}");
    let token = reply["json"]["access_token"].as_str().unwrap();
    format!("Bearer {token}")
}

/// 把契约的分类策略发布为活动策略；`tv.bad` 的目录不合法、不能发布，接口场景也不引用它。
async fn publish_policy(state: &AppState, service: &Arc<AuthService>, raw: &Value) {
    let runtime = state.classification(service).await.unwrap().runtime.clone();
    let mut policy = runtime.active().unwrap();
    policy.rules.clear();
    policy
        .categories
        .retain(|category| category.id.ends_with(".uncategorized"));
    let added = raw["categories"].as_array().unwrap().iter();
    policy.categories.extend(
        added
            .filter(|c| c["id"] != "tv.bad")
            .map(|c| serde_json::from_value::<Category>(c.clone()).unwrap()),
    );
    while runtime.active().unwrap().revision < raw["revision"].as_i64().unwrap() {
        let revision = runtime.active().unwrap().revision;
        runtime.publish_policy(&policy, revision).await.unwrap();
    }
}

/// 登记只记录启动参数的 `subscribe_tmdb` 与 `subscribe_refresh`。
async fn scheduler(settings: &Settings, fakes: &Arc<Fakes>) -> Scheduler {
    let scheduler = Scheduler::new(
        SchedulerConfig::from_settings(settings),
        Arc::new(SystemClock),
        ProgressStore::new(),
    );
    for id in ["subscribe_tmdb", "subscribe_refresh"] {
        let fakes = Arc::clone(fakes);
        let func = JobFn::blocking(move |ctx| {
            fakes.record(json!(["start", id, ctx.kwargs]));
            Ok(())
        });
        let entry = CatalogEntry::unscheduled(JobSpec::new(id, id, func, "test"));
        scheduler.add_catalog(Arc::new(move |_config| vec![entry.clone()]));
    }
    scheduler.init().await.unwrap();
    scheduler
}

struct Harness {
    _db: TestDb,
    _sandbox: TempDir,
    pool: PgPool,
    state: AppState,
    app: Router,
    settings: Arc<RwLock<Settings>>,
    tokens: Map<String, Value>,
    fakes: Arc<Fakes>,
    background: BackgroundTasks,
}

impl Harness {
    /// `media` 为假时不注入媒体识别。
    async fn new(label: &str, contract: &Value, media: bool) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let name = format!("mp-api-{label}-{}", std::process::id());
        let sandbox = TempDir(std::env::temp_dir().join(name));
        let _ = std::fs::remove_dir_all(&sandbox.0);
        for dir in ["config", "secrets", "public"] {
            std::fs::create_dir_all(sandbox.0.join(dir)).unwrap();
        }
        let root = sandbox.0.display().to_string();
        let env = [
            ("CONFIG_DIR", format!("{root}/config")),
            ("MOVIEPILOT_SECRETS_DIR", format!("{root}/secrets")),
            ("HOME", root.clone()),
        ];
        let overrides = [
            ("FRONTEND_PATH", format!("{root}/public")),
            (
                "APP_DOMAIN",
                contract["app_domain"].as_str().unwrap().to_owned(),
            ),
        ];
        let settings = Settings::load_with(
            Environment::new(env.map(|(name, value)| (name.to_owned(), value))),
            overrides
                .map(|(name, value)| (name.to_owned(), PyValue::str(value)))
                .to_vec(),
        )
        .unwrap();
        let fakes = Fakes::new(contract);
        let scheduler = scheduler(&settings, &fakes).await;
        let settings = Arc::new(RwLock::new(settings));
        let service = Arc::new(AuthService::new(pool.clone(), Arc::clone(&settings)));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        state.set_event_bus(fakes.bus());
        state.set_scheduler(scheduler);
        let port = Arc::new(Port(Arc::clone(&fakes)));
        let background = BackgroundTasks::default();
        state.set_subscriptions(SubscriptionRuntime {
            clock: Arc::new(FixedClock),
            projector: port.clone(),
            execution: None,
            publish: Some(fakes.publisher()),
            media: media.then(|| port.clone() as _),
            existence: Some(port.clone()),
            messenger: port.clone(),
            new_search: Some(port),
            downloads: None,
            background: background.clone(),
            ..SubscriptionRuntime::default()
        });
        publish_policy(&state, &service, &contract["policy"]).await;
        let app = mp_api::router(state.clone());
        let body = json!({"username": "admin", "password": PASSWORD,
                          "confirm_password": PASSWORD, "api_key": API_KEY});
        let request = Request::post("/api/v1/login/initialization")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        assert_eq!(send(&app, request).await["status"], 200);
        for (name, id) in [("user", 2), ("other", 3)] {
            let created: i32 = sqlx::query_scalar(
                "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                 is_superuser, is_otp, permissions, settings, notification_identity) \
                 SELECT $1, 'local', NULL, hashed_password, true, false, false, '{\"search\": true, \"subscribe\": true}'::json, \
                 NULL, $1 FROM \"user\" WHERE name = 'admin' RETURNING id",
            )
            .bind(name)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(created, id);
        }
        let mut tokens = Map::new();
        for name in ["admin", "user", "other"] {
            tokens.insert(name.to_owned(), json!(login(&app, name).await));
        }
        Self {
            _db: db,
            _sandbox: sandbox,
            pool,
            state,
            app,
            settings,
            tokens,
            fakes,
            background,
        }
    }

    /// 清空四张表与配置并进入场景。
    async fn begin(&self, scenario: &Value) {
        let mut scenario = scenario.clone();
        if scenario["seed"].is_null() {
            scenario["seed"] = json!([]);
        }
        reset(&self.pool, &scenario).await;
        configure(&self.pool, &scenario).await;
        self.fakes.begin(&scenario);
    }

    /// 发一个请求并等后台任务结束；`starts` 为应启动的定时任务数。
    async fn request(&self, request: &Value, starts: usize) -> (Value, Vec<Value>) {
        let mut uri = format!("/api/v1{}", request["path"].as_str().unwrap());
        if let Some(query) = request.get("query").and_then(Value::as_object) {
            let mut out = form_urlencoded::Serializer::new(String::new());
            for (key, value) in query {
                out.append_pair(key, value.as_str().unwrap());
            }
            uri = format!("{uri}?{}", out.finish());
        }
        let mut builder = Request::builder()
            .method(request["method"].as_str().unwrap())
            .uri(uri);
        let authorization = match request["user"].as_str() {
            Some(user) => self.tokens[user].as_str(),
            None => request["authorization"].as_str(),
        };
        if let Some(authorization) = authorization {
            builder = builder.header("authorization", authorization);
        }
        let raw = request.get("raw").and_then(Value::as_str);
        let body = raw
            .map(str::to_owned)
            .or_else(|| request.get("body").map(Value::to_string));
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let body = body.map_or_else(Body::empty, Body::from);
        let reply = send(&self.app, builder.body(body).unwrap()).await;
        let deadline = Instant::now() + PATIENCE;
        let mut calls = Vec::new();
        loop {
            let idle = self.background.is_idle();
            calls.append(&mut self.fakes.take());
            let started = calls.iter().filter(|call| call[0] == "start").count();
            if idle && started >= starts {
                return (reply, calls);
            }
            assert!(Instant::now() < deadline, "后台任务没有结束：{request}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn owners(&self) -> Vec<(String, Option<String>)> {
        sqlx::query_as("SELECT name, username FROM subscribe ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }
}

/// 契约里可比较的调用：后台任务的登记与异常类型只在 Python 端有意义。
fn boundary(calls: &Value) -> Value {
    let calls = calls.as_array().unwrap().iter();
    calls
        .filter(|call| !call[0].as_str().unwrap().starts_with("background"))
        .cloned()
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_create_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new("subscribe_create_http", &contract, true).await;
    let mut failures = Vec::new();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        harness.begin(scenario).await;
        let exchanges = scenario["exchanges"].as_array().unwrap();
        let mut actual = Vec::new();
        for exchange in exchanges {
            let expected = exchange["calls"].as_array().unwrap();
            let starts = expected.iter().filter(|call| call[0] == "start").count();
            actual.push(harness.request(&exchange["request"], starts).await);
        }
        let rows = tables(&harness.pool).await;
        let masked = mask(&rows);
        for (index, (exchange, (response, calls))) in exchanges.iter().zip(actual).enumerate() {
            let at = format!("{name}#{index} {}", exchange["request"]);
            let (want, got) = (localize(&exchange["response"]), masked(&response));
            if want != got {
                failures.push(format!("{at}\n  期望 {want}\n  实际 {got}"));
            }
            let want = comparable(&localize(&boundary(&exchange["calls"])));
            let got = comparable(&masked(&Value::Array(calls)));
            if want != got {
                failures.push(format!("{at} 调用\n  期望 {want:#?}\n  实际 {got:#?}"));
            }
        }
        // 有意差异：没提交搜索间隔时要继承默认规则，事件载荷不再带空的 `search_interval`。
        let unset = r#""search_interval": null, "#;
        let want: Value = localize(&scenario["tables"]);
        let want = serde_json::from_str(&want.to_string().replace(&unset.replace('"', "\\\""), ""))
            .unwrap();
        let got = masked(&rows);
        compare_tables(name, &want, &got, &mut failures);
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// 刷新接口的参数、权限与响应；未登录不启动任务，查询参数不能冒充定时触发。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_refresh_api_matches_python_contract() {
    let path = contract_path("subscribe_refresh/api.json");
    let refresh: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let harness = Harness::new("subscribe_refresh_http", &contract(), true).await;
    let exchanges = refresh["exchanges"].as_array().unwrap();
    assert_eq!(exchanges.len(), 24);
    for exchange in exchanges {
        let starts = exchange["calls"].as_array().unwrap().len();
        let (reply, calls) = harness.request(&exchange["request"], starts).await;
        for part in ["status", "json"] {
            assert_eq!(
                reply[part], exchange["response"][part],
                "{}",
                exchange["request"]
            );
        }
        assert_eq!(json!(calls), exchange["calls"], "{}", exchange["request"]);
    }
    for method in ["GET", "POST"] {
        let request = json!({"method": method, "path": "/subscribe/refresh"});
        let (reply, calls) = harness.request(&request, 0).await;
        assert_eq!(reply["status"], 401, "{reply}");
        assert!(calls.is_empty());
    }
}

/// 收集全部级别的日志与作用域字段。
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<String>>);

impl tracing::field::Visit for Captured {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        writeln!(self.0.lock().unwrap(), "{field}={value:?}").unwrap();
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        event.record(&mut self.clone());
    }

    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        _: &tracing::Id,
        _: Context<'_, S>,
    ) {
        attributes.record(&mut self.clone());
    }
}

fn seerr(authorization: &str, media_id: i64) -> Value {
    json!({
        "method": "POST",
        "path": "/subscribe/seerr",
        "authorization": authorization,
        "body": {
            "notification_type": "MEDIA_APPROVED",
            "subject": "请求标题",
            "media": {"media_type": "movie", "tmdbId": media_id},
            "request": {"requestedBy_username": "seerr-user"},
        },
    })
}

/// Seerr 令牌鉴权不放宽；日志与响应不带凭据。单线程运行时使后台任务的日志也落在同一订阅器。
#[tokio::test]
async fn seerr_authorization_is_strict_and_credentials_stay_out_of_logs() {
    let contract = contract();
    let harness = Harness::new("subscribe_seerr_auth", &contract, true).await;
    harness.begin(&json!({})).await;
    let captured = Captured::default();
    let subscriber = tracing_subscriber::registry().with(captured.clone());
    // 进程级日志层：否则并行用例的线程先走到日志点时，`tracing` 会把它缓存成关闭，这里就收不到
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
    let _guard = tracing::subscriber::set_default(subscriber);

    let wrong = "wrong-token-9876543210";
    let session = harness.tokens["admin"].as_str().unwrap().to_owned();
    let bearer = format!("Bearer {API_KEY}");
    let padded = format!("{API_KEY}x");
    let mut replies = String::new();
    for given in [wrong, &session, &bearer, &padded, &API_KEY[1..]] {
        let (reply, calls) = harness.request(&seerr(given, 200), 0).await;
        assert_eq!(reply["status"], 401, "{reply}");
        assert_eq!(reply["headers"]["www-authenticate"], "Bearer");
        assert!(calls.is_empty(), "{calls:?}");
        replies.push_str(&reply.to_string());
    }
    // 令牌放在查询参数、X-API-KEY 头或重复的请求头里都不算数
    for (uri, headers) in [
        (
            format!("/api/v1/subscribe/seerr?token={API_KEY}&apikey={API_KEY}"),
            vec![],
        ),
        (
            "/api/v1/subscribe/seerr".to_owned(),
            vec![("x-api-key", API_KEY)],
        ),
        (
            "/api/v1/subscribe/seerr".to_owned(),
            vec![("authorization", wrong), ("authorization", API_KEY)],
        ),
    ] {
        let mut request = Request::post(uri);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let body = Body::from(seerr("", 200)["body"].to_string());
        let reply = send(&harness.app, request.body(body).unwrap()).await;
        assert_eq!(reply["status"], 401, "{reply}");
        replies.push_str(&reply.to_string());
    }
    assert_eq!(harness.owners().await, []);

    // 识别失败的后台任务会记日志；成功的写入订阅
    let failing = json!({"media": {"themoviedb:201": "error"}});
    harness.fakes.begin(&failing);
    let (reply, _) = harness.request(&seerr(API_KEY, 201), 0).await;
    replies.push_str(&reply.to_string());
    let (reply, _) = harness.request(&seerr(API_KEY, 200), 0).await;
    assert_eq!(reply["json"]["success"], true);
    replies.push_str(&reply.to_string());
    assert_eq!(harness.owners().await.len(), 1);

    // 未配置令牌时一律拒绝，空的请求头也不行
    for token in [None, Some(String::new())] {
        {
            let mut settings = harness.settings.write().unwrap();
            let mut values = settings.values().clone();
            values.api_token = token;
            let env = settings.environment().clone();
            *settings = Settings::from_values(env, values);
        }
        for given in ["", API_KEY] {
            let (reply, _) = harness.request(&seerr(given, 201), 0).await;
            assert_eq!(reply["status"], 401, "{reply}");
        }
    }
    assert_eq!(harness.owners().await.len(), 1);

    let logs = captured.0.lock().unwrap().clone();
    assert!(logs.contains("Seerr 通知添加订阅失败"), "{logs}");
    let jwt = session.trim_start_matches("Bearer ");
    for secret in [API_KEY, wrong, jwt, PASSWORD] {
        assert!(!logs.contains(secret), "日志含有凭据");
        assert!(!replies.contains(secret), "响应含有凭据");
    }
}

/// 唯一的超级用户停用后，正确的令牌也不能新增订阅。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seerr_requires_an_active_superuser() {
    let contract = contract();
    let harness = Harness::new("subscribe_seerr_superuser", &contract, true).await;
    harness.begin(&json!({})).await;
    sqlx::query("UPDATE \"user\" SET is_active = false WHERE name = 'admin'")
        .execute(&harness.pool)
        .await
        .unwrap();
    let (reply, calls) = harness.request(&seerr(API_KEY, 200), 0).await;
    let status = reply["status"].as_u64().unwrap();
    assert!((400..500).contains(&status), "{reply}");
    assert!(calls.is_empty());
    assert_eq!(harness.owners().await, []);
}

/// 普通用户新增的订阅只归自己，请求体冒充他人不起作用；未登录与普通用户不能启动检查。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ownership_and_permissions_come_from_the_session() {
    let contract = contract();
    let harness = Harness::new("subscribe_create_owner", &contract, true).await;
    harness.begin(&json!({})).await;
    for (user, username) in [("user", json!("admin")), ("other", json!("user"))] {
        let body = json!({"name": "电影甲", "type": "电影", "media_source": "themoviedb",
                          "media_id": "200", "username": username, "owner_scope": false,
                          "userid": 1});
        let request = json!({"method": "POST", "path": "/subscribe/", "user": user, "body": body});
        let (reply, calls) = harness.request(&request, 0).await;
        assert_eq!(reply["json"]["message"], "新增订阅成功", "{reply}");
        let message = calls.iter().find(|call| call[0] == "message").unwrap();
        let message: Value = serde_json::from_str(message[1].as_str().unwrap()).unwrap();
        assert_eq!(message["username"], user);
        assert_eq!(message["userid"], Value::Null);
    }
    let owner = |name: &str| ("电影甲".to_owned(), Some(name.to_owned()));
    assert_eq!(harness.owners().await, [owner("user"), owner("other")]);

    for method in ["GET", "POST"] {
        let request = json!({"method": method, "path": "/subscribe/check", "user": "user"});
        let (reply, calls) = harness.request(&request, 0).await;
        assert_eq!(reply["json"]["success"], false);
        assert!(calls.is_empty());
        for path in ["/subscribe/check", "/subscribe/"] {
            let request = json!({"method": method, "path": path, "body": {"name": "电影甲"}});
            let (reply, calls) = harness.request(&request, 0).await;
            assert!(
                [401, 403].contains(&reply["status"].as_u64().unwrap()),
                "{reply}"
            );
            assert!(calls.is_empty());
        }
    }
    // 被拒绝的请求没有在稍后启动任务
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(harness.fakes.take().is_empty());
}

/// 媒体识别尚未注入时返回 503，不写入订阅。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creation_is_unavailable_without_media_recognition() {
    let contract = contract();
    let harness = Harness::new("subscribe_create_nomedia", &contract, false).await;
    harness.begin(&json!({})).await;
    let create = json!({"method": "POST", "path": "/subscribe/", "user": "admin",
                        "body": {"name": "电影甲"}});
    for request in [create, seerr(API_KEY, 200)] {
        let (reply, _) = harness.request(&request, 0).await;
        assert_eq!(reply["status"], 503, "{reply}");
    }
    assert_eq!(harness.owners().await, []);
}

/// 没提交搜索间隔时继承默认规则；显式的空值跟随系统设置，默认规则里的非法值不写入。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_interval_defaults_to_the_rule() {
    let contract = contract();
    let harness = Harness::new("subscribe_create_interval", &contract, true).await;
    for (rule, submitted, expected) in [
        (json!(12), None, Some(12)),
        (json!(12), Some(json!(null)), None),
        (json!(12), Some(json!(6)), Some(6)),
        (json!(0), None, None),
        (json!("12"), None, None),
    ] {
        let config = json!({"DefaultMovieSubscribeConfig": {"search_interval": rule}});
        harness.begin(&json!({"config": config})).await;
        let mut body = json!({"name": "电影甲", "type": "电影", "media_source": "themoviedb",
                              "media_id": "200"});
        if let Some(value) = &submitted {
            body["search_interval"] = value.clone();
        }
        let request =
            json!({"method": "POST", "path": "/subscribe/", "user": "admin", "body": body});
        let (reply, _) = harness.request(&request, 0).await;
        assert_eq!(reply["json"]["success"], true, "{reply}");
        let saved: Option<i32> = sqlx::query_scalar("SELECT search_interval FROM subscribe")
            .fetch_one(&harness.pool)
            .await
            .unwrap();
        assert_eq!(saved, expected, "{rule} {submitted:?}");
    }
}
