//! 网络测试与系统自检接口（工单 #93）：权限、参数、响应结构，以及自检读取已装配模块与真实备份目录。
//!
//! 规则与逐条对拍在 `crates/mp-diagnosis/tests`；这里的网络传输是替身，不访问网络。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use http_body_util::BodyExt as _;
use mp_api::operations::OperationsRuntime;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_auth::store::UserRecord;
use mp_auth::token::{Purpose, TokenClaims, create_access_token, unix_now};
use mp_config::{Environment, PyValue, Settings};
use mp_diagnosis::nettest::NetworkTest;
use mp_diagnosis::nettest::transport::{HttpReply, HttpRequest, Transport};
use mp_image::dns::{BoxFuture, Resolver};
use serde_json::{Value, json};
use sqlx::PgPool;
use support::TestDb;
use tower::ServiceExt as _;

/// 只出现在配置里的凭据，任何响应都不应包含。
const SECRET: &str = "synthetic-secret-93";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 记录请求地址，返回预设的状态码。
#[derive(Default)]
struct Wire {
    status: Mutex<Option<u16>>,
    urls: Mutex<Vec<String>>,
}

impl Transport for Wire {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Option<HttpReply>> {
        self.urls.lock().unwrap().push(request.url.to_string());
        let status = *self.status.lock().unwrap();
        Box::pin(async move {
            status.map(|status| HttpReply {
                status,
                ..HttpReply::default()
            })
        })
    }

    fn handshake(&self, _: HttpRequest) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
}

struct Public;

impl Resolver for Public {
    fn resolve<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Vec<IpAddr>> {
        Box::pin(async { vec!["1.1.1.1".parse().unwrap()] })
    }
}

struct Harness {
    _db: TestDb,
    sandbox: TempDir,
    pool: PgPool,
    service: Arc<AuthService>,
    state: AppState,
    app: Router,
    wire: Arc<Wire>,
}

impl Harness {
    async fn new(label: &str) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let name = format!("mp93-api-{label}-{}", std::process::id());
        let sandbox = TempDir(std::env::temp_dir().join(name));
        let _ = std::fs::remove_dir_all(&sandbox.0);
        for dir in ["config/logs", "secrets", "public", "proc"] {
            std::fs::create_dir_all(sandbox.0.join(dir)).unwrap();
        }
        let path = |name: &str| sandbox.0.join(name).display().to_string();
        let env = Environment::new([
            ("CONFIG_DIR".to_owned(), path("config")),
            ("MOVIEPILOT_SECRETS_DIR".to_owned(), path("secrets")),
            ("HOME".to_owned(), path("")),
            ("SITEBRIDGE_PYTHON".to_owned(), path("missing-python")),
        ]);
        let overrides = [
            ("FRONTEND_PATH", path("public")),
            ("API_TOKEN", format!("{SECRET}-token")),
            ("TMDB_API_KEY", format!("{SECRET}-tmdb")),
            ("DB_BACKUP_PATH", path("backup")),
        ];
        let overrides = overrides.map(|(key, value)| (key.to_owned(), PyValue::str(value)));
        let settings = Settings::load_with(env, overrides.to_vec()).unwrap();
        let settings = Arc::new(RwLock::new(settings));
        let service = Arc::new(AuthService::new(pool.clone(), settings));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        let wire = Arc::new(Wire::default());
        state.set_operations(OperationsRuntime {
            network_test: NetworkTest::new(Arc::clone(&wire) as _, Arc::new(Public)),
            procfs: sandbox.0.join("proc"),
            ..OperationsRuntime::default()
        });
        for (id, name) in [(1, "admin"), (2, "user")] {
            sqlx::query(
                "INSERT INTO \"user\" (id, name, account_type, hashed_password, is_active, is_superuser, is_otp, \
                 permissions, notification_identity) OVERRIDING SYSTEM VALUE \
                 VALUES ($1, $2, 'local', '', true, $3, false, '{}', $2)",
            )
            .bind(id)
            .bind(name)
            .bind(name == "admin")
            .execute(&pool)
            .await
            .unwrap();
        }
        Self {
            _db: db,
            sandbox,
            pool,
            service,
            app: mp_api::router(state.clone()),
            state,
            wire,
        }
    }

    fn token(&self, user: &str, purpose: Purpose) -> String {
        let record = UserRecord {
            id: if user == "admin" { 1 } else { 2 },
            name: user.to_owned(),
            hashed_password: Some(String::new()),
            is_superuser: user == "admin",
            notification_identity: user.to_owned(),
            ..UserRecord::default()
        };
        let claims = TokenClaims {
            purpose,
            ..self.service.token_claims(&record, 1)
        };
        create_access_token(&self.service.token_config(), &claims, unix_now()).unwrap()
    }

    async fn send(&self, uri: &str, token: Option<&str>) -> (u16, Value) {
        let mut request = Request::get(format!("/api/v1{uri}"));
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let request = request.body(Body::empty()).unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(!body.contains(SECRET), "{uri}：{body}");
        (status, serde_json::from_str(&body).unwrap())
    }

    async fn get(&self, uri: &str, user: &str) -> (u16, Value) {
        let token = self.token(user, Purpose::Authentication);
        self.send(uri, Some(&token)).await
    }

    async fn configure(&self, key: &str, value: Value) {
        sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
            .bind(key)
            .bind(value.to_string())
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn doctor(&self) -> Value {
        let (status, body) = self.get("/system/doctor", "admin").await;
        assert_eq!((status, &body["success"]), (200, &json!(true)), "{body}");
        body["data"].clone()
    }
}

