//! 手动搜索接口的契约回放（工单 #82）。
//!
//! `contracts/subscribe_search/api.json` 由 `scripts/export_subscribe_search_contract.py` 在 Python 版上导出：每个场景
//! 清空执行队列与订阅并执行种子 SQL，再依次发请求。这里注入固定时钟和只记录启动参数的 `subscribe_search_queue`，
//! 逐项比较状态码、响应体与任务的启动参数，场景结束后比较执行队列的四张表。契约之外另验证未登录与停用账号不能搜索。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-subscribe-queue/tests/common/mod.rs"]
mod common;
#[path = "../../mp-db/tests/support/mod.rs"]
mod test_db;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use http_body_util::BodyExt;
use mp_api::subscriptions::SubscriptionRuntime;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_runtime::clock::{ManualClock, SystemClock};
use mp_runtime::progress::ProgressStore;
use mp_runtime::scheduler::{CatalogEntry, JobFn, JobSpec, Scheduler, SchedulerConfig};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use test_db::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const API_KEY: &str = "test-api-key-0123456789";
/// 后台启动定时任务的等待上限；正常在毫秒级完成。
const PATIENCE: Duration = Duration::from_secs(30);

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/subscribe_search/api.json");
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
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&bytes)}));
    json!({"status": status, "json": body})
}

/// 登记只记录启动参数的 `subscribe_search_queue`。
async fn scheduler(settings: &Settings, started: &Arc<Mutex<Vec<Value>>>) -> Scheduler {
    let scheduler = Scheduler::new(
        SchedulerConfig::from_settings(settings),
        Arc::new(SystemClock),
        ProgressStore::new(),
    );
    let started = Arc::clone(started);
    let id = "subscribe_search_queue";
    let func = JobFn::blocking(move |ctx| {
        started.lock().unwrap().push(json!([id, ctx.kwargs]));
        Ok(())
    });
    let entry = CatalogEntry::unscheduled(JobSpec::new(id, id, func, "test"));
    scheduler.add_catalog(Arc::new(move |_config| vec![entry.clone()]));
    scheduler.init().await.unwrap();
    scheduler
}

struct Harness {
    _db: TestDb,
    _sandbox: TempDir,
    pool: PgPool,
    app: Router,
    tokens: Map<String, Value>,
    started: Arc<Mutex<Vec<Value>>>,
}

impl Harness {
    async fn new(label: &str, contract: &Value) -> Self {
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
        let settings = Settings::load_with(
            Environment::new(env.map(|(name, value)| (name.to_owned(), value))),
            vec![(
                "FRONTEND_PATH".to_owned(),
                PyValue::str(format!("{root}/public")),
            )],
        )
        .unwrap();
        let started = Arc::<Mutex<Vec<Value>>>::default();
        let scheduler = scheduler(&settings, &started).await;
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(service);
        state.set_scheduler(scheduler);
        state.set_subscriptions(SubscriptionRuntime {
            clock: Arc::new(ManualClock::new(
                contract["start"].as_str().unwrap().parse().unwrap(),
            )),
            publish: Some(Arc::new(|_, _| Ok(()))),
            ..SubscriptionRuntime::default()
        });
        let app = mp_api::router(state);
        let body = json!({"username": "admin", "password": PASSWORD,
                          "confirm_password": PASSWORD, "api_key": API_KEY});
        let request = Request::post("/api/v1/login/initialization")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        assert_eq!(send(&app, request).await["status"], 200);
        let mut tokens = Map::new();
        for name in ["admin", "user", "other"] {
            if name != "admin" {
                sqlx::query(
                    "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                     is_superuser, is_otp, permissions, settings, notification_identity) \
                     SELECT $1, 'local', NULL, hashed_password, true, false, false, '{\"search\": true, \"subscribe\": true}'::json, \
                     NULL, $1 FROM \"user\" WHERE name = 'admin'",
                )
                .bind(name)
                .execute(&pool)
                .await
                .unwrap();
            }
            let request = Request::post("/api/v1/login/access-token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("username={name}&password={PASSWORD}")))
                .unwrap();
            let reply = send(&app, request).await;
            assert_eq!(reply["status"], 200, "{name}: {reply}");
            let token = reply["json"]["access_token"].as_str().unwrap();
            tokens.insert(name.to_owned(), json!(format!("Bearer {token}")));
        }
        Self {
            _db: db,
            _sandbox: sandbox,
            pool,
            app,
            tokens,
            started,
        }
    }

    /// 发一个请求；`starts` 为应启动的定时任务数。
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
        if let Some(user) = request["user"].as_str() {
            builder = builder.header("authorization", self.tokens[user].as_str().unwrap());
        }
        let reply = send(&self.app, builder.body(Body::empty()).unwrap()).await;
        let deadline = Instant::now() + PATIENCE;
        while self.started.lock().unwrap().len() < starts {
            assert!(
                Instant::now() < deadline,
                "没有启动搜索：{request} -> {reply}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let started = std::mem::take(&mut *self.started.lock().unwrap());
        (reply, started)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new("subscribe_search_http", &contract).await;
    let (mut failures, mut count) = (Vec::new(), 0);
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        common::reset(&harness.pool, scenario["seed"].as_array().unwrap()).await;
        let mut mask = common::Mask::default();
        for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
            let starts = exchange["started"].as_array().unwrap().len();
            let (reply, started) = harness.request(&exchange["request"], starts).await;
            mask.learn(&common::tables(&harness.pool).await);
            let got = json!({"request": exchange["request"], "started": started, "response": mask.apply(&reply)});
            if &got != exchange {
                failures.push(format!("{name}#{index}\n  期望 {exchange}\n  实际 {got}"));
            }
            count += 1;
        }
        let tables = mask.apply(&common::tables(&harness.pool).await);
        for table in common::TABLES {
            let (want, got) = (&scenario["tables"][table], &tables[table]);
            if want != got {
                failures.push(format!("{name} 表 {table}\n  期望 {want}\n  实际 {got}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(json!(count), contract["meta"]["items"]["exchanges"]);
}

/// 未登录或已停用的账号不能搜索，也不写队列、不启动任务。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_requires_an_active_account() {
    let contract = contract();
    let harness = Harness::new("subscribe_search_guard", &contract).await;
    let seed = contract["scenarios"][0]["seed"].as_array().unwrap();
    common::reset(&harness.pool, seed).await;
    sqlx::query("UPDATE \"user\" SET is_active = false WHERE name = 'user'")
        .execute(&harness.pool)
        .await
        .unwrap();
    for method in ["GET", "POST"] {
        for path in ["/subscribe/search", "/subscribe/search/2"] {
            for user in [None, Some("user")] {
                let request = json!({"method": method, "path": path, "user": user});
                let (reply, started) = harness.request(&request, 0).await;
                let status = reply["status"].as_u64().unwrap();
                assert!((400..500).contains(&status), "{request} -> {reply}");
                assert_eq!(started, Vec::<Value>::new());
            }
        }
    }
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM subscriptionsearchtask")
        .fetch_one(&harness.pool)
        .await
        .unwrap();
    assert_eq!(queued, 0);
}
