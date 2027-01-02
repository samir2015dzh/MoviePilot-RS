//! 工单 #63 的站点接口契约回放：`GET|POST /site/auth`、`GET /site/supporting`、`GET /site/category/{site_id}`、
//! `GET|POST /site/reset`。
//!
//! `contracts/site_resource/api.json` 由 `scripts/export_site_resource_contract.py` 在 Python 版上导出：资源包换成
//! 合成的 `SitesHelper` 替身（认证站点、站点目录、索引定义都来自契约，不含任何真实站点定义）。这里给 Rust 版注入
//! 同样的替身，逐项比较状态码、集合响应头、响应体、`check_user` 的调用、站点事件与写入的系统配置，场景结束后比较
//! 站点表。重置站点后触发的 `cookiecloud` 任务由 `cookiecloud_http.rs` 比较。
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
use mp_resource::service::SitesApi;
use mp_resource::transport::BoxFuture;
use mp_site::SiteEvent;
use mp_sitebridge::BridgeError;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const IMPORT_TIME: &str = "<import-time>";
const TABLES: [&str; 1] = ["site"];
const HEADERS: [&str; 4] = ["x-total-count", "x-result-count", "x-page", "x-page-size"];

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/site_resource/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("mp-api-site-res-{}", std::process::id()));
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

/// 合成的 `SitesHelper`（同导出脚本的 `FakeSites`）。
#[derive(Debug)]
struct FakeSites {
    level: Arc<AtomicI64>,
    replies: Mutex<Vec<Value>>,
    calls: Mutex<Vec<Value>>,
    authsites: Value,
    indexsites: Value,
    indexers: Value,
}

impl SitesApi for FakeSites {
    fn auth_level(&self) -> BoxFuture<'_, Result<i64, BridgeError>> {
        Box::pin(async { Ok(self.level.load(Ordering::SeqCst)) })
    }
    fn authsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(async { Ok(self.authsites.clone()) })
    }
    fn indexsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(async { Ok(self.indexsites.clone()) })
    }
    fn indexer<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, Result<Value, BridgeError>> {
        Box::pin(async move {
            if self.level.load(Ordering::SeqCst) < 2 {
                return Ok(json!({}));
            }
            Ok(self
                .indexers
                .get(domain)
                .cloned()
                .unwrap_or_else(|| json!({})))
        })
    }
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, BridgeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn check<'a>(&'a self, _domain: &'a str) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(async { Ok((false, String::new())) })
    }
    fn check_user<'a>(
        &'a self,
        site: Option<&'a str>,
        params: Option<Value>,
    ) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(json!({"site": site, "params": params}));
            let reply = {
                let mut replies = self.replies.lock().unwrap();
                if replies.is_empty() {
                    json!([false, "无应答"])
                } else {
                    replies.remove(0)
                }
            };
            let ok = reply[0] == true;
            if ok {
                self.level.store(2, Ordering::SeqCst);
            }
            Ok((ok, reply[1].as_str().unwrap().to_owned()))
        })
    }
}

struct Harness {
    _db: TestDb,
    _sandbox: TempDir,
    pool: PgPool,
    app: Router,
    tokens: Map<String, Value>,
    sites: Arc<FakeSites>,
    events: Arc<Mutex<Vec<Value>>>,
}

