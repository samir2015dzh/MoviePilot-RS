//! 工单 #67 的站点接口契约回放：`GET /site/agent`、`/site/media/{media_type}`、`/site/test/{site_id}`、
//! `/site/resource/{site_id}`，以及工单 #68 的 `POST /site/userdata/{site_id}`。
//!
//! `contracts/site_access/api.json` 由 `scripts/export_site_access_contract.py` 在 Python 版上导出；资源包、站点 HTTP
//! 与浏览器换成与导出脚本相同的替身，逐项比较状态码、集合响应头、响应体、发出的站点请求与站点访问统计。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-site-access/tests/support/mod.rs"]
mod fakes;
#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use fakes::{FakeHttp, FakeSites};
use http_body_util::BodyExt;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_resource::service::SitesApi;
use mp_site::throttle::RequestRateLimiter;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const HEADERS: [&str; 4] = ["x-total-count", "x-result-count", "x-page", "x-page-size"];

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/site_access/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("mp-api-site-access-{}", std::process::id()));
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

struct Harness {
    _db: TestDb,
    _sandbox: TempDir,
    pool: PgPool,
    app: Router,
    tokens: Map<String, Value>,
    sites: Arc<FakeSites>,
    http: Arc<FakeHttp>,
}

impl Harness {
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("site_access_http").await;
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
        let sites = Arc::new(FakeSites::default());
        let http = Arc::new(FakeHttp::default());
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        state.set_sites_api(Arc::clone(&sites) as Arc<dyn SitesApi>);
        state.set_site_access(Arc::new(fakes::access(
            pool.clone(),
            Arc::clone(&http),
            Arc::clone(&sites),
            Arc::new(RequestRateLimiter::default()),
            fakes::settings(contract),
        )));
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
            http,
        }
    }

    async fn prepare(&self, contract: &Value, scenario: &Value) {
        execute(
            &self.pool,
            "TRUNCATE site, sitestatistic, siteuserdata RESTART IDENTITY".to_owned(),
        )
        .await;
        for statement in scenario["seed"].as_array().unwrap() {
            execute(&self.pool, statement.as_str().unwrap().to_owned()).await;
        }
        let indexers = scenario
            .get("indexers")
            .unwrap_or(&contract["indexers"])
            .as_object()
            .unwrap()
            .clone();
        *self.sites.list.lock().unwrap() = indexers.values().cloned().collect();
        *self.sites.indexers.lock().unwrap() = indexers;
        *self.http.replies.lock().unwrap() =
            scenario["replies"].as_array().cloned().unwrap_or_default();
    }

    async fn request(&self, request: &Value) -> Value {
        self.http.requests.lock().unwrap().clear();
        let path = request["path"].as_str().unwrap();
        let encoded: String = path
            .bytes()
            .map(|b| {
                if b.is_ascii_graphic() {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        let mut uri = format!("/api/v1{encoded}");
        if let Some(query) = request.get("query").and_then(Value::as_object) {
            let mut out = form_urlencoded::Serializer::new(String::new());
            for (key, value) in query {
                out.append_pair(key, value.as_str().unwrap());
            }
            uri = format!("{uri}?{}", out.finish());
        }
        // 有意差异：测试站点要有管理权限。
        let user = match (
            request["path"].as_str().unwrap(),
            request["user"].as_str().unwrap(),
        ) {
            (path, "viewer") if path.starts_with("/site/test/") => "manager",
            (_, user) => user,
        };
        let reply = send(
            &self.app,
            Request::builder()
                .method(request["method"].as_str().unwrap_or("GET"))
                .uri(uri)
                .header("authorization", self.tokens[user].as_str().unwrap())
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let mut body: Value = serde_json::from_slice(&reply.bytes)
            .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&reply.bytes)}));
        mask(&mut body);
        json!({
            "status": reply.status.as_u16(),
            "headers": Value::Object(reply.headers),
            "json": body,
        })
    }
}

/// `freedate_diff` 与用户数据的日期随当前时间变化，不比较取值。
fn mask(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if let Some(diff) = map.get_mut("freedate_diff")
                && !diff.is_null()
            {
                *diff = json!("<时间差>");
            }
            if let Some(day) = map.get_mut("updated_day")
                && day.is_string()
            {
                *day = json!("<当天>");
            }
            map.values_mut().for_each(mask);
        }
        Value::Array(items) => items.iter_mut().for_each(mask),
        _ => {}
    }
}

/// 契约中的站点 Cookie 置空：Rust 版不把它发给前端（与 Python 的有意差异，见 `torrent_secrets`）。返回置空的个数。
fn hide_cookies(value: &mut Value) -> usize {
    match value {
        Value::Object(map) => {
            let mut hidden = 0;
            if let Some(cookie) = map.get_mut("site_cookie")
                && !cookie.is_null()
            {
                *cookie = Value::Null;
                hidden += 1;
            }
            hidden + map.values_mut().map(hide_cookies).sum::<usize>()
        }
        Value::Array(items) => items.iter_mut().map(hide_cookies).sum(),
        _ => 0,
    }
}

#[tokio::test]
async fn site_access_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let mut failures = Vec::new();
    let mut hidden = 0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        harness.prepare(&contract, scenario).await;
        for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
            let request = &exchange["request"];
            let actual = harness.request(request).await;
            let mut expected = exchange["response"].clone();
            if request["query"]["mtype"] == "bad" {
                // 有意差异：无效的媒体类型说明原因，不再报内部错误。
                assert_eq!(expected["status"], 500);
                expected["status"] = json!(400);
                expected["json"]["message"] = json!("不支持的媒体类型");
            }
            mask(&mut expected);
            hidden += hide_cookies(&mut expected);
            let label = format!("{name}#{index} {request}");
            if actual != expected {
                failures.push(format!("{label}\n  期望 {expected}\n  实际 {actual}"));
            }
            let sent = Value::Array(harness.http.requests.lock().unwrap().clone());
            if sent != exchange["http"] {
                failures.push(format!(
                    "{label} 站点请求\n  期望 {}\n  实际 {sent}",
                    exchange["http"]
                ));
            }
        }
        let statistics = fakes::statistics(&harness.pool).await;
        if statistics != scenario["statistics"] {
            failures.push(format!(
                "{name} 统计\n  期望 {}\n  实际 {statistics}",
                scenario["statistics"]
            ));
        }
    }
    assert!(hidden > 0, "契约里应有带 Cookie 的资源");
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}
