//! 工单 #70 的接口契约回放：`GET|POST /site/cookie/{site_id}`。
//!
//! `contracts/browser/api.json` 由 `scripts/export_browser_contract.py` 在 Python 版上导出；浏览器登录换成与导出脚本
//! 相同的替身，逐项比较状态码、响应体、登录参数、库内的 Cookie 与 User-Agent，以及需要补全 RSS 的站点。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-site-access/tests/support/mod.rs"]
mod fakes;
#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_site_access::SiteLogin;
use mp_site_access::browser::LoginRequest;
use mp_sitebridge::browser::{BrowserCredentials, BrowserLogin};
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/browser/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 浏览器登录替身：记录请求，按契约应答，可在登录期间删除站点。
struct FakeLogin {
    pool: PgPool,
    reply: Mutex<Value>,
    requests: Mutex<Vec<Value>>,
    /// 登录耗时
    delay: Mutex<std::time::Duration>,
}

impl FakeLogin {
    fn new(pool: PgPool) -> Self {
        Self {
            pool,
            reply: Mutex::default(),
            requests: Mutex::default(),
            delay: Mutex::default(),
        }
    }
}

impl SiteLogin for FakeLogin {
    fn login(&self, request: LoginRequest) -> BoxFuture<'_, Option<BrowserLogin>> {
        self.requests.lock().unwrap().push(json!({
            "url": request.url, "username": request.credentials.username,
            "password": request.credentials.password, "code": request.credentials.two_step_code,
            "proxy": request.proxy, "timeout": request.timeout,
        }));
        let reply = self.reply.lock().unwrap().clone();
        let delay = *self.delay.lock().unwrap();
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            if let Some(id) = reply["delete"].as_i64() {
                execute(&self.pool, format!("DELETE FROM site WHERE id = {id}")).await;
            }
            let result = reply["result"].as_array()?;
            Some(BrowserLogin {
                cookie: result[0].as_str().map(str::to_owned),
                ua: result[1].as_str().map(str::to_owned),
                message: result[2].as_str().unwrap().to_owned(),
            })
        })
    }
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        // 同一进程里的测试并行运行，各用各的目录，避免互相清理。
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "mp-api-site-cookie-p{}n{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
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
    bytes: Vec<u8>,
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Reply { status, bytes }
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
    login: Arc<FakeLogin>,
    /// 补全 RSS 链接时的站点请求
    http: Arc<fakes::FakeHttp>,
}

impl Harness {
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("site_cookie_http").await;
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
        let login_port = Arc::new(FakeLogin::new(pool.clone()));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        state.set_site_login(Arc::clone(&login_port) as Arc<dyn SiteLogin>);
        // 登录成功后会补全 RSS 链接：站点请求一律走替身，不访问网络。
        let http = Arc::new(fakes::FakeHttp::default());
        state.set_site_access(Arc::new(fakes::access(
            pool.clone(),
            Arc::clone(&http),
            Arc::default(),
            Arc::default(),
            fakes::settings(&json!({})),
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
        assert_eq!(
            reply.status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&reply.bytes)
        );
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
                 SELECT $1, 'local', NULL, hashed_password, true, $2, false, CAST($3 AS json), \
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
            login: login_port,
            http,
        }
    }

    async fn prepare(&self, scenario: &Value, reply: &Value) {
        execute(&self.pool, "TRUNCATE site RESTART IDENTITY".to_owned()).await;
        for statement in scenario["seed"].as_array().unwrap() {
            execute(&self.pool, statement.as_str().unwrap().to_owned()).await;
        }
        *self.login.reply.lock().unwrap() = reply.clone();
        self.login.requests.lock().unwrap().clear();
    }

    fn request(&self, spec: &Value) -> Request<Body> {
        let query: Vec<String> = spec["query"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, value)| format!("{name}={}", value.as_str().unwrap()))
            .collect();
        let builder = Request::builder()
            .method(spec["method"].as_str().unwrap())
            .uri(format!(
                "/api/v1{}?{}",
                spec["path"].as_str().unwrap(),
                query.join("&")
            ))
            .header(
                "authorization",
                self.tokens[spec["user"].as_str().unwrap()]
                    .as_str()
                    .unwrap(),
            );
        if spec["method"] == "POST" {
            builder
                .header("content-type", "application/json")
                .body(Body::from(spec["body"].to_string()))
                .unwrap()
        } else {
            builder.body(Body::empty()).unwrap()
        }
    }

    async fn sites(&self) -> Value {
        let rows: Vec<(i64, Option<String>, Option<String>)> =
            sqlx::query_as("SELECT id::int8, cookie, ua FROM site ORDER BY id")
                .fetch_all(&self.pool)
                .await
                .unwrap();
        rows.into_iter()
            .map(|(id, cookie, ua)| json!({"id": id, "cookie": cookie, "ua": ua}))
            .collect()
    }

    /// 不经过接口直接更新，取回需要补全 RSS 的站点域名。
    async fn rss_domains(&self, spec: &Value, login: &Value) -> Value {
        let id: i64 = spec["path"]
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let mut conn = self.pool.acquire().await.unwrap();
        let site = mp_site::repository::get(&mut conn, id)
            .await
            .unwrap()
            .unwrap();
        drop(conn);
        let credentials = BrowserCredentials {
            username: login["username"].as_str().unwrap().to_owned(),
            password: login["password"].as_str().unwrap().to_owned(),
            two_step_code: login["code"].as_str().map(str::to_owned),
        };
        let update = mp_site_access::cookie::update_cookie(
            &self.pool,
            self.login.as_ref(),
            &site,
            credentials,
            false,
        )
        .await
        .unwrap();
        update
            .rss_domain
            .iter()
            .map(|domain| json!(domain))
            .collect()
    }
}