fn find<'a>(report: &'a Value, id: &str) -> Option<&'a Value> {
    let findings = report["findings"].as_array().unwrap();
    findings.iter().find(|finding| finding["id"] == id)
}

#[tokio::test]
async fn access_follows_python() {
    let h = Harness::new("diag_access").await;
    *h.wire.status.lock().unwrap() = Some(200);
    let resource = h.token("admin", Purpose::Resource);
    for uri in [
        "/system/nettest",
        "/system/nettest/targets",
        "/system/doctor",
    ] {
        // 没有凭据、用途不对的令牌都不行。
        for token in [None, Some("bad"), Some(resource.as_str())] {
            let (status, _) = h.send(uri, token).await;
            assert!(matches!(status, 401 | 403), "{uri} {token:?} {status}");
        }
    }
    // 网络测试会让服务器访问外部地址，只给超级管理员（官方新版相同）。
    for (user, expected) in [("user", 403), ("admin", 200)] {
        assert_eq!(h.get("/system/nettest/targets", user).await.0, expected);
        assert_eq!(h.get("/system/nettest", user).await.0, expected);
    }
    // 自检含路径与日志，只给超级管理员。
    let (status, body) = h.get("/system/doctor?deep=true", "user").await;
    assert_eq!(status, 403, "{body}");
    assert!(body.get("data").is_none_or(Value::is_null));
}

