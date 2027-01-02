//! 批次接口与订阅列表执行状态的契约回放（工单 #75）。
//!
//! `contracts/subscribe_execution/api.json` 由 `scripts/export_subscribe_execution_contract.py` 在 Python 版上导出：
//! 每个场景清空执行队列的四张表并执行种子 SQL，再以三个用户依次发请求。这里在临时库上建同名用户（权限相同）、
//! 注入固定时钟，执行状态与取消都走缺省装配的 `PostgreSQL` 实现，逐项比较状态码、集合响应头与响应体，
//! 场景结束后比较四张表全部列的 `::text` 原文。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-subscribe-queue/tests/common/mod.rs"]
mod common;
#[path = "../../mp-db/tests/support/mod.rs"]
mod test_db;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use mp_api::subscriptions::SubscriptionRuntime;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_runtime::clock::ManualClock;
use mp_runtime::event::EventBus;
use mp_subscribe::SubscriptionIdentity;
use mp_subscribe::lookup::{BoxFuture, IdentityProjector, ProjectedIdentity};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use test_db::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const API_KEY: &str = "test-api-key-0123456789";
const HEADERS: [&str; 4] = ["x-total-count", "x-result-count", "x-page", "x-page-size"];

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let name = format!("mp-api-execution-{label}-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 种子订阅都是无需投影的主媒体源。
struct NoProjection;

impl IdentityProjector for NoProjection {
    fn project<'a>(
        &'a self,
        _identity: &'a SubscriptionIdentity,
    ) -> BoxFuture<'a, Result<Option<ProjectedIdentity>, String>> {
        Box::pin(async { Ok(None) })
    }
}

struct Reply {
    status: StatusCode,
    headers: Map<String, Value>,
    bytes: Vec<u8>,
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let mut headers = Map::new();
    for name in HEADERS {
        if let Some(value) = response.headers().get(name) {
            headers.insert(name.to_owned(), json!(value.to_str().unwrap()));
        }
    }
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Reply {
        status,
        headers,
        bytes,
    }
}

async fn login(app: &Router, username: &str) -> String {
    let reply = send(
        app,
        Request::post("/api/v1/login/access-token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "username={username}&password={PASSWORD}"
            )))
            .unwrap(),
    )
    .await;
    let body: Value = serde_json::from_slice(&reply.bytes).unwrap_or(Value::Null);
    assert_eq!(reply.status, StatusCode::OK, "{username}: {body}");
    format!("Bearer {}", body["access_token"].as_str().unwrap())
}

struct Harness {
    _db: TestDb,
    _sandbox: TempDir,
    pool: PgPool,
    app: Router,
    tokens: Map<String, Value>,
}

impl Harness {
    /// `bus` 为 `None` 时注入契约的固定时钟，否则是正式服务的缺省装配。
    async fn new(label: &str, contract: &Value, bus: Option<EventBus>) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new(label);
        let root = sandbox.0.display().to_string();
        for dir in ["config", "secrets", "public"] {
            std::fs::create_dir_all(sandbox.0.join(dir)).unwrap();
        }
        let env = Environment::new([
            ("CONFIG_DIR".to_owned(), format!("{root}/config")),
            (
                "MOVIEPILOT_SECRETS_DIR".to_owned(),
                format!("{root}/secrets"),
            ),
            ("HOME".to_owned(), root.clone()),
        ]);
        let settings = Settings::load_with(
            env,
            vec![(
                "FRONTEND_PATH".to_owned(),
                PyValue::str(format!("{root}/public")),
            )],
        )
        .unwrap();
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        match bus {
            Some(bus) => state.set_event_bus(bus),
            None => state.set_subscriptions(SubscriptionRuntime {
                clock: Arc::new(ManualClock::new(
                    contract["start"].as_str().unwrap().parse().unwrap(),
                )),
                projector: Arc::new(NoProjection),
                execution: None,
                publish: Some(Arc::new(|_, _| Ok(()))),
                ..SubscriptionRuntime::default()
            }),
        }
        let app = mp_api::router(state);
        let reply = send(
            &app,
            Request::post("/api/v1/login/initialization")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": API_KEY})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        let mut principals: Vec<&Value> = contract["principals"]
            .as_object()
            .unwrap()
            .values()
            .collect();
        principals.sort_by_key(|p| p["id"].as_i64().unwrap());
        for principal in principals.iter().filter(|p| p["name"] != "admin") {
            let id: i32 = sqlx::query_scalar(
                "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                 is_superuser, is_otp, permissions, settings, notification_identity) \
                 SELECT $1, 'local', NULL, hashed_password, true, $2, false, (CAST($3 AS jsonb) || '{\"search\": true, \"subscribe\": true}')::json, \
                 NULL, $1 FROM \"user\" WHERE name = 'admin' RETURNING id",
            )
            .bind(principal["name"].as_str().unwrap())
            .bind(principal["is_superuser"].as_bool().unwrap())
            .bind(principal["permissions"].to_string())
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(i64::from(id), principal["id"].as_i64().unwrap());
        }
        let mut tokens = Map::new();
        for principal in principals {
            let name = principal["name"].as_str().unwrap();
            tokens.insert(name.to_owned(), json!(login(&app, name).await));
        }
        Self {
            _db: db,
            _sandbox: sandbox,
            pool,
            app,
            tokens,
        }
    }