#[tokio::test]
async fn cookie_routes_match_python() {
    let contract = contract();
    let h = Harness::new(&contract).await;
    let mut problems = Vec::new();
    for scenario in contract["scenarios"].as_array().unwrap() {
        for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
            let spec = &exchange["request"];
            h.prepare(scenario, &spec["reply"]).await;
            let reply = send(&h.app, h.request(spec)).await;
            let body: Value = serde_json::from_slice(&reply.bytes).unwrap_or(Value::Null);
            let logins = json!(*h.login.requests.lock().unwrap());
            let sites = h.sites().await;
            let rss = if let Some(login) = logins.get(0) {
                h.prepare(scenario, &spec["reply"]).await;
                h.rss_domains(spec, login).await
            } else {
                json!([])
            };
            let status = json!(reply.status.as_u16());
            for (label, want, got) in [
                ("状态码", &exchange["response"]["status"], &status),
                ("响应体", &exchange["response"]["json"], &body),
                ("登录参数", &exchange["logins"], &logins),
                ("站点", &exchange["sites"], &sites),
                ("补全 RSS", &exchange["rss"], &rss),
            ] {
                if want != got {
                    problems.push(format!(
                        "#{index} {spec} {label}\n  期望 {want}\n  实际 {got}"
                    ));
                }
            }
        }
    }
    assert!(
        problems.is_empty(),
        "{} 处不一致：\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// 客户端等不及断开时，登录与保存仍要做完（同 Python 的线程池执行）。
#[tokio::test]
async fn cookie_is_saved_after_client_disconnects() {
    let contract = contract();
    let h = Harness::new(&contract).await;
    let scenario = &contract["scenarios"][0];
    let exchange = &scenario["exchanges"][0];
    h.prepare(scenario, &exchange["request"]["reply"]).await;
    *h.login.delay.lock().unwrap() = std::time::Duration::from_millis(300);
    let gave_up = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        send(&h.app, h.request(&exchange["request"])),
    )
    .await;
    assert!(gave_up.is_err());
    assert_eq!(h.login.requests.lock().unwrap().len(), 1);
    for _ in 0..100 {
        if h.sites().await == exchange["sites"] {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("断开后没有保存：{}", h.sites().await);
}

/// 保存新 Cookie 后按站点配方取回 RSS 链接，验证通过才保存；与 `CookieCloud`、站点更新事件共用恢复状态。
#[tokio::test]
async fn login_completes_missing_rss_link() {
    const LINK: &str = "https://pt.example.org/torrentrss.php?passkey=FAKENEW";
    let contract = contract();
    let h = Harness::new(&contract).await;
    let scenario = &contract["scenarios"][0];
    let exchange = &scenario["exchanges"][0];
    assert_eq!(exchange["rss"], json!(["pt.example.org"]));
    h.prepare(scenario, &exchange["request"]["reply"]).await;
    let reply = |content_type: &str, body: &str| json!({"status": 200, "headers": {"content-type": content_type}, "body": body});
    *h.http.replies.lock().unwrap() = vec![
        reply(
            "text/html; charset=utf-8",
            &format!(r#"<html><body><a class="faqlink" href="{LINK}">rss</a></body></html>"#),
        ),
        reply(
            "application/rss+xml",
            "<?xml version='1.0'?><rss version='2.0'><channel><title>T</title></channel></rss>",
        ),
    ];
    let response = send(&h.app, h.request(&exchange["request"])).await;
    assert_eq!(response.status, StatusCode::OK);
    let rss: Option<String> = sqlx::query_scalar("SELECT rss FROM site WHERE id = 1")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(rss.as_deref(), Some(LINK));
    assert_eq!(h.http.requests.lock().unwrap().len(), 2);
}