#[tokio::test]
async fn nettest_accepts_only_catalogued_targets() {
    let h = Harness::new("diag_nettest").await;
    let (_, body) = h.get("/system/nettest/targets", "admin").await;
    let targets = body["data"].as_array().unwrap().clone();
    assert!(targets.iter().any(|item| item["id"] == "tmdb_api"));
    for target in &targets {
        let keys: Vec<&String> = target.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["id", "name", "address", "icon"]);
        let address = target["address"].as_str().unwrap();
        assert!(!address.contains(['?', '@']), "{address}");
        // 检查 Python 依赖源与插件市场的目标不出现。
        assert!(target["id"] != "pip_proxy" && target["id"] != "plugin_market");
    }
    // 没有启用的通知渠道不列出。
    assert!(!targets.iter().any(|item| item["id"] == "telegram_api"));
    let (_, page) = h
        .get("/system/nettest/targets?page=2&count=1", "admin")
        .await;
    assert_eq!(page["data"], json!([targets[1]]));

    let missing = json!({"success": false, "message": "测试目标不存在", "data": null});
    for query in [
        "",
        "?target_id=pip_proxy",
        "?target_id=telegram_api",
        "?target_id=../doctor",
        "?url=http://127.0.0.1:3001/",
        "?url=https://169.254.169.254/latest/meta-data",
        "?url=https://api.github.com/user",
        "?target_id=x&url=https://api.github.com",
    ] {
        let (status, body) = h.get(&format!("/system/nettest{query}"), "admin").await;
        assert_eq!(status, 200);
        for key in ["success", "message", "data"] {
            assert_eq!(body[key], missing[key], "{query}：{body}");
        }
    }
    assert!(h.wire.urls.lock().unwrap().is_empty(), "没有发出请求");

    *h.wire.status.lock().unwrap() = Some(200);
    let uri = "/system/nettest?target_id=tmdb_api&include=x";
    let (_, body) = h.get(uri, "admin").await;
    assert_eq!(
        (&body["success"], &body["message"]),
        (&json!(true), &json!(""))
    );
    assert!(body["data"]["time"].is_u64(), "{body}");
    let urls = std::mem::take(&mut *h.wire.urls.lock().unwrap());
    assert!(urls.len() == 1 && urls[0].contains("api_key="), "{urls:?}");
    *h.wire.status.lock().unwrap() = None;
    let (_, body) = h
        .get("/system/nettest?url=https://api.github.com", "admin")
        .await;
    assert_eq!(body["message"], "GitHub API无法连接");
    assert!(body["data"]["time"].is_u64(), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_reports_without_changing_anything() {
    let h = Harness::new("diag_doctor").await;
    let log = format!(
        "【ERROR】{} 出错 error {SECRET}-token\n",
        jiff::civil::DateTime::from(
            jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system())
        )
        .strftime("%Y-%m-%d %H:%M:%S")
    );
    std::fs::write(h.sandbox.0.join("config/logs/moviepilot.log"), log).unwrap();
    let report = h.doctor().await;
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["status"], "failed", "没有解释器与前端");
    let logs = find(&report, "logs.moviepilot.recent_errors").unwrap();
    assert!(
        logs["detail"].as_str().unwrap().contains("<REDACTED>"),
        "{logs}"
    );
    // 没有装配任何模块，也不会因为自检而装配。
    assert!(find(&report, "modules.runtime_healthy").is_some());
    let backup = find(&report, "database.backup_recovery").unwrap();
    assert_eq!(backup["context"]["backups"], json!([]));
    assert!(!h.sandbox.0.join("backup").exists(), "不创建备份目录");

    let (_, brief) = h.get("/system/doctor?include_details=false", "admin").await;
    for finding in brief["data"]["findings"].as_array().unwrap() {
        assert!(finding.get("detail").is_none() && finding.get("context").is_none());
    }
    // 接口没有修复参数，多余的参数不起作用。
    let (_, body) = h.get("/system/doctor?fix=true", "admin").await;
    assert_eq!(body["data"]["summary"]["fixed"], 0);
    let (status, _) = h.get("/system/doctor?deep=maybe", "admin").await;
    assert_eq!(status, 422);
}

/// 已装配的下载器有实例没有建成时如实报告，凭据遮盖；损坏的备份由真实的校验判定。
#[tokio::test(flavor = "multi_thread")]
async fn doctor_reads_live_modules_and_real_backups() {
    let h = Harness::new("diag_modules").await;
    let item = |name: &str, host: &str| {
        json!({"name": name, "type": "qbittorrent", "enabled": true, "default": false,
            "config": {"host": host, "username": "admin", "password": SECRET}})
    };
    let bad = format!("http://{SECRET}:bad port");
    h.configure("Downloaders", json!([item("坏的", &bad)]))
        .await;
    std::fs::create_dir(h.sandbox.0.join("backup")).unwrap();
    let name = "postgresql_20261221_010101.dump";
    std::fs::write(h.sandbox.0.join("backup").join(name), "不是归档").unwrap();

    let report = h.doctor().await;
    assert!(
        find(&report, "modules.runtime_unhealthy").is_none(),
        "尚未装配时不判断"
    );
    let backup = find(&report, "database.backup_recovery").unwrap();
    assert_eq!(backup["context"]["backups"][0]["name"], name);
    assert_eq!(backup["context"]["backups"][0]["valid"], false);
    assert_eq!(backup["affects_report_status"], false);

    let _ = h.state.downloader(&h.service).await;
    let report = h.doctor().await;
    let modules = find(&report, "modules.runtime_unhealthy").unwrap();
    let issue = &modules["context"]["issues"][0];
    assert_eq!(issue["id"], "QbittorrentModule");
    assert_eq!(issue["lifecycle"], "failed");
    assert_eq!(modules["severity"], "error");
}
