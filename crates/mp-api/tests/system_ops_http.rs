//! 仪表盘、日志与运行控制接口的契约回放与安全用例（工单 #92）。
//!
//! `contracts/system_ops/` 由 `scripts/export_system_ops_contract.py` 在 Python 版上导出，这里逐条比较状态码、响应头、
//! JSON、文本与 ZIP 条目；实时流每次轮询的输出与契约的一段对应。外部服务全部是本机替身，重启端口只计数，不会重启、
//! 退出或给任何进程发信号。
//!
//! 契约之外的用例核对：凭据与权限、文件名穿越与符号链接、大文件不整个进内存、断开与停机时释放、名额上限、令牌失效后
//! 结束、进程信息不含命令行参数、失败说明不含凭据。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use http_body_util::BodyExt as _;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_api::operations::{
    ConnectivityProbe, OperationsRuntime, ProbeRequest, RestartControl, StreamSlots,
};
use mp_api::subscriptions::{LogStreamTiming, SubscriptionRuntime};
use mp_api::{AppState, Health, messaging};
use mp_auth::service::AuthService;
use mp_auth::store::UserRecord;
use mp_auth::token::{Purpose, TokenClaims, create_access_token, unix_now};
use mp_config::{Environment, PyValue, Settings};
use mp_message::{MessageDeps, MessageService};
use mp_notify::clawbot::bot::StateStore;
use mp_notify::config::ClientDeps;
use mp_notify::runtime::{Hooks, SleepKind, SystemHooks};
use mp_resource::service::SitesApi;
use mp_runtime::clock::{ManualClock, SystemClock, format_local};
use mp_runtime::event::BoxFuture;
use mp_runtime::progress::ProgressStore;
use mp_runtime::scheduler::{Scheduler, SchedulerConfig};
use mp_search::ports::StopFlag;
use mp_sitebridge::BridgeError;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use support::TestDb;
use tower::ServiceExt as _;

const HEADERS: [&str; 4] = [
    "content-type",
    "cache-control",
    "content-disposition",
    "x-accel-buffering",
];
const KEEPALIVE: &str = ": keepalive\n\n";
/// 等一段流输出的上限，远大于轮询间隔。
const PATIENCE: Duration = Duration::from_secs(30);
/// 契约回放用：轮询很快，核对间隔远超用例时长。
const REPLAY: LogStreamTiming = LogStreamTiming {
    poll: Duration::from_millis(1),
    recheck: Duration::from_hours(1),
};
/// 访问控制用：每次轮询都重新核对。
const STRICT: LogStreamTiming = LogStreamTiming {
    poll: Duration::from_millis(5),
    recheck: Duration::ZERO,
};
const API_TOKEN: &str = "synthetic-api-token-92";
/// 只出现在替身配置里的凭据，任何响应都不应包含。
const SECRET: &str = "synthetic-secret-92";

fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../contracts/system_ops/{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn list(value: &Value) -> &Vec<Value> {
    value.as_array().unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let name = format!("mp-api-ops-{label}-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 只计数的重启端口。
#[derive(Default)]
struct Restarts {
    can: Mutex<bool>,
    result: Mutex<(bool, String)>,
    calls: AtomicUsize,
}

impl RestartControl for Restarts {
    fn can_restart(&self) -> bool {
        *self.can.lock().unwrap()
    }

    fn restart(&self) -> (bool, String) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.result.lock().unwrap().clone()
    }
}

/// 记录外部请求，返回预设的状态码。
#[derive(Default)]
struct Probe {
    status: Mutex<Option<u16>>,
    requests: Mutex<Vec<ProbeRequest>>,
}

impl ConnectivityProbe for Probe {
    fn status(&self, request: ProbeRequest) -> BoxFuture<'_, Option<u16>> {
        self.requests.lock().unwrap().push(request);
        let status = *self.status.lock().unwrap();
        Box::pin(async move { status })
    }
}

#[derive(Debug)]
struct Sites(usize);

impl SitesApi for Sites {
    fn auth_level(&self) -> BoxFuture<'_, Result<i64, BridgeError>> {
        Box::pin(async { Err(BridgeError::Closed) })
    }
    fn authsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(async { Err(BridgeError::Closed) })
    }
    fn indexsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(async { Err(BridgeError::Closed) })
    }
    fn indexer<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Value, BridgeError>> {
        Box::pin(async { Err(BridgeError::Closed) })
    }
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, BridgeError>> {
        Box::pin(async { Ok(vec![json!({}); self.0]) })
    }
    fn check<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(async { Err(BridgeError::Closed) })
    }
    fn check_user<'a>(
        &'a self,
        _: Option<&'a str>,
        _: Option<Value>,
    ) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(async { Err(BridgeError::Closed) })
    }
}

/// 载入部署设置，`changes` 覆盖默认的替身地址。
fn load_settings(root: &Path, changes: &[(&str, &str)]) -> Settings {
    let path = |name: &str| root.join(name).display().to_string();
    let env = Environment::new([
        ("CONFIG_DIR".to_owned(), path("config")),
        ("MOVIEPILOT_SECRETS_DIR".to_owned(), path("secrets")),
        ("HOME".to_owned(), path("")),
    ]);
    let public = path("public");
    let mut values = HashMap::from([
        ("FRONTEND_PATH", public.as_str()),
        ("API_TOKEN", API_TOKEN),
        ("TMDB_API_DOMAIN", "api.tmdb.example"),
        ("TMDB_API_KEY", "synthetic-key"),
    ]);
    values.extend(changes.iter().copied());
    let values = values.into_iter();
    let overrides = values.map(|(key, value)| (key.to_owned(), PyValue::str(value)));
    Settings::load_with(env, overrides.collect()).unwrap()
}

struct Harness {
    _db: TestDb,
    sandbox: TempDir,
    pool: PgPool,
    settings: Arc<RwLock<Settings>>,
    service: Arc<AuthService>,
    state: AppState,
    app: Router,
    stop: StopFlag,
    restarts: Arc<Restarts>,
    probe: Arc<Probe>,
}

