//! 人工复核接口与 `POST /transfer/manual/history` 的契约回放（工单 #47）。
//!
//! `contracts/transfer_execution/api.json` 由 `scripts/export_transfer_execution_contract.py` 在 Python 版上导出：
//! 每组先经执行仓储建出待复核任务（或写入整理历史），记录请求前的四张表（`seed`），再按 `x-contract-user`
//! 指定的主体依次发请求。这里在临时库上建同名用户（权限相同）、按 `seed` 原样写回表行，时钟固定为契约时刻
//! （Asia/Shanghai），逐项比较状态码与响应体，最后比较表行。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_api::{AppState, Health, HistoryRuntime};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_history::{FailedRetryCache, HistoryClock};
use mp_runtime::clock::ManualClock;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const TABLES: [&str; 4] = [
    "transferpending",
    "transferexecutionstep",
    "transferhistory",
    "transfersettlementreceipt",
];

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/transfer_execution/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("mp-api-review-{}", std::process::id()));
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

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&bytes)}));
    (status, body)
}

async fn execute(pool: &PgPool, sql: String) {
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

/// 清空四张表后按导出时的行原样写回，并把序列推进到最大主键之后。
async fn seed(pool: &PgPool, seed: &Value) {
    for table in TABLES {
        execute(pool, format!("DELETE FROM {table}")).await;
        execute(
            pool,
            format!("SELECT setval(pg_get_serial_sequence('{table}', 'id'), 1, false)"),
        )
        .await;
    }
    for table in TABLES {
        let rows = seed[table].as_array().unwrap();
        for row in rows {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {table} SELECT * FROM json_populate_record(NULL::{table}, $1::json)"
            )))
            .bind(row.to_string())
            .execute(pool)
            .await
            .unwrap();
        }
        if !rows.is_empty() {
            execute(
                pool,
                format!(
                    "SELECT setval(pg_get_serial_sequence('{table}', 'id'), (SELECT max(id) FROM {table}))"
                ),
            )
            .await;
        }
    }
}

/// `_tables`：四张表全部行（步骤按序号、其余按主键排序）。
async fn tables(pool: &PgPool) -> Value {
    let mut out = Map::new();
    for table in TABLES {
        let order = if table == "transferexecutionstep" {
            "t.ordinal"
        } else {
            "t.id"
        };
        let columns = support::contract_columns(pool, table).await.join(", ");
        let raw: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT coalesce(json_agg(t ORDER BY {order}), '[]')::text FROM (SELECT {columns} FROM {table}) t"
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        out.insert(table.to_owned(), serde_json::from_str(&raw).unwrap());
    }
    Value::Object(out)
}

/// 登录并返回 `Authorization` 头。
async fn login(app: &Router, name: &str) -> String {
    let (status, body) = send(
        app,
        Request::post("/api/v1/login/access-token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("username={name}&password={PASSWORD}")))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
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
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("transfer_review_http").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new();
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
        let clock = &contract["meta"]["clock"];
        let now: Timestamp = clock["utc"].as_str().unwrap().parse().unwrap();
        let tz = TimeZone::get(clock["timezone"].as_str().unwrap()).unwrap();
        state.set_history(HistoryRuntime {
            clock: HistoryClock::new(Arc::new(ManualClock::new(now)), tz),
            retry_cache: Box::leak(Box::new(FailedRetryCache::new())),
        });
        let app = mp_api::router(state);
        let (status, _) = send(
            &app,
            Request::post("/api/v1/login/initialization")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": "test-api-key-0123456789"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // 其余主体按契约主键顺序建立，权限相同。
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
                 SELECT $1, 'local', NULL, hashed_password, true, $2, false, CAST($3 AS json), \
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
        execute(
            &pool,
            "DELETE FROM systemconfig WHERE key = 'Storages'".to_owned(),
        )
        .await;
        sqlx::query("INSERT INTO systemconfig (key, value) VALUES ('Storages', CAST($1 AS json))")
            .bind(contract["storages"].to_string())
            .execute(&pool)
            .await
            .unwrap();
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
        let user = request["user"].as_str().unwrap();
        let mut builder = Request::builder()
            .method(request["method"].as_str().unwrap())
            .uri(uri)
            .header("authorization", self.tokens[user].as_str().unwrap());
        let body = if let Some(raw) = request.get("raw").and_then(Value::as_str) {
            builder = builder.header("content-type", "application/json");
            Body::from(raw.to_owned())
        } else if let Some(body) = request.get("body") {
            builder = builder.header("content-type", "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        let (status, body) = send(&self.app, builder.body(body).unwrap()).await;
        json!({"status": status.as_u16(), "json": body})
    }
}

#[tokio::test]
async fn transfer_review_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let mut failures = Vec::new();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        seed(&harness.pool, &scenario["seed"]).await;
        assert_eq!(tables(&harness.pool).await, scenario["seed"], "{name} 种子");
        for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
            let request = &exchange["request"];
            let actual = harness.request(request).await;
            if actual != exchange["response"] {
                failures.push(format!(
                    "{name}#{index} {} {}\n  期望 {}\n  实际 {actual}",
                    request["method"].as_str().unwrap(),
                    request["path"].as_str().unwrap(),
                    exchange["response"]
                ));
            }
        }
        let actual = tables(&harness.pool).await;
        if actual != scenario["tables"] {
            failures.push(format!(
                "{name} 表行\n  期望 {}\n  实际 {actual}",
                scenario["tables"]
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
