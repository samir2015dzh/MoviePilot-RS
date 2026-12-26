//! 工单 #66 的接口契约回放：`/cookiecloud/` 兼容服务，以及 `/site/cookiecloud`、`/site/reset`、
//! `/system/runscheduler(2)` 启动 `cookiecloud` 任务时的参数。
//!
//! `contracts/cookiecloud/api.json` 由 `scripts/export_cookiecloud_contract.py` 在 Python 版上用 `TestClient` 导出，
//! 用户 KEY、密码与 Cookie 都是合成的。逐项比较状态码、响应头、响应原文、落盘文件与定时任务的启动参数。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_runtime::clock::SystemClock;
use mp_runtime::progress::ProgressStore;
use mp_runtime::scheduler::{CatalogEntry, JobFn, JobSpec, Scheduler, SchedulerConfig};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const API_KEY: &str = "test-api-key-0123456789";

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/cookiecloud/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Reply {
    status: StatusCode,
    headers: Map<String, Value>,
    text: String,
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let mut headers = Map::new();
    for name in ["content-type", "location", "allow"] {
        if let Some(value) = response.headers().get(name) {
            headers.insert(name.to_owned(), json!(value.to_str().unwrap()));
        }
    }
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        headers,
        text: String::from_utf8(bytes.to_vec()).unwrap(),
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
    assert_eq!(reply.status, StatusCode::OK, "{username}: {}", reply.text);
    let body: Value = serde_json::from_str(&reply.text).unwrap();
    format!("Bearer {}", body["access_token"].as_str().unwrap())
}

struct Harness {
    _db: TestDb,
    _sandbox: TempDir,
    app: Router,
    settings: Arc<RwLock<Settings>>,
    cookies: PathBuf,
    tokens: Map<String, Value>,
    starts: Arc<Mutex<Vec<Value>>>,
}

/// 登记两个只记录启动参数的任务。
async fn scheduler(settings: &Settings, starts: &Arc<Mutex<Vec<Value>>>) -> Scheduler {
    let scheduler = Scheduler::new(
        SchedulerConfig::from_settings(settings),
        Arc::new(SystemClock),
        ProgressStore::new(),
    );
    let starts = Arc::clone(starts);
    scheduler.add_catalog(Arc::new(move |_config| {
        ["cookiecloud", "other"]
            .map(|id| {
                let starts = Arc::clone(&starts);
                let func = JobFn::blocking(move |ctx| {
                    starts
                        .lock()
                        .unwrap()
                        .push(json!({"job": id, "args": [], "kwargs": ctx.kwargs}));
                    Ok(())
                });
                CatalogEntry::unscheduled(JobSpec::new(id, id, func, "test"))
            })
            .to_vec()
    }));
    scheduler.init().await.unwrap();
    scheduler
}

async fn add_users(pool: &PgPool, principals: &Map<String, Value>) {
    for principal in principals.values().filter(|p| p["name"] != "admin") {
        sqlx::query(
            "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
             is_superuser, is_otp, permissions, settings, notification_identity) \
             SELECT $1, 'local', NULL, hashed_password, true, $2, false, CAST($3 AS json), \
             NULL, $1 FROM \"user\" WHERE name = 'admin'",
        )
        .bind(principal["name"].as_str().unwrap())
        .bind(principal["is_superuser"].as_bool().unwrap())
        .bind(principal["permissions"].to_string())
        .execute(pool)
        .await
        .unwrap();
    }
}