    async fn request(&self, request: &Value) -> Value {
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
        if request["path"] == "/subscribe/list" {
            builder = builder.header("x-api-key", API_KEY);
        }
        let reply = send(&self.app, builder.body(Body::empty()).unwrap()).await;
        let body: Value = serde_json::from_slice(&reply.bytes)
            .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&reply.bytes)}));
        json!({
            "status": reply.status.as_u16(),
            "headers": Value::Object(reply.headers),
            "json": body,
        })
    }
}

fn seed(scenario: &Value) -> &[Value] {
    scenario["seed"].as_array().unwrap()
}

#[tokio::test]
async fn execution_api_matches_python_contract() {
    let contract = common::contract("api.json");
    let harness = Harness::new("execution_http", &contract, None).await;
    let mut failures = Vec::new();
    let mut count = 0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        common::reset(&harness.pool, seed(scenario)).await;
        for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
            let got = harness.request(&exchange["request"]).await;
            if got != exchange["response"] {
                failures.push(format!(
                    "{name}#{index} {}\n  期望 {}\n  实际 {got}",
                    exchange["request"], exchange["response"]
                ));
            }
            count += 1;
        }
        let tables = common::tables(&harness.pool).await;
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
    assert_eq!(json!(count), contract["meta"]["exchanges"]);
}

/// 正式服务的缺省装配：不注入任何替身时，列表、批次与取消直接读写数据库；未登录一律拒绝。
#[tokio::test]
async fn default_runtime_serves_batches_from_the_database() {
    let contract = common::contract("api.json");
    let harness = Harness::new("execution_http_default", &contract, Some(EventBus::new())).await;
    let scenarios = contract["scenarios"].as_array().unwrap();
    for name in ["read_batch", "subscription_list_status"] {
        let scenario = scenarios.iter().find(|s| s["name"] == name).unwrap();
        common::reset(&harness.pool, seed(scenario)).await;
        for exchange in scenario["exchanges"].as_array().unwrap() {
            let got = harness.request(&exchange["request"]).await;
            assert_eq!(got, exchange["response"], "{}", exchange["request"]);
        }
    }
    let anonymous = harness
        .request(&json!({"method": "GET", "path": "/subscribe/"}))
        .await;
    assert_ne!(anonymous["status"], 200);
    let batches = "/subscribe/execution/batches";
    for (method, path) in [
        ("GET", batches.to_owned()),
        ("GET", format!("{batches}/b1")),
        ("PUT", format!("{batches}/b1/cancel")),
    ] {
        let request = json!({"method": method, "path": path});
        assert_eq!(harness.request(&request).await, anonymous, "{request}");
    }
    let cancel = json!({"method": "PUT", "path": format!("{batches}/b6/cancel"), "user": "admin"});
    assert_eq!(harness.request(&cancel).await["json"]["success"], true);
    let state: String =
        sqlx::query_scalar("SELECT state FROM subscriptionsearchbatch WHERE batch_id = 'b6'")
            .fetch_one(&harness.pool)
            .await
            .unwrap();
    assert_eq!(state, "queued");
}