impl Harness {
    async fn new(label: &str, logs: LogStreamTiming) -> Self {
        Self::with(label, logs, |_| {}).await
    }

    async fn with(
        label: &str,
        timing: LogStreamTiming,
        adjust: impl FnOnce(&mut OperationsRuntime),
    ) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new(label);
        for dir in ["config/logs", "secrets", "public", "proc"] {
            std::fs::create_dir_all(sandbox.0.join(dir)).unwrap();
        }
        let settings = load_settings(&sandbox.0, &[]);
        let progress = ProgressStore::new();
        let scheduler = Scheduler::new(
            SchedulerConfig::from_settings(&settings),
            Arc::new(SystemClock),
            progress,
        );
        let settings = Arc::new(RwLock::new(settings));
        let service = Arc::new(AuthService::new(pool.clone(), Arc::clone(&settings)));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        state.set_scheduler(scheduler);
        let (stop, contract) = (StopFlag::default(), contract("logs"));
        state.set_subscriptions(SubscriptionRuntime {
            clock: Arc::new(ManualClock::new(text(&contract["start"]).parse().unwrap())),
            stop: stop.clone(),
            ..SubscriptionRuntime::default()
        });
        let (restarts, probe) = (Arc::new(Restarts::default()), Arc::new(Probe::default()));
        let mut runtime = OperationsRuntime {
            timing,
            restart: Arc::clone(&restarts) as _,
            probe: Arc::clone(&probe) as _,
            procfs: sandbox.0.join("proc"),
            network_interval: Duration::ZERO,
            ..OperationsRuntime::default()
        };
        adjust(&mut runtime);
        state.set_operations(runtime);
        let app = mp_api::router(state.clone());
        for (id, name) in [(1, "admin"), (2, "user"), (3, "other")] {
            assert_eq!(contract["principals"][name]["id"], id);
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
            settings,
            service,
            state,
            app,
            stop,
            restarts,
            probe,
        }
    }

    fn change_settings(&self, changes: &[(&str, &str)]) {
        *self.settings.write().unwrap() = load_settings(&self.sandbox.0, changes);
    }

    fn logs(&self) -> PathBuf {
        self.sandbox.0.join("config/logs")
    }

    /// 清空日志目录与它旁边的文件。
    fn clear_logs(&self) {
        std::fs::remove_dir_all(self.logs()).unwrap();
        std::fs::create_dir(self.logs()).unwrap();
        let _ = std::fs::remove_file(self.sandbox.0.join("config/secret.log"));
    }

    /// 与登记的账号一致的签发参数，含凭据指纹。
    fn claims(&self, user: &str) -> TokenClaims {
        let record = UserRecord {
            id: match user {
                "admin" => 1,
                "user" => 2,
                _ => 3,
            },
            name: user.to_owned(),
            hashed_password: Some(String::new()),
            is_superuser: user == "admin",
            notification_identity: user.to_owned(),
            ..UserRecord::default()
        };
        self.service.token_claims(&record, 1)
    }

    fn token(&self, user: &str, purpose: Purpose, expires: Option<i64>) -> String {
        let claims = TokenClaims {
            purpose,
            expires_delta: expires,
            ..self.claims(user)
        };
        create_access_token(&self.service.token_config(), &claims, unix_now()).unwrap()
    }

    async fn send(&self, uri: &str, bearer: Option<&str>, resource: Option<&str>) -> Response {
        let mut request = Request::get(format!("/api/v1{uri}"));
        if let Some(token) = bearer {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if let Some(token) = resource {
            let name = self.service.cookie_name();
            request = request.header("cookie", format!("{name}={token}"));
        }
        let request = request.body(Body::empty()).unwrap();
        self.app.clone().oneshot(request).await.unwrap()
    }

    /// 以指定用户的两种凭据请求。
    async fn get(&self, uri: &str, user: &str) -> Response {
        let bearer = self.token(user, Purpose::Authentication, None);
        let resource = self.token(user, Purpose::Resource, None);
        self.send(uri, Some(&bearer), Some(&resource)).await
    }

    async fn execute(&self, sql: &str) {
        sqlx::query(AssertSqlSafe(sql.to_owned()))
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// 替换一项系统配置；空值为删除。
    async fn configure(&self, key: &str, value: &Value) {
        sqlx::query("DELETE FROM systemconfig WHERE key = $1")
            .bind(key)
            .execute(&self.pool)
            .await
            .unwrap();
        if !value.is_null() {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
                .bind(key)
                .bind(value.to_string())
                .execute(&self.pool)
                .await
                .unwrap();
        }
    }
}

fn headers(response: &Response) -> Map<String, Value> {
    HEADERS
        .into_iter()
        .filter_map(|name| {
            let value = response.headers().get(name)?.to_str().unwrap();
            Some((name.to_owned(), json!(value)))
        })
        .collect()
}

async fn bytes(response: Response) -> Vec<u8> {
    let body = tokio::time::timeout(PATIENCE, response.into_body().collect());
    body.await.unwrap().unwrap().to_bytes().to_vec()
}

/// 状态码、响应头与内容，写法与契约相同。
async fn outcome(response: Response) -> Value {
    let status = response.status().as_u16();
    let mut out = json!({"status": status, "headers": headers(&response)});
    let content = bytes(response).await;
    match out["headers"]["content-type"].as_str().unwrap_or_default() {
        "application/json" => out["json"] = serde_json::from_slice(&content).unwrap(),
        "application/zip" => out["zip"] = unzip(&content).into(),
        _ => out["text"] = String::from_utf8(content).unwrap().into(),
    }
    shorten(&out)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 长文本换成字数、摘要与结尾，与导出脚本的 `shorten` 相同。
fn shorten(value: &Value) -> Value {
    match value {
        Value::String(text) if text.chars().count() > 2000 => {
            let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
            let digest = hex(digest.as_ref());
            let count = text.chars().count();
            let end: String = text.chars().skip(count - 100).collect();
            json!({"chars": count, "sha256": digest, "end": end})
        }
        Value::Array(items) => items.iter().map(shorten).collect(),
        Value::Object(object) => object
            .iter()
            .map(|(key, item)| (key.clone(), shorten(item)))
            .collect::<Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// ZIP 条目：文件名、内容与压缩方式，按目录次序；同时核对数据描述符与校验值。
fn unzip(archive: &[u8]) -> Vec<Value> {
    let short = |at: usize| usize::from(u16::from_le_bytes([archive[at], archive[at + 1]]));
    let long = |at: usize| u32::from_le_bytes(archive[at..at + 4].try_into().unwrap());
    let long_size = |at: usize| usize::try_from(long(at)).unwrap();
    let end = archive.len() - 22;
    assert_eq!(long(end), 0x0605_4b50, "目录结尾");
    let mut at = long_size(end + 16);
    let mut entries = Vec::new();
    for _ in 0..short(end + 10) {
        assert_eq!(long(at), 0x0201_4b50, "目录条目");
        let (name, size) = (short(at + 28), long_size(at + 20));
        let title = std::str::from_utf8(&archive[at + 46..at + 46 + name]).unwrap();
        let local = long_size(at + 42);
        assert_eq!(long(local), 0x0403_4b50, "条目头");
        let start = local + 30 + short(local + 26) + short(local + 28);
        assert_eq!(long(start + size), 0x0807_4b50, "数据描述符");
        assert_eq!(
            archive[start + size + 4..start + size + 16],
            archive[at + 16..at + 28]
        );
        let mut content = Vec::new();
        flate2::read::DeflateDecoder::new(&archive[start..start + size])
            .read_to_end(&mut content)
            .unwrap();
        assert_eq!(content.len(), long_size(at + 24));
        let mut crc = flate2::Crc::new();
        crc.update(&content);
        assert_eq!(crc.sum(), long(at + 16));
        entries.push(json!([
            title,
            String::from_utf8(content).unwrap(),
            short(at + 10)
        ]));
        at += 46 + name + short(at + 30) + short(at + 32);
    }
    entries
}

/// 改动日志目录，与导出脚本的 `_touch` 相同。
fn touch(root: &Path, action: &Value) {
    let path = root.join(text(&action["path"]));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut content = text_or_empty(&action["content"]).to_owned();
    for part in action["parts"].as_array().into_iter().flatten() {
        let count = usize::try_from(part[1].as_u64().unwrap()).unwrap();
        content.push_str(&text(&part[0]).repeat(count));
    }
    match text(&action["file"]) {
        "write" => {
            std::fs::write(&path, content).unwrap();
            let modified = Duration::from_secs(action["mtime"].as_u64().unwrap());
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + modified)
                .unwrap();
        }
        "append" => {
            let mut file = std::fs::File::options().append(true).open(&path).unwrap();
            std::io::Write::write_all(&mut file, content.as_bytes()).unwrap();
        }
        "rename" => std::fs::rename(&path, root.join(text(&action["target"]))).unwrap(),
        "symlink" => std::os::unix::fs::symlink(text(&action["target"]), &path).unwrap(),
        other => panic!("未知操作 {other}"),
    }
}

fn text_or_empty(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// 流的下一段；结束时为 `None`。
async fn segment(body: &mut Body) -> Option<String> {
    let frame = tokio::time::timeout(PATIENCE, body.frame())
        .await
        .expect("实时流没有动静")?;
    let data = frame.unwrap().into_data().unwrap();
    Some(String::from_utf8(data.to_vec()).unwrap())
}

/// 请求地址：契约里的路径按 URL 规则编码，已有的 `%` 不变。
fn uri(path: &str, query: &Value) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        if byte == b' ' || !byte.is_ascii() {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        } else {
            out.push(char::from(byte));
        }
    }
    let mut encoded = form_urlencoded::Serializer::new(String::new());
    for (key, value) in query.as_object().into_iter().flatten() {
        match value {
            Value::Null => {}
            Value::String(text) => {
                encoded.append_pair(key, text);
            }
            other => {
                encoded.append_pair(key, &other.to_string());
            }
        }
    }
    let query = encoded.finish();
    if query.is_empty() {
        out
    } else {
        format!("{out}?{query}")
    }
}

/// 与 Python 有意不同的响应，返回应有的状态码与说明；其余必须逐项一致。
fn intended_difference(request: &Value) -> Option<(u16, String)> {
    let logfile = text_or_empty(&request["query"]["logfile"]);
    // 日志目录内的符号链接、含 `..` 的文件名一律拒绝，即使最终仍落在日志目录内。
    if matches!(logfile, "inside.log" | "plugins/../moviepilot.log") {
        return Some(match text(&request["path"]) {
            "/system/logging" => (404, "Not Found".to_owned()),
            _ => (200, format!("日志文件不存在：{logfile}")),
        });
    }
    None
}

fn apply_progress(state: &AppState, action: &Value) {
    let store = state.scheduler().unwrap().progress_store().clone();
    let helper = store.helper(text(&action["key"]));
    let (message, data) = (action["text"].as_str(), action["data"].as_object());
    match text(&action["op"]) {
        "start" => helper.start(),
        "update" => helper.update(action["value"].as_f64(), message, data),
        // Python 的缺省值是 100；明确写空值才保留原进度。
        "end" => {
            let value = action.get("value").map_or(Some(100.0), Value::as_f64);
            helper.end(message.unwrap_or_default(), data, value);
        }
        other => panic!("未知操作 {other}"),
    }
}

/// 日志、进度与重启接口。
#[tokio::test]
async fn logs_match_python_contract() {
    let contract = contract("logs");
    let h = Harness::new("ops_logs", REPLAY).await;
    // 归档名使用本地时间，导出时的时区是东八区。
    let start: Timestamp = text(&contract["start"]).parse().unwrap();
    let stamp = format_local(start)
        .replace(['-', ':'], "")
        .replace(' ', "-");
    let expected = |value: &Value| -> Value {
        serde_json::from_str(&value.to_string().replace("20261210-160000", &stamp)).unwrap()
    };
    let (mut failures, mut steps, mut differences) = (Vec::new(), 0, 0);
    for scenario in list(&contract["scenarios"]) {
        let name = text(&scenario["name"]);
        h.clear_logs();
        for (index, step) in list(&scenario["steps"]).iter().enumerate() {
            steps += 1;
            if step.get("file").is_some() {
                touch(&h.logs(), step);
                continue;
            }
            if let Some(control) = step.get("control") {
                *h.restarts.can.lock().unwrap() = control["can"] == true;
                *h.restarts.result.lock().unwrap() = (
                    control["result"][0] == true,
                    text(&control["result"][1]).to_owned(),
                );
                h.restarts.calls.store(0, Ordering::SeqCst);
                continue;
            }
            let want = expected(&step["response"]);
            if let Some(actions) = step["actions"].as_array() {
                let path = match step["progress"].as_str() {
                    Some(key) => format!("/system/progress/{key}"),
                    None => uri("/system/logging", &step["stream"]),
                };
                let response = h.get(&path, "admin").await;
                assert_eq!(response.status(), StatusCode::OK);
                let headers = headers(&response);
                let mut body = response.into_body();
                let mut segments = vec![segment(&mut body).await.unwrap()];
                for action in actions {
                    if action.get("op").is_some() {
                        apply_progress(&h.state, action);
                    } else if !action.is_null() {
                        touch(&h.logs(), action);
                    }
                    segments.push(segment(&mut body).await.unwrap());
                }
                let got = shorten(&json!({"headers": headers, "segments": segments}));
                if got != want {
                    failures.push(format!("{name}#{index}\n  期望 {want}\n  实际 {got}"));
                }
                continue;
            }
            let request = &step["request"];
            let path = uri(text(&request["path"]), &request["query"]);
            let got = outcome(h.get(&path, text(&request["user"])).await).await;
            if let Some(restarts) = step.get("restarts") {
                assert_eq!(json!(h.restarts.calls.load(Ordering::SeqCst)), *restarts);
            }
            if want["json"].get("detail").is_some() {
                // 导出时没有挂上整个应用，未匹配的路由是框架自带的提示；这里只核对同样是 404。
                assert_eq!(got["status"], want["status"], "{request}: {got}");
                assert_eq!(got["json"]["success"], false, "{request}: {got}");
            } else if let Some((status, message)) = intended_difference(request) {
                assert_eq!(got["status"], status, "{request}: {got}");
                assert_eq!(got["json"]["message"], message, "{request}: {got}");
                assert_ne!(got, want, "{request}: 差异已不存在");
                differences += 1;
            } else if got != want {
                failures.push(format!(
                    "{name}#{index} {request}\n  期望 {want}\n  实际 {got}"
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(differences, 4);
    assert_eq!(json!(steps), contract["meta"]["steps"]);
}

fn write_tree(root: &Path, tree: &Value) {
    std::fs::remove_dir_all(root).unwrap();
    std::fs::create_dir(root).unwrap();
    for (path, content) in tree["files"].as_object().into_iter().flatten() {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text(content)).unwrap();
    }
    for (path, target) in tree["links"].as_object().into_iter().flatten() {
        std::os::unix::fs::symlink(text(target), root.join(path)).unwrap();
    }
}

/// 进程列表与网络流量。
#[tokio::test]
async fn host_information_matches_python_contract() {
    let contract = contract("host");
    assert_eq!(contract["page_size"], rustix::param::page_size());
    assert_eq!(
        contract["clock_ticks"],
        rustix::param::clock_ticks_per_second()
    );
    let h = Harness::new("ops_host", REPLAY).await;
    // 进程的运行时长按契约导出时的时刻计算。
    let now: Timestamp = text(&contract["now"]).parse().unwrap();
    let state = AppState::new(Arc::new(Health::default()), "/api/v1");
    state.set_auth(Arc::clone(&h.service));
    state.set_subscriptions(SubscriptionRuntime {
        clock: Arc::new(ManualClock::new(now)),
        ..SubscriptionRuntime::default()
    });
    state.set_operations(h.state.operations());
    let h = Harness {
        app: mp_api::router(state),
        ..h
    };
    let proc = h.sandbox.0.join("proc");
    for case in list(&contract["processes"]) {
        write_tree(&proc, &case["tree"]);
        let got = outcome(h.get("/dashboard/processes", "admin").await).await;
        assert!(!got.to_string().contains(text(&contract["secret"])));
        if case.get("intended").is_some() {
            // 解释器运行的脚本：Python 从命令行补全名称，这里不读命令行。
            assert_ne!(got, case["response"]);
            assert_eq!(got["json"]["data"][0]["name"], "a-very-long-pro");
        } else {
            assert_eq!(got, case["response"], "{}", case["name"]);
        }
    }
    for case in list(&contract["network"]) {
        let sample = |content: &Value| {
            let files = match content {
                Value::Null => json!({}),
                other => json!({"net/dev": other}),
            };
            write_tree(&proc, &json!({"files": files}));
            mp_api::procfs::traffic(&proc)
        };
        let (before, after) = (sample(&case["before"]), sample(&case["after"]));
        if case["response"]["status"] == 500 {
            assert!(before.is_err() && after.is_err(), "{}", case["name"]);
            let got = outcome(h.get("/dashboard/network", "admin").await).await;
            assert_eq!(got, case["response"], "{}", case["name"]);
            continue;
        }
        let change = mp_api::procfs::difference(&before.unwrap(), &after.unwrap());
        let count = list(&case["response"]["json"]["data"]).len();
        assert_eq!(
            json!(change[..count]),
            case["response"]["json"]["data"],
            "{}",
            case["name"]
        );
        // 接口本身：两次采样相同，结果为 0，条数与契约一致。
        let path = uri("/dashboard/network", &case["query"]);
        let got = outcome(h.get(&path, "admin").await).await;
        assert_eq!(
            got["json"]["data"],
            json!(vec![0; count]),
            "{}",
            case["name"]
        );
    }
    // `2` 版本用 API 令牌。
    let path = format!("/dashboard/network2?token={API_TOKEN}");
    write_tree(
        &proc,
        &json!({"files": {"net/dev": "\n\n lo: 1 0 0 0 0 0 0 0 2 0\n"}}),
    );
    let response = h.send(&path, None, None).await;
    assert_eq!(outcome(response).await["json"]["data"], json!([0, 0]));
    for (path, status) in [
        ("/dashboard/network2", StatusCode::UNAUTHORIZED),
        ("/dashboard/network2?token=x", StatusCode::UNAUTHORIZED),
        ("/dashboard/network", StatusCode::UNAUTHORIZED),
        ("/dashboard/processes", StatusCode::UNAUTHORIZED),
    ] {
        assert_eq!(h.send(path, None, None).await.status(), status, "{path}");
    }
    for path in ["/dashboard/network", "/dashboard/processes"] {
        let status = h.get(path, "user").await.status();
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
}

/// 重试等待不占真实时间。
struct NoWait(SystemHooks);

impl Hooks for NoWait {
    fn sleep(&self, _: SleepKind, _: f64) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn now(&self) -> f64 {
        self.0.now()
    }
    fn monotonic(&self) -> f64 {
        self.0.monotonic()
    }
    fn random_prefix(&self) -> String {
        self.0.random_prefix()
    }
    fn uuid4(&self) -> String {
        self.0.uuid4()
    }
    fn urandom(&self, size: usize) -> Vec<u8> {
        self.0.urandom(size)
    }
    fn getrandbits32(&self) -> u32 {
        self.0.getrandbits32()
    }
}

/// 只有标识以 `up` 开头的 `ClawBot` 已登录。
struct Logins(HashMap<String, Vec<u8>>);

impl StateStore for Logins {
    fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.0.get(key).cloned()
    }
    fn set(&self, _: &str, _: &[u8]) {}
    fn delete(&self, _: &str) {}
}

/// 本机替身：同时扮演 Emby、qBittorrent、Telegram、企业微信与 `ClawBot`。
async fn stand_in() -> String {
    async fn answer(State(seen): State<Arc<AtomicUsize>>, request: Request) -> Response {
        let path = request.uri().path().to_owned();
        let query = request.uri().query().unwrap_or_default().to_owned();
        let down = query.contains("down");
        let json = |value: Value| axum::Json(value).into_response();
        if path == "/api/v2/auth/login" {
            let form = request.into_body().collect().await.unwrap().to_bytes();
            return if form.starts_with(b"username=up") {
                ([(header::SET_COOKIE, "SID=sid; path=/")], "Ok.").into_response()
            } else {
                "Fails.".into_response()
            };
        }
        match path.as_str() {
            _ if path.ends_with("Users") && !down => {
                json(json!([{"Id": "1", "Name": "admin", "Policy": {"IsAdministrator": true}}]))
            }
            "/api/v2/app/version" => "v4.6.7".into_response(),
            "/api/v2/app/webapiVersion" => "2.9.3".into_response(),
            "/api/v2/app/preferences" => "{}".into_response(),
            "/api/v2/transfer/info" => json(json!({"dl_info_speed": 0})),
            "/cgi-bin/gettoken" if down => json(json!({"errcode": 40001, "errmsg": query})),
            "/cgi-bin/gettoken" if query.contains("raising") => {
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    // 初始化时成功，令牌立即过期。
                    return json(json!({"errcode": 0, "access_token": "t", "expires_in": 0}));
                }
                // 之后中断响应，客户端得不到结果。
                let broken = Err::<Vec<u8>, _>(std::io::Error::other("中断"));
                Body::from_stream(futures_util::stream::iter([broken])).into_response()
            }
            "/cgi-bin/gettoken" => {
                json(json!({"errcode": 0, "access_token": "t", "expires_in": 7200}))
            }
            _ if path.ends_with("/getMe") => {
                json(json!({"ok": true, "result": {"id": 1, "username": "bot"}}))
            }
            "/ilink/bot/getconfig" => json(json!({"ret": 0, "errcode": 0})),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }
    let app = Router::new()
        .fallback(answer)
        .with_state(Arc::new(AtomicUsize::new(0)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

/// 把样例里的实例写成真实配置；凭据里都带 [`SECRET`]。
fn instances(module: &str, items: &Value, server: &str) -> (&'static str, Value) {
    let config = |state: &str| match (module, state) {
        (_, "broken") => Value::Null,
        ("EmbyModule", _) => json!({"host": server, "apikey": format!("{state}-{SECRET}")}),
        ("QbittorrentModule", _) => {
            json!({"host": server, "username": state, "password": SECRET})
        }
        ("TelegramModule", "up") => {
            json!({"TELEGRAM_TOKEN": format!("1:{SECRET}"), "TELEGRAM_CHAT_ID": "1", "API_URL": server})
        }
        ("TelegramModule", _) => json!({"TELEGRAM_CHAT_ID": "1", "API_URL": server}),
        ("WechatModule", _) => {
            json!({"WECHAT_CORPID": state, "WECHAT_APP_SECRET": SECRET, "WECHAT_APP_ID": "1", "WECHAT_PROXY": server})
        }
        _ => json!({"WECHATCLAWBOT_BASE_URL": server}),
    };
    let (key, kind) = match module {
        "EmbyModule" => ("MediaServers", "emby"),
        "QbittorrentModule" => ("Downloaders", "qbittorrent"),
        "TelegramModule" => ("Notifications", "telegram"),
        "WechatModule" => ("Notifications", "wechat"),
        _ => ("Notifications", "wechatclawbot"),
    };
    let configs = list(items).iter().enumerate().map(|(index, item)| {
        let state = text(&item["state"]);
        json!({"id": format!("{state}-{index}"), "name": item["name"], "type": kind, "enabled": true, "config": config(state)})
    });
    (key, configs.collect())
}

/// 每个样例一套新的服务状态：下载器、媒体服务器与消息渠道都按当时的配置装配。
async fn module_app(h: &Harness, server: &str, scenario: &Value) -> (AppState, MessageService) {
    let state = AppState::new(Arc::new(Health::default()), "/api/v1");
    state.set_auth(Arc::clone(&h.service));
    state.set_operations(h.state.operations());
    if let Some(count) = scenario["indexers"].as_u64() {
        state.set_sites_api(Arc::new(Sites(usize::try_from(count).unwrap())));
    }
    let clients = messaging::client_deps(&state, &h.service)
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    let login = json!({"bot_token": SECRET, "base_url": server}).to_string();
    let logins = (0..4).map(|index| {
        let key = mp_notify::clawbot::bot::cache_key(&format!("up-{index}"));
        (key, login.clone().into_bytes())
    });
    let mut env = clients.env.clone();
    env.hooks = Arc::new(NoWait(SystemHooks::default()));
    env.trust_env = false;
    let messages = MessageService::new(MessageDeps {
        pool: h.pool.clone(),
        clock: Arc::new(SystemClock),
        tz: TimeZone::UTC,
        superuser: "admin".into(),
        bus: None,
        hostname: "host".into(),
        clients: ClientDeps {
            env,
            clawbot_store: Arc::new(Logins(logins.collect())),
            ..clients
        },
    });
    messages.start().await.unwrap();
    state.set_messages(&h.service, messages.clone());
    (state, messages)
}

/// 模块连接测试；登录用户都可以调用。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn module_tests_match_python_contract() {
    let contract = contract("modules");
    let mut h = Harness::new("ops_modules", REPLAY).await;
    let server = stand_in().await;
    let root = h.sandbox.0.join("media");
    for dir in ["download", "library"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let root = root.display().to_string();
    h.configure(
        "Storages",
        &json!([
            {"id": "local", "type": "local", "name": "本地", "config": {}},
            {"id": "st-local", "type": "local", "name": "本地二", "config": {}},
        ]),
    )
    .await;
    let mut failures = Vec::new();
    for scenario in list(&contract["scenarios"]) {
        let (name, module) = (text(&scenario["name"]), text(&scenario["module"]));
        for key in ["MediaServers", "Downloaders", "Notifications"] {
            h.configure(key, &Value::Null).await;
        }
        if let Some(items) = scenario.get("instances") {
            let (key, value) = instances(module, items, &server);
            h.configure(key, &value).await;
        }
        let directories = scenario["directories"].to_string();
        let directories: Value =
            serde_json::from_str(&directories.replace("{root}", &root)).unwrap();
        h.configure("Directories", &directories).await;
        let enabled = if scenario.get("disabled").is_none() {
            "true"
        } else {
            "false"
        };
        h.change_settings(&[("FANART_ENABLE", enabled)]);
        let status = scenario["status"].as_u64();
        *h.probe.status.lock().unwrap() = status.map(|status| u16::try_from(status).unwrap());
        h.probe.requests.lock().unwrap().clear();

        let (state, messages) = module_app(&h, &server, scenario).await;
        h.app = mp_api::router(state);
        let got = outcome(
            h.get(&format!("/system/moduletest/{module}"), "admin")
                .await,
        )
        .await;
        messages.stop().await;
        assert!(!got.to_string().contains(SECRET), "{name}: {got}");
        let got: Value = serde_json::from_str(&got.to_string().replace(&root, "{root}")).unwrap();
        let sent: Vec<Value> = h
            .probe
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| json!({"url": r.url, "ua": r.user_agent, "proxies": r.proxy}))
            .collect();
        assert_eq!(json!(sent), scenario["requests"], "{name}");

        let mut want = scenario["response"].clone();
        let template = text(&want["json"]["message"]).to_owned();
        if let Some((before, after)) = template.split_once("{error}") {
            // 初始化失败的原因是本仓的说明，只核对它出现在规定的位置。
            let message = text(&got["json"]["message"]);
            let reason = message
                .strip_prefix(before)
                .and_then(|rest| rest.strip_suffix(after));
            assert!(reason.is_some_and(|r| !r.is_empty()), "{name}: {message}");
            want["json"]["message"] = json!(message);
        }
        if got != want {
            failures.push(format!("{name}\n  期望 {want}\n  实际 {got}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
    // 未登录不能触发连接测试。
    let response = h.send("/system/moduletest/FanartModule", None, None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// 地址指向带账号的代理、企业微信机器人模式：说明里没有凭据。
#[tokio::test]
async fn module_failures_reveal_no_credentials() {
    let mut h = Harness::new("ops_secrets", REPLAY).await;
    let bot = json!([{"id": "1", "name": SECRET, "type": "wechat", "enabled": true,
        "config": {"WECHAT_MODE": "bot", "WECHAT_BOT_SECRET": SECRET}}]);
    h.configure("Notifications", &bot).await;
    let domain = format!("user:{SECRET}@api.tmdb.example");
    h.change_settings(&[("TMDB_API_DOMAIN", &domain), ("TMDB_API_KEY", SECRET)]);
    let (state, messages) = module_app(&h, "http://127.0.0.1:1", &json!({})).await;
    h.app = mp_api::router(state);
    for (module, status, message) in [
        (
            "WechatModule",
            None,
            "模块初始化或重载失败：智能机器人模式尚未支持",
        ),
        (
            "TheMovieDbModule",
            None,
            "***@api.tmdb.example 网络连接失败",
        ),
        (
            "TheMovieDbModule",
            Some(204),
            "无法连接 ***@api.tmdb.example，错误码：204",
        ),
    ] {
        *h.probe.status.lock().unwrap() = status;
        let got = outcome(
            h.get(&format!("/system/moduletest/{module}"), "admin")
                .await,
        )
        .await;
        assert_eq!(got["json"]["message"], message);
    }
    messages.stop().await;
}

const LOG_PATHS: [&str; 3] = [
    "/system/logging",
    "/system/logging?length=-1",
    "/system/logging/download/moviepilot",
];

/// 日志只认超级管理员的资源令牌；缺少、用途不对、过期或属于普通用户的都拒绝，内容不外泄。
#[tokio::test]
async fn logs_require_a_superuser_resource_token() {
    let h = Harness::new("ops_auth", STRICT).await;
    std::fs::write(h.logs().join("moviepilot.log"), "【INFO】机密内容\n").unwrap();
    let access = h.token("admin", Purpose::Authentication, None);
    let resource = h.token("admin", Purpose::Resource, None);
    let expired = {
        let claims = TokenClaims {
            purpose: Purpose::Resource,
            expires_delta: Some(1),
            ..h.claims("admin")
        };
        create_access_token(&h.service.token_config(), &claims, unix_now() - 60.0).unwrap()
    };
    // 令牌里自称超级管理员，但账号不是。
    let forged = {
        let claims = TokenClaims {
            purpose: Purpose::Resource,
            super_user: Some(true),
            ..h.claims("user")
        };
        create_access_token(&h.service.token_config(), &claims, unix_now()).unwrap()
    };
    let user = h.token("user", Purpose::Resource, None);
    let secret = |content: Vec<u8>| String::from_utf8_lossy(&content).contains("机密");
    for path in LOG_PATHS.into_iter().chain(["/system/progress/search"]) {
        for (bearer, cookie) in [
            (None, None),
            (Some(&access), None),
            (None, Some(&access)),
            (Some(&resource), None),
            (None, Some(&expired)),
            (None, Some(&format!("{resource}x"))),
        ] {
            let response = h
                .send(path, bearer.map(String::as_str), cookie.map(String::as_str))
                .await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
            assert!(!secret(bytes(response).await));
        }
    }
    for path in LOG_PATHS {
        for cookie in [&user, &forged] {
            let response = h.send(path, None, Some(cookie)).await;
            assert!(response.status().is_client_error(), "{path}");
            assert!(!secret(bytes(response).await));
        }
        let response = h.send(path, None, Some(&resource)).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
    for (path, user, status) in [
        ("/system/logs/read", "user", StatusCode::FORBIDDEN),
        ("/system/restart", "user", StatusCode::FORBIDDEN),
        ("/system/logs/read", "admin", StatusCode::OK),
    ] {
        assert_eq!(h.get(path, user).await.status(), status, "{path}");
        let anonymous = h.send(path, None, Some(&resource)).await;
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    assert_eq!(h.restarts.calls.load(Ordering::SeqCst), 0);
}

/// 各种写法的穿越都读不到日志目录之外的文件；流打开之后换成符号链接也一样。
#[tokio::test]
async fn files_outside_the_log_directory_are_unreachable() {
    let h = Harness::new("ops_escape", STRICT).await;
    let logs = h.logs();
    std::fs::create_dir(logs.join("plugins")).unwrap();
    for path in ["../secret.log", "../../secret.log", "note.txt", "app.log.1"] {
        std::fs::write(logs.join(path), "机密内容\n").unwrap();
    }
    std::os::unix::fs::symlink("../secret.log", logs.join("link.log")).unwrap();
    std::os::unix::fs::symlink("..", logs.join("plugins/up")).unwrap();
    let outside = h.sandbox.0.join("secret.log").display().to_string();
    let names = [
        "..%2Fsecret.log",
        "%2e%2e%2fsecret.log",
        "..%252Fsecret.log",
        "%2E%2E%5Csecret.log",
        "plugins%2F..%2F..%2Fsecret.log",
        "plugins%2Fup%2F..%2Fsecret.log",
        "plugins%2Fup%2Fsecret.log",
        "%2F..%2Fsecret.log",
        ".%2F%2E%2E%2Fsecret.log",
        "%EF%BC%8E%EF%BC%8E%2Fsecret.log",
        "secret.log%00.log",
        "note.txt",
        "note.txt%00.log",
        "app.log.1",
        "link.log",
        &outside.replace('/', "%2F"),
        "file:%2F%2F%2Fetc%2Fpasswd",
    ];
    for name in names {
        for path in [
            format!("/system/logging?length=-1&logfile={name}"),
            format!("/system/logging?logfile={name}"),
            format!("/system/logs/read?logfile={name}"),
            format!("/system/logging/download/{name}"),
        ] {
            let response = h.get(&path, "admin").await;
            let reading = path.starts_with("/system/logs/read");
            assert_eq!(response.status().is_client_error(), !reading, "{path}");
            let content = String::from_utf8(bytes(response).await).unwrap();
            assert!(!content.contains("机密"), "{path}");
            assert!(!content.contains("\"success\":true"), "{path}: {content}");
        }
    }
    let path = logs.join("moviepilot.log");
    std::fs::write(&path, "正常\n").unwrap();
    let mut body = h.get("/system/logging", "admin").await.into_body();
    let first = segment(&mut body).await.unwrap();
    assert_eq!(first, format!("data: 正常\n\n{KEEPALIVE}"));
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("../secret.log", &path).unwrap();
    assert_eq!(
        segment(&mut body).await.as_deref(),
        Some("data: 日志读取异常: moviepilot.log\n\n")
    );
    assert_eq!(segment(&mut body).await, None);
}

/// 本进程的物理内存峰值（KiB）。
fn peak_memory() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// 数百 MiB 的日志：全文、归档、末尾查询与跟随都不整个读进内存，慢客户端也不会让内容堆积。
#[tokio::test]
async fn huge_logs_are_streamed() {
    const SIZE: u64 = 400 * 1024 * 1024;
    let h = Harness::new("ops_huge", REPLAY).await;
    let path = h.logs().join("moviepilot.log");
    // 稀疏文件，只有末尾一行占用磁盘。
    let mut file = std::fs::File::create(&path).unwrap();
    file.set_len(SIZE).unwrap();
    std::io::Seek::seek(&mut file, std::io::SeekFrom::End(0)).unwrap();
    std::io::Write::write_all(&mut file, "\n【INFO】末尾\n".as_bytes()).unwrap();
    let before = peak_memory();
    let mut full = h
        .get("/system/logging?length=-1", "admin")
        .await
        .into_body();
    let first = segment(&mut full).await.unwrap();
    assert!(first.starts_with("\n【INFO】末尾"), "{first:?}");
    let mut read = 0_u64;
    while read < SIZE / 4 {
        read += segment(&mut full).await.unwrap().len() as u64;
    }
    drop(full);
    let mut archive = h
        .get("/system/logging/download/moviepilot", "admin")
        .await
        .into_body();
    for _ in 0..4 {
        archive.frame().await.unwrap().unwrap();
    }
    drop(archive);
    let tail = outcome(h.get("/system/logs/read?tail=1", "admin").await).await;
    assert_eq!(tail["json"]["data"]["content"], "【INFO】末尾");
    assert_eq!(tail["json"]["data"]["scan_truncated"], true);
    let mut follow = h.get("/system/logging?length=1", "admin").await.into_body();
    let line = segment(&mut follow).await.unwrap();
    assert_eq!(line, format!("data: 【INFO】末尾\n\n{KEEPALIVE}"));
    let grown = peak_memory().saturating_sub(before);
    assert!(grown < 100 * 1024, "内存峰值增加了 {grown} KiB");
}

/// 名额用完时拒绝新的连接；断开后立即可用；日志与进度分开计算，进度不能挤占日志。
#[tokio::test]
async fn connections_are_limited_and_released() {
    let (logs, progress) = (StreamSlots::new(2), StreamSlots::new(1));
    let slots = (logs.clone(), progress.clone());
    let h = Harness::with("ops_slots", REPLAY, |runtime| {
        runtime.log_streams = slots.0;
        runtime.progress_streams = slots.1;
    })
    .await;
    std::fs::write(h.logs().join("moviepilot.log"), "正常\n").unwrap();
    let first = h.get("/system/logging", "admin").await;
    // 全文还没有取走时同样占用名额。
    let second = h.get("/system/logging?length=-1", "admin").await;
    let third = h.get("/system/progress/search", "user").await;
    assert_eq!(third.status(), StatusCode::OK);
    assert_eq!((logs.available(), progress.available()), (0, 0));
    for (path, user) in [
        (LOG_PATHS[0], "admin"),
        (LOG_PATHS[1], "admin"),
        (LOG_PATHS[2], "admin"),
        ("/system/progress/other", "user"),
    ] {
        let response = h.get(path, user).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{path}");
    }
    drop(first);
    assert_eq!(logs.available(), 1);
    let again = h.get(LOG_PATHS[2], "admin").await;
    assert_eq!(unzip(&bytes(again).await).len(), 1);
    assert_eq!(bytes(second).await, "\n正常".as_bytes());
    drop(third);
    assert_eq!((logs.available(), progress.available()), (2, 1));
    // 失败的请求不占用名额。
    for path in [
        "/system/logging?logfile=missing.log",
        "/system/logging/download/x",
    ] {
        assert_eq!(h.get(path, "admin").await.status(), StatusCode::NOT_FOUND);
    }
    assert_eq!(logs.available(), 2);
}

/// 停机后实时流都结束；令牌过期、账号停用或降权后也结束，不再输出之后的内容。
#[tokio::test]
async fn streams_end_on_shutdown_and_lost_access() {
    let h = Harness::new("ops_end", STRICT).await;
    let log = h.logs().join("moviepilot.log");
    let write = |content: &str| std::fs::write(&log, content).unwrap();
    write("正常\n");
    let (log_path, progress_path) = ("/system/logging", "/system/progress/search");
    for (reason, path, change, restore) in [
        (
            "停用",
            log_path,
            "UPDATE \"user\" SET is_active = false WHERE name = 'admin'",
            "UPDATE \"user\" SET is_active = true WHERE name = 'admin'",
        ),
        (
            "降权",
            log_path,
            "UPDATE \"user\" SET is_superuser = false WHERE name = 'admin'",
            "UPDATE \"user\" SET is_superuser = true WHERE name = 'admin'",
        ),
        (
            "进度：停用",
            progress_path,
            "UPDATE \"user\" SET is_active = false WHERE name = 'admin'",
            "UPDATE \"user\" SET is_active = true WHERE name = 'admin'",
        ),
    ] {
        let mut body = h.get(path, "admin").await.into_body();
        for _ in 0..3 {
            assert!(segment(&mut body).await.is_some(), "{reason}");
        }
        h.execute(change).await;
        write("之后的机密\n");
        assert_eq!(segment(&mut body).await, None, "{reason}");
        h.execute(restore).await;
        write("正常\n");
    }
    let short = h.token("admin", Purpose::Resource, Some(3));
    let mut body = h.send(log_path, None, Some(&short)).await.into_body();
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while segment(&mut body).await.is_some() {
        assert!(tokio::time::Instant::now() < deadline, "令牌过期后没有结束");
    }
    let mut open = Vec::new();
    for path in [log_path, progress_path] {
        let mut body = h.get(path, "admin").await.into_body();
        assert!(segment(&mut body).await.is_some());
        open.push(body);
    }
    h.stop.stop();
    for mut body in open {
        assert_eq!(segment(&mut body).await, None);
    }
    let slots = h.state.operations();
    assert_eq!(slots.log_streams.available(), 32);
    assert_eq!(slots.progress_streams.available(), 128);
}

/// 实时流存续期间不占用数据库连接。
#[tokio::test]
async fn streams_hold_no_database_connection() {
    let h = Harness::new("ops_pool", REPLAY).await;
    std::fs::write(h.logs().join("moviepilot.log"), "正常\n").unwrap();
    let mut open = Vec::new();
    for _ in 0..30 {
        let mut body = h.get("/system/logging", "admin").await.into_body();
        assert!(segment(&mut body).await.is_some());
        open.push(body);
    }
    // 用完的连接由后台任务归还，稍等即可；流都还开着。
    let returned = async {
        while h.pool.num_idle() < h.pool.size() as usize {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(PATIENCE, returned)
        .await
        .expect("实时流占用着数据库连接");
    drop(open);
    assert_eq!(h.state.operations().log_streams.available(), 32);
}