impl Harness {
    async fn new(name: &str, principals: &Map<String, Value>) -> Self {
        let db = TestDb::create(name).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let path = std::env::temp_dir().join(format!("mp-api-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let sandbox = TempDir(path);
        let root = sandbox.0.display().to_string();
        for dir in ["config/cookies", "secrets", "public"] {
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
        let cookies = settings.cookie_path();
        let starts = Arc::default();
        let scheduler = scheduler(&settings, &starts).await;
        let settings = Arc::new(RwLock::new(settings));
        let service = Arc::new(AuthService::new(pool.clone(), Arc::clone(&settings)));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(service);
        state.set_scheduler(scheduler);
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
        add_users(&pool, principals).await;
        let mut tokens = Map::new();
        for name in principals.keys() {
            tokens.insert(name.clone(), json!(login(&app, name).await));
        }
        Self {
            _db: db,
            _sandbox: sandbox,
            app,
            settings,
            cookies,
            tokens,
            starts,
        }
    }

    fn prepare(&self, scenario: &Value) {
        {
            let mut settings = self.settings.write().unwrap();
            let mut values = settings.values().clone();
            let config = &scenario["config"];
            values.cookiecloud_enable_local = config["COOKIECLOUD_ENABLE_LOCAL"].as_bool();
            values.cookiecloud_auth_header = config["COOKIECLOUD_AUTH_HEADER"]
                .as_str()
                .map(str::to_owned);
            *settings = Settings::from_values(settings.environment().clone(), values);
        }
        for entry in std::fs::read_dir(&self.cookies).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        for (name, text) in scenario["files"].as_object().unwrap() {
            std::fs::write(self.cookies.join(name), text.as_str().unwrap()).unwrap();
        }
    }

    fn files(&self) -> Value {
        let mut files = Map::new();
        for entry in std::fs::read_dir(&self.cookies).unwrap() {
            let entry = entry.unwrap();
            files.insert(
                entry.file_name().into_string().unwrap(),
                json!(std::fs::read_to_string(entry.path()).unwrap()),
            );
        }
        Value::Object(files)
    }

    async fn request(&self, request: &Value) -> Reply {
        let mut uri = request["path"].as_str().unwrap().to_owned();
        if request["user"] == "token" {
            uri = format!("{uri}&token={API_KEY}");
        }
        let mut builder = Request::builder()
            .method(request["method"].as_str().unwrap())
            .uri(uri)
            .header("host", "testserver");
        if let Some(token) = request["user"].as_str().and_then(|u| self.tokens.get(u)) {
            builder = builder.header("authorization", token.as_str().unwrap());
        }
        for header in request["headers"].as_array().unwrap() {
            builder = builder.header(header[0].as_str().unwrap(), header[1].as_str().unwrap());
        }
        let body = request["body_hex"]
            .as_str()
            .map_or_else(Body::empty, |hex| {
                Body::from(
                    (0..hex.len() / 2)
                        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
                        .collect::<Vec<u8>>(),
                )
            });
        send(&self.app, builder.body(body).unwrap()).await
    }

    /// 后台启动的任务：等到预期条数出现再比较。
    async fn started(&self, expected: usize) -> Value {
        for _ in 0..200 {
            if self.starts.lock().unwrap().len() >= expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Value::Array(std::mem::take(&mut *self.starts.lock().unwrap()))
    }
}

/// 有意差异：用户 KEY 按官方 v3.3.10 放宽为 1–128 个字母、数字、`-` 与 `_`（契约是至少 5 个字母、数字）。
/// 返回换成新规则后的响应；`None` 表示这个 KEY 现在有效，响应由 `relaxed_keys_are_accepted` 验证。
fn relaxed(request: &Value, response: &Value) -> Option<Value> {
    let mut response = response.clone();
    let path = request["path"].as_str().unwrap();
    let body = request["body_hex"].as_str().unwrap_or_default();
    let body: Vec<u8> = (0..body.len() / 2)
        .map(|i| u8::from_str_radix(&body[i * 2..i * 2 + 2], 16).unwrap())
        .collect();
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let key = path
        .strip_prefix("/cookiecloud/get/")
        .or(body["uuid"].as_str());
    let Some(key) = key else {
        return Some(response);
    };
    if response["status"] == 404 && key.len() > 128 {
        let issue = r#"{"location":["path","uuid"],"message":"String should have at most 128 characters","error_type":"string_too_long"}"#;
        response["status"] = json!(422);
        response["text"] = json!(format!(
            r#"{{"success":false,"message":"请求参数不正确","data":[{issue}]}}"#
        ));
        return Some(response);
    }
    let old_issue =
        |text: &str| text.contains("at least 5 characters") || text.contains("[a-zA-Z0-9]+$");
    let text = response["text"].as_str().unwrap().to_owned();
    if response["status"] != 422 || !old_issue(&text) {
        return Some(response);
    }
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    if !key.is_empty() && key.bytes().all(plain) {
        return None;
    }
    let pattern = "String should match pattern '^[a-zA-Z0-9_-]+$'";
    let short = r#""String should have at least 5 characters","error_type":"string_too_short""#;
    let text = text.replace("[a-zA-Z0-9]+$", "[a-zA-Z0-9_-]+$");
    response["text"] = json!(if key.is_empty() {
        text.replace("at least 5 characters", "at least 1 character")
    } else {
        text.replace(
            short,
            &format!(r#""{pattern}","error_type":"string_pattern_mismatch""#),
        )
    });
    Some(response)
}

/// 短 KEY 与带 `-`、`_` 的 KEY 可以保存并原样读回，保存时仍检查其他字段。
#[tokio::test(flavor = "multi_thread")]
async fn relaxed_keys_are_accepted() {
    let contract = contract();
    let h = Harness::new(
        "cookiecloud_keys",
        contract["principals"].as_object().unwrap(),
    )
    .await;
    let enabled = contract["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "保存：校验")
        .unwrap();
    h.prepare(enabled);
    let hex = |text: String| {
        text.bytes()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .concat()
    };
    let save = |key: &str, data: &str| {
        json!({"method": "POST", "path": "/cookiecloud/update",
               "headers": [["content-type", "application/json"]],
               "body_hex": hex(json!({"uuid": key, "encrypted": data}).to_string())})
    };
    let longest = "k".repeat(128);
    for key in ["a", "abcd", "ab-de", "ab_de", longest.as_str()] {
        let read =
            json!({"method": "GET", "path": format!("/cookiecloud/get/{key}"), "headers": []});
        assert_eq!(h.request(&read).await.status, 404, "{key}");
        assert_eq!(h.request(&save(key, "")).await.status, 422, "{key}");
        assert_eq!(h.request(&save(key, "密文")).await.status, 200, "{key}");
        let reply = h.request(&read).await;
        assert_eq!(
            reply.text,
            json!({"encrypted": "密文"}).to_string(),
            "{key}"
        );
    }
    let too_long = "k".repeat(129);
    let reply = h.request(&save(&too_long, "x")).await;
    assert_eq!(reply.status, 422);
    assert!(
        reply.text.contains("at most 128 characters"),
        "{}",
        reply.text
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cookiecloud_api_matches_python_contract() {
    let contract = contract();
    let h = Harness::new(
        "cookiecloud_http",
        contract["principals"].as_object().unwrap(),
    )
    .await;
    let mut problems = Vec::new();
    let mut accepted = 0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        h.prepare(scenario);
        for exchange in scenario["exchanges"].as_array().unwrap() {
            let request = &exchange["request"];
            let Some(want) = relaxed(request, &exchange["response"]) else {
                accepted += 1;
                continue;
            };
            let reply = h.request(request).await;
            let mut check = |what: &str, want: &Value, got: &Value| {
                if want != got {
                    problems.push(format!(
                        "{} {request}：{what}\n  期望 {want}\n  实际 {got}",
                        scenario["name"]
                    ));
                }
            };
            check("状态码", &want["status"], &json!(reply.status.as_u16()));
            check("响应头", &want["headers"], &Value::Object(reply.headers));
            check("响应原文", &want["text"], &json!(reply.text));
            check("落盘文件", &exchange["files"], &h.files());
            let expected = &exchange["starts"];
            let got = h.started(expected.as_array().unwrap().len()).await;
            check("启动任务", expected, &got);
        }
    }
    assert_eq!(accepted, 7);
    assert!(
        problems.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// 请求体可以超过框架默认的 2 MiB，但压缩前后都不超过 64 MiB。
#[tokio::test(flavor = "multi_thread")]
async fn body_size_is_bounded() {
    const LIMIT: usize = 64 * 1024 * 1024;
    let h = Harness::new("cookiecloud_size", &Map::new()).await;
    h.prepare(&json!({"config": {"COOKIECLOUD_ENABLE_LOCAL": true}, "files": {}}));
    let post = |body: Vec<u8>, gzip: bool| {
        let mut builder = Request::post("/cookiecloud/update")
            .header("host", "testserver")
            .header("content-type", "application/json");
        if gzip {
            builder = builder.header("content-encoding", "gzip");
        }
        send(&h.app, builder.body(Body::from(body)).unwrap())
    };
    let upload = |chars: usize| {
        let mut body = br#"{"uuid": "abcde", "encrypted": ""#.to_vec();
        body.resize(body.len() + chars, b'A');
        body.extend(br#""}"#);
        body
    };
    let zip = |data: &[u8]| {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    };
    let large = 50 * 1024 * 1024;
    let reply = post(zip(&upload(large)), true).await;
    assert_eq!(
        (reply.status, reply.text.as_str()),
        (StatusCode::OK, r#"{"action":"done"}"#)
    );
    let reply = post(upload(large + 1), false).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        reply.text.contains("at most 52428800 characters"),
        "{}",
        reply.text
    );
    let reply = post(vec![b' '; LIMIT + 1], false).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    let bomb = zip(&vec![b' '; LIMIT + 1]);
    assert!(bomb.len() < 1024 * 1024);
    let reply = post(bomb, true).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        reply.text,
        r#"{"success":false,"message":"请求体过大","data":null}"#
    );
}
