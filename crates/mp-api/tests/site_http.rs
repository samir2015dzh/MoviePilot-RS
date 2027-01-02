//! `/api/v1/site/*` 的契约回放（工单 #60）。
//!
//! `contracts/site/api.json` 由 `scripts/export_site_contract.py` 在 Python 版上导出：每个场景先清空四张站点表并
//! 执行种子 SQL、写入场景的系统配置（`RssSites`），认证等级取场景的 `auth_level`，新增站点用的索引定义取契约
//! `indexers`（合成数据，不含任何真实站点定义）。这里在临时库上建同名用户（权限相同）、做相同准备，逐项比较
//! 状态码、集合响应头、响应体与提交后发布的站点事件，场景结束后比较四张表的行原文。`Site.lst_mod_date` 的模型
//! 默认值在 Python 版是导入时间，契约里写成 `<import-time>`；这里只要求对应行有值。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use mp_api::{AppState, Health, SiteEventSink};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_site::{SiteEvent, SiteIndexerCatalog};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const IMPORT_TIME: &str = "<import-time>";
const TABLES: [&str; 4] = ["site", "siteicon", "sitestatistic", "siteuserdata"];
const HEADERS: [&str; 4] = ["x-total-count", "x-result-count", "x-page", "x-page-size"];

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/site/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("mp-api-site-{}", std::process::id()));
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

/// 契约里的合成索引定义。
#[derive(Debug)]
struct ContractCatalog(Map<String, Value>);

impl SiteIndexerCatalog for ContractCatalog {
    fn indexer<'a>(
        &'a self,
        domain: &'a str,
    ) -> mp_site::mutation::BoxFuture<'a, Option<Map<String, Value>>> {
        let found = self.0.get(domain).and_then(Value::as_object).cloned();
        Box::pin(async move { found })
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

async fn execute(pool: &PgPool, sql: String) {
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

/// 四张表的行原文（列按序号顺序，值取 `::text`）。
async fn snapshot(pool: &PgPool) -> Map<String, Value> {
    let mut out = Map::new();
    for table in TABLES {
        let names: Vec<String> = support::contract_columns(pool, table).await;
        let select = names
            .iter()
            .map(|n| format!("\"{n}\"::text"))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {select} FROM {table} ORDER BY id"
        )))
        .fetch_all(pool)
        .await
        .unwrap();
        let rows: Vec<Value> = rows
            .iter()
            .map(|row| {
                let mut object = Map::new();
                for (i, name) in names.iter().enumerate() {
                    let value: Option<String> = row.try_get(i).unwrap();
                    object.insert(name.clone(), value.map_or(Value::Null, Value::String));
                }
                Value::Object(object)
            })
            .collect();
        out.insert(table.to_owned(), Value::Array(rows));
    }
    out
}

struct Harness {
    _db: TestDb,
    _sandbox: TempDir,
    pool: PgPool,
    app: Router,
    tokens: Map<String, Value>,
    auth_level: Arc<AtomicI64>,
    events: Arc<Mutex<Vec<Value>>>,
}