impl Harness {
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("site_resource_http").await;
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
        let level = Arc::new(AtomicI64::new(1));
        let provider = Arc::clone(&level);
        let service = Arc::new(
            AuthService::new(pool.clone(), Arc::new(RwLock::new(settings)))
                .with_auth_level(Arc::new(move || provider.load(Ordering::SeqCst))),
        );
        let sites = Arc::new(FakeSites {
            level,
            replies: Mutex::default(),
            calls: Mutex::default(),
            authsites: contract["auth_sites"].clone(),
            indexsites: contract["indexsites"].clone(),
            indexers: contract["indexers"].clone(),
        });
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        state.set_sites_api(Arc::clone(&sites) as Arc<dyn SitesApi>);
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
            sqlx::query(
                "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                 is_superuser, is_otp, permissions, settings, notification_identity) \
                 SELECT $1, 'local', NULL, hashed_password, true, $2, false, (CAST($3 AS jsonb) || '{\"search\": true, \"subscribe\": true}')::json, \
                 NULL, $1 FROM \"user\" WHERE name = 'admin'",
            )
            .bind(principal["name"].as_str().unwrap())
            .bind(principal["is_superuser"].as_bool().unwrap())
            .bind(principal["permissions"].to_string())
            .execute(&pool)
            .await
            .unwrap();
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
            sites,
            events,
        }
    }

    async fn prepare(&self, scenario: &Value) {
        execute(&self.pool, "TRUNCATE site RESTART IDENTITY".to_owned()).await;
        for statement in scenario["seed"].as_array().unwrap() {
            execute(&self.pool, statement.as_str().unwrap().to_owned()).await;
        }
        for key in ["IndexerSites", "RssSites", "Other", "UserSiteAuthParams"] {
            sqlx::query("DELETE FROM systemconfig WHERE key = $1")
                .bind(key)
                .execute(&self.pool)
                .await
                .unwrap();
        }
        for (key, value) in scenario["system_config"].as_object().unwrap() {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
                .bind(key)
                .bind(value.to_string())
                .execute(&self.pool)
                .await
                .unwrap();
        }
        self.sites
            .level
            .store(scenario["auth_level"].as_i64().unwrap(), Ordering::SeqCst);
        *self.sites.replies.lock().unwrap() = scenario
            .get("check_user")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
    }

    async fn system_config(&self) -> Map<String, Value> {
        let rows = sqlx::query(
            "SELECT key, value::text AS value FROM systemconfig \
             WHERE key IN ('IndexerSites', 'RssSites', 'Other', 'UserSiteAuthParams')",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap();
        rows.iter()
            .map(|row| {
                let key: String = row.get("key");
                let value: Option<String> = row.get("value");
                (
                    key,
                    value.map_or(Value::Null, |v| serde_json::from_str(&v).unwrap()),
                )
            })
            .collect()
    }

    async fn request(&self, request: &Value) -> Value {
        self.events.lock().unwrap().clear();
        self.sites.calls.lock().unwrap().clear();
        let mut uri = format!("/api/v1{}", request["path"].as_str().unwrap());
        if let Some(query) = request.get("query").and_then(Value::as_object) {
            let mut out = form_urlencoded::Serializer::new(String::new());
            for (key, value) in query {
                out.append_pair(key, value.as_str().unwrap());
            }
            uri = format!("{uri}?{}", out.finish());
        }
        // 有意差异：认证参数只给超级管理员，站点分类要有管理权限。
        let user = match (
            request["path"].as_str().unwrap(),
            request["user"].as_str().unwrap(),
        ) {
            ("/site/auth", _) if request["method"] == "GET" => "admin",
            (path, "viewer") if path.starts_with("/site/category/") => "manager",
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
        json!({
            "status": reply.status.as_u16(),
            "headers": Value::Object(reply.headers),
            "json": body,
            "check_user": self.sites.calls.lock().unwrap().clone(),
            "events": self.events.lock().unwrap().clone(),
            "auth_level": self.sites.level.load(Ordering::SeqCst),
            "system_config": self.system_config().await,
        })
    }
}

#[tokio::test]
async fn site_resource_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let mut failures = Vec::new();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        harness.prepare(scenario).await;
        for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
            let request = &exchange["request"];
            let actual = harness.request(request).await;
            let expected = &exchange["response"];
            let want = json!({
                "status": expected["status"],
                "headers": expected["headers"],
                "json": expected["json"],
                "check_user": exchange["check_user"],
                "events": exchange["events"],
                "auth_level": exchange["auth_level"],
                "system_config": exchange["system_config"],
            });
            if actual != want {
                failures.push(format!(
                    "{name}#{index} {} {}\n  期望 {want}\n  实际 {actual}",
                    request["method"].as_str().unwrap(),
                    request["path"].as_str().unwrap(),
                ));
            }
        }
        let tables = snapshot(&harness.pool).await;
        let expected = scenario["sites"].as_array().unwrap();
        let actual = tables["site"].as_array().unwrap();
        if expected.len() != actual.len() {
            failures.push(format!(
                "{name} 站点表行数：期望 {}，实际 {}",
                expected.len(),
                actual.len()
            ));
            continue;
        }
        for (want, got) in expected.iter().zip(actual) {
            for (column, value) in want.as_object().unwrap() {
                let got_value = got.get(column).unwrap_or(&Value::Null);
                if value != IMPORT_TIME && got_value != value {
                    failures.push(format!(
                        "{name} 站点 id={} 列 {column}：期望 {value}，实际 {got_value}",
                        want["id"]
                    ));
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