impl Harness {
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("site_http").await;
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
        let auth_level = Arc::new(AtomicI64::new(1));
        let level = Arc::clone(&auth_level);
        let service = Arc::new(
            AuthService::new(pool.clone(), Arc::new(RwLock::new(settings)))
                .with_auth_level(Arc::new(move || level.load(Ordering::SeqCst))),
        );
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        state.set_site_catalog(Arc::new(ContractCatalog(
            contract["indexers"].as_object().unwrap().clone(),
        )));
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        state.set_site_event_sink(SiteEventSink(Arc::new(move |event: &SiteEvent| {
            let (kind, data) = match event {
                SiteEvent::Updated(data) => ("site.updated", data),
                SiteEvent::Deleted(data) => ("site.deleted", data),
            };
            sink.lock()
                .unwrap()
                .push(json!({"data": data, "event": kind}));
        })));
        let app = mp_api::router(state);
        let reply = send(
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
            auth_level,
            events,
        }
    }

    async fn prepare(&self, scenario: &Value) {
        for table in TABLES {
            execute(&self.pool, format!("TRUNCATE {table} RESTART IDENTITY")).await;
        }
        for statement in scenario["seed"].as_array().unwrap() {
            execute(&self.pool, statement.as_str().unwrap().to_owned()).await;
        }
        execute(
            &self.pool,
            "DELETE FROM systemconfig WHERE key = 'RssSites'".to_owned(),
        )
        .await;
        for (key, value) in scenario["system_config"].as_object().unwrap() {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
                .bind(key)
                .bind(value.to_string())
                .execute(&self.pool)
                .await
                .unwrap();
        }
        self.auth_level
            .store(scenario["auth_level"].as_i64().unwrap(), Ordering::SeqCst);
    }

    async fn request(&self, request: &Value) -> (Value, Vec<Value>) {
        self.events.lock().unwrap().clear();
        let mut uri = format!("/api/v1{}", request["path"].as_str().unwrap());
        if let Some(query) = request.get("query").and_then(Value::as_object) {
            let mut out = form_urlencoded::Serializer::new(String::new());
            for (key, value) in query {
                out.append_pair(key, value.as_str().unwrap());
            }
            uri = format!("{uri}?{}", out.finish());
        }
        // 有意差异：按域名查站点、看站点统计要有管理权限。
        let user = match (
            request["path"].as_str().unwrap(),
            request["user"].as_str().unwrap(),
        ) {
            (path, "viewer")
                if path.starts_with("/site/domain/") || path.starts_with("/site/statistic") =>
            {
                "manager"
            }
            (_, user) => user,
        };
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
        let reply = send(&self.app, builder.body(body).unwrap()).await;
        let body: Value = serde_json::from_slice(&reply.bytes)
            .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&reply.bytes)}));
        let response = json!({
            "status": reply.status.as_u16(),
            "headers": Value::Object(reply.headers),
            "json": body,
        });
        let events = self.events.lock().unwrap().clone();
        (response, events)
    }
}

#[tokio::test]
async fn site_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let mut failures = Vec::new();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        harness.prepare(scenario).await;
        for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
            let request = &exchange["request"];
            let (actual, events) = harness.request(request).await;
            let expected = &exchange["response"];
            let want = json!({
                "status": expected["status"],
                "headers": expected["headers"],
                "json": expected["json"],
            });
            if actual != want {
                failures.push(format!(
                    "{name}#{index} {} {} {}\n  期望 {want}\n  实际 {actual}",
                    request["method"].as_str().unwrap(),
                    request["path"].as_str().unwrap(),
                    request
                        .get("body")
                        .or(request.get("raw"))
                        .unwrap_or(&Value::Null),
                ));
            }
            if Value::Array(events.clone()) != exchange["events"] {
                failures.push(format!(
                    "{name}#{index} 事件：期望 {}，实际 {}",
                    exchange["events"],
                    Value::Array(events)
                ));
            }
        }
        let tables = snapshot(&harness.pool).await;
        for table in TABLES {
            let expected = scenario["tables"][table].as_array().unwrap();
            let actual = tables[table].as_array().unwrap();
            if expected.len() != actual.len() {
                failures.push(format!(
                    "{name} 表 {table} 行数：期望 {}，实际 {}\n  期望 {}\n  实际 {}",
                    expected.len(),
                    actual.len(),
                    Value::Array(expected.clone()),
                    Value::Array(actual.clone())
                ));
                continue;
            }
            for (want, got) in expected.iter().zip(actual) {
                for (column, value) in want.as_object().unwrap() {
                    let got_value = got.get(column).unwrap_or(&Value::Null);
                    let same = if value == IMPORT_TIME {
                        !got_value.is_null()
                    } else {
                        got_value == value
                    };
                    if !same {
                        failures.push(format!(
                            "{name} 表 {table} id={} 列 {column}：期望 {value}，实际 {got_value}",
                            want["id"]
                        ));
                    }
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}
