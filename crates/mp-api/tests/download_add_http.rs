//! 手动添加下载接口的契约回放（工单 #56）。
//!
//! `contracts/download_add/api.json` 由 `scripts/export_download_add_contract.py` 在 Python 版上导出：对模拟
//! qBittorrent `WebUI` 的三个版本画像，每组场景先启动按录制顺序应答的模拟服务、按契约装配下载器模块（临时
//! 标签按序生成）并清空下载记录、失败、待确认与 Outbox 表，再以契约主体依次请求 `POST /download/` 与
//! `POST /download/add`。这里在临时库上建同名用户，系统配置取契约中的 `Directories`、`Storages` 与本次
//! 模拟服务的 `Downloaders`；种子文件由测试内的站点模拟服务按路径提供；识别服务按来源与编号返回契约中的
//! 固定结果（按元数据识别为空）并记录调用参数；提交链注入固定时钟、时区与下载事实标识，通知与系统消息、
//! `DownloadAdded` 的即时投递都记录下来。
//!
//! 逐项比较状态码与响应体、识别调用与消息，场景结束时比较五张表、即时投递的事件键、站点请求路径、
//! 模拟服务收到的请求序列、等待记录与生成的临时标签。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

#[path = "../../mp-downloader/tests/common/mod.rs"]
mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use base64::Engine as _;
use common::{MockServer, RecordingSleeper};
use http_body_util::BodyExt;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_api::download_submit::{ComposeOptions, PublishFn};
use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery, ParseConfig};
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_download::DownloaderRuntime;
use mp_download::records::settlement::Occurrence;
use mp_download::submission::{DownloadContext, TorrentInfo};
use mp_download::submission::{DownloadMessenger, NotificationMessage};
use mp_downloader::qbittorrent::{ClientDeps, ModuleDeps, QbittorrentModule};
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_resource::service::SitesApi;
use mp_runtime::clock::ManualClock;
use mp_sitebridge::BridgeError;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const ROOT: &str = "<root>";
const TABLES: [&str; 5] = [
    "downloadhistory",
    "downloadfiles",
    "downloadfailure",
    "downloadpending",
    "outboxmessage",
];

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/download_add/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）；路径经规范化，与 Python 侧 `tempfile.mkdtemp` 一样不含符号链接。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("mp-api-{label}-{}-{n}", std::process::id()));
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

/// 导出脚本 `_normalize`：临时根目录写成 `<root>`，站点模拟服务端口写成 `<site_port>`。
fn normalize(value: &Value, root: &str, site_port: u16) -> Value {
    match value {
        Value::String(text) => Value::String(
            text.replace(root, ROOT)
                .replace(&format!("127.0.0.1:{site_port}"), "127.0.0.1:<site_port>"),
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| normalize(v, root, site_port))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), normalize(v, root, site_port)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn denormalize(value: &Value, root: &str, site_port: u16) -> Value {
    match value {
        Value::String(text) => Value::String(
            text.replace(ROOT, root)
                .replace("<site_port>", &site_port.to_string()),
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| denormalize(v, root, site_port))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), denormalize(v, root, site_port)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// 有意差异：已完成的 `download.added` 去掉站点 Cookie、浏览器标识、下载地址与详情页（`mp_outbox`），Python 一直留着。
/// 只改这一种记录；待投递的记录仍逐项比较。返回改动的条数。
fn without_credentials(tables: &mut Value) -> usize {
    let mut changed = 0;
    for row in tables["outboxmessage"].as_array_mut().unwrap() {
        if row["status"] != "completed" || row["topic"] != "download.added" {
            continue;
        }
        let torrent = &mut row["payload"]["context"]["torrent_info"];
        assert!(torrent["enclosure"].is_string());
        for field in ["site_cookie", "site_ua", "enclosure", "page_url"] {
            assert!(torrent.get(field).is_some(), "{field}");
            torrent[field] = Value::Null;
        }
        changed += 1;
    }
    changed
}

/// 收集全部日志的文字；下载在别的线程上执行，要设成整个测试程序的默认订阅者。
#[derive(Debug, Clone, Default)]
struct Logs(Arc<Mutex<String>>);

impl tracing::field::Visit for Logs {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        writeln!(self.0.lock().unwrap(), "{field}={value:?}").unwrap();
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Logs {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        // 数据库驱动逐条记录语句，量大且与此无关。
        if !event.metadata().target().starts_with("sqlx") {
            event.record(&mut self.clone());
        }
    }
}

/// `MediaInfo(**spec)`。
fn media_from_spec(spec: &Value) -> Option<MediaInfo> {
    let Value::Object(map) = spec else {
        return None;
    };
    let mut media = MediaInfo::new();
    for (key, value) in map {
        match key.as_str() {
            "type" => media.set_type(value.as_str().and_then(MediaType::from_zh)),
            "category" | "library_category" => {}
            _ => media.set(key, value.clone()),
        }
    }
    let truthy = |key: &str| {
        map.get(key)
            .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
    };
    if let Some(category) = truthy("library_category").or_else(|| truthy("category")) {
        media.set("library_category", category.clone());
    }
    Some(media)
}

/// 识别替身：按来源与编号返回契约中的固定结果并记录调用参数；按元数据识别为空。
#[derive(Debug)]
struct ContractRecognizer {
    options: Arc<ParseOptions>,
    recognized: Map<String, Value>,
    calls: Mutex<Vec<Value>>,
}

impl ContractRecognizer {
    fn explicit(
        &self,
        mtype: Option<MediaType>,
        media_source: &str,
        media_id: &str,
        episode_group: Option<&str>,
    ) -> Option<MediaInfo> {
        let mut call = json!({
            "method": "recognize_media",
            "media_id": media_id,
            "media_source": media_source,
        });
        if let Some(mtype) = mtype {
            call["mtype"] = json!(mtype.as_str());
        }
        if let Some(group) = episode_group {
            call["episode_group"] = json!(group);
        }
        self.calls.lock().unwrap().push(call);
        self.recognized.get(media_id).and_then(media_from_spec)
    }
}

impl MediaRecognizer for ContractRecognizer {
    fn parse_options(&self) -> Arc<ParseOptions> {
        Arc::clone(&self.options)
    }

    fn recognize_by_path<'a>(
        &'a self,
        _path: &'a str,
    ) -> BoxFuture<'a, Result<(MetaInfo, Option<MediaInfo>), String>> {
        Box::pin(async { Err("未使用".to_owned()) })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        _meta: &'a mut MetaInfo,
        query: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        self.calls.lock().unwrap().push(json!({
            "method": "recognize_by_meta",
            "media_source": query.media_source,
            "obtain_images": false,
        }));
        Box::pin(async { Ok(None) })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        _tmdbid: Option<i64>,
        _season: i64,
        _episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { Vec::new() })
    }

    fn recognize_media<'a>(
        &'a self,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let media = self.explicit(mtype, media_source, media_id, episode_group);
        Box::pin(async move { Ok(media) })
    }

    fn recognize_media_with_meta<'a>(
        &'a self,
        _meta: &'a mut MetaInfo,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let media = self.explicit(mtype, media_source, media_id, episode_group);
        Box::pin(async move { Ok(media) })
    }
}

/// 记录通知与系统消息（与导出脚本相同：系统消息在前）。
#[derive(Default)]
struct RecordingMessenger {
    system: Mutex<Vec<Value>>,
    messages: Mutex<Vec<Value>>,
}

impl RecordingMessenger {
    fn take(&self) -> Vec<Value> {
        let mut out: Vec<Value> = self.system.lock().unwrap().drain(..).collect();
        out.extend(self.messages.lock().unwrap().drain(..));
        out
    }
}

impl DownloadMessenger for RecordingMessenger {
    fn post_message(&self, message: NotificationMessage) -> BoxFuture<'_, ()> {
        let mut record = Map::new();
        record.insert("kind".into(), json!("message"));
        record.extend(message.model_dump());
        self.messages.lock().unwrap().push(Value::Object(record));
        Box::pin(async {})
    }

    fn system_message<'a>(&'a self, text: &'a str, title: &'a str) -> BoxFuture<'a, ()> {
        self.system.lock().unwrap().push(json!({
            "kind": "system", "text": text, "title": title, "role": "system", "level": "error",
        }));
        Box::pin(async {})
    }
}

/// 固定的下载事实标识（导出脚本把 `uuid4` 固定为同一值）。
struct FixedOccurrence(String);

impl Occurrence for FixedOccurrence {
    fn next_hex(&self) -> String {
        self.0.clone()
    }
}

type SiteLog = Arc<Mutex<Vec<String>>>;

/// 站点模拟服务：按路径返回种子内容，其余 404；分别记录请求行（方法与路径）与收到的 Cookie（没有时为空）。
async fn start_site(served: Map<String, Value>) -> (u16, SiteLog, SiteLog) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let served = Arc::new(served);
    let requests = Arc::clone(&log);
    let cookie_log: SiteLog = Arc::default();
    let seen = Arc::clone(&cookie_log);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let served = Arc::clone(&served);
            let requests = Arc::clone(&requests);
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0_u8; 4096];
                while !buffer.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buffer).to_string();
                let line = head.lines().next().unwrap_or_default().to_owned();
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_owned();
                let path = parts.next().unwrap_or_default().to_owned();
                requests.lock().unwrap().push(format!("{method} {path}"));
                let cookie = head.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("cookie")
                        .then(|| value.trim().to_owned())
                });
                seen.lock().unwrap().push(cookie.unwrap_or_default());
                let key = path.split('?').next().unwrap_or_default();
                let (status, ctype, body) = match served.get(key).and_then(Value::as_str) {
                    Some(b64) => (
                        "200 OK",
                        "application/x-bittorrent",
                        base64::engine::general_purpose::STANDARD
                            .decode(b64)
                            .unwrap(),
                    ),
                    None => ("404 Not Found", "text/plain", b"Not Found".to_vec()),
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                if method != "HEAD" {
                    let _ = stream.write_all(&body).await;
                }
                let _ = stream.shutdown().await;
            });
        }
    });
    (port, log, cookie_log)
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&bytes)}));
    (status, body)
}

async fn execute(pool: &PgPool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

async fn set_config(pool: &PgPool, key: &str, value: &Value) {
    sqlx::query("DELETE FROM systemconfig WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
        .bind(key)
        .bind(value.to_string())
        .execute(pool)
        .await
        .unwrap();
}

async fn reset_tables(pool: &PgPool) {
    for table in TABLES {
        execute(pool, &format!("DELETE FROM {table}")).await;
        execute(
            pool,
            &format!("SELECT setval(pg_get_serial_sequence('{table}', 'id'), 1, false)"),
        )
        .await;
    }
}

async fn tables(pool: &PgPool) -> Value {
    let mut out = Map::new();
    for table in TABLES {
        let columns = support::contract_columns(pool, table).await.join(", ");
        let raw: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT coalesce(json_agg(t ORDER BY t.id), '[]')::text FROM (SELECT {columns} FROM {table}) t"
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
    config: TempDir,
    _sandbox: TempDir,
    root: String,
    site_port: u16,
    site_requests: SiteLog,
    site_cookies: SiteLog,
    pool: PgPool,
    service: Arc<AuthService>,
    tokens: Map<String, Value>,
    recognizer: Arc<ContractRecognizer>,
    options: Arc<ParseOptions>,
    messenger: Arc<RecordingMessenger>,
    published: Arc<Mutex<Vec<String>>>,
    clock: Arc<ManualClock>,
    tz: TimeZone,
    occurrence: String,
    torrent_tag: String,
}

/// 一组场景的应用与本组生成的临时标签。
struct ScenarioApp {
    router: Router,
    state: AppState,
    tags: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("download_add_http").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new("download-add-sandbox");
        let config = TempDir::new("download-add-config");
        let home = config.0.display().to_string();
        for dir in ["config", "secrets", "public"] {
            std::fs::create_dir_all(config.0.join(dir)).unwrap();
        }
        let root = sandbox.0.display().to_string();
        let (site_port, site_requests, site_cookies) =
            start_site(contract["served"].as_object().unwrap().clone()).await;
        let settings = Settings::load_with(
            Environment::new([
                ("CONFIG_DIR".to_owned(), format!("{home}/config")),
                (
                    "MOVIEPILOT_SECRETS_DIR".to_owned(),
                    format!("{home}/secrets"),
                ),
                ("HOME".to_owned(), home.clone()),
            ]),
            vec![(
                "FRONTEND_PATH".to_owned(),
                PyValue::str(format!("{home}/public")),
            )],
        )
        .unwrap();
        let options = ParseConfig::default().parse_options(&settings);
        let torrent_tag = settings.torrent_tag.clone();
        assert_eq!(json!(torrent_tag), contract["torrent_tag"]);
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let recognizer = Arc::new(ContractRecognizer {
            options: Arc::clone(&options),
            recognized: contract["recognized"].as_object().unwrap().clone(),
            calls: Mutex::new(Vec::new()),
        });
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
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
        let config_values = denormalize(&contract["system_config"], &root, site_port);
        for (key, value) in config_values.as_object().unwrap() {
            set_config(&pool, key, value).await;
        }
        let mut tokens = Map::new();
        for principal in principals {
            let name = principal["name"].as_str().unwrap();
            tokens.insert(name.to_owned(), json!(login(&app, name).await));
        }
        let now: Timestamp = contract["fixed_now"].as_str().unwrap().parse().unwrap();
        Self {
            _db: db,
            config,
            _sandbox: sandbox,
            root,
            site_port,
            site_requests,
            site_cookies,
            pool,
            service,
            tokens,
            recognizer,
            options,
            messenger: Arc::new(RecordingMessenger::default()),
            published: Arc::new(Mutex::new(Vec::new())),
            clock: Arc::new(ManualClock::new(now)),
            tz: TimeZone::get(contract["timezone"].as_str().unwrap()).unwrap(),
            occurrence: contract["occurrence"].as_str().unwrap().to_owned(),
            torrent_tag,
        }
    }

    /// 本组场景的应用：新的应用状态、按本次模拟服务装配的下载器模块与提交链。
    async fn app(&self, downloaders: Value, sleeper: Arc<RecordingSleeper>) -> ScenarioApp {
        set_config(&self.pool, "Downloaders", &downloaders).await;
        // 种子缓存（`TEMP_PATH`）每组场景清空，与导出脚本一致。
        let _ = std::fs::remove_dir_all(self.config.0.join("config/temp"));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&self.service));
        state.set_recognizer(self.recognizer.clone());
        let tag = self.torrent_tag.clone();
        let tags = Arc::new(Mutex::new(Vec::<String>::new()));
        let snapshot = Arc::new(downloaders);
        let config_reader: Arc<dyn Fn() -> Value + Send + Sync> =
            Arc::new(move || (*snapshot).clone());
        let module = Arc::new(QbittorrentModule::new(ModuleDeps {
            config_reader: Arc::clone(&config_reader),
            torrent_tag: Arc::new(move || tag.clone()),
            meta_options: Arc::clone(&self.options),
            client: ClientDeps {
                sleeper,
                trust_env: false,
            },
            random_string: {
                let tags = Arc::clone(&tags);
                Arc::new(move |length| {
                    let mut list = tags.lock().unwrap();
                    let tag: String = format!("MPTAG{:05}", list.len() + 1)
                        .chars()
                        .take(length)
                        .collect();
                    list.push(tag.clone());
                    tag
                })
            },
        }));
        module.init_module().await.unwrap();
        state.set_downloader(DownloaderRuntime::new(module, config_reader));
        let published = Arc::clone(&self.published);
        let publish: PublishFn = Arc::new(move |payload: Map<String, Value>| {
            published.lock().unwrap().push(
                payload
                    .get("idempotency_key")
                    .and_then(Value::as_str)
                    .unwrap_or("None")
                    .to_owned(),
            );
            Box::pin(async { Ok(true) })
        });
        let submitter = mp_api::download_submit::compose(
            &state,
            &self.service,
            ComposeOptions {
                clock: self.clock.clone(),
                tz: self.tz.clone(),
                occurrence: Arc::new(FixedOccurrence(self.occurrence.clone())),
                messenger: self.messenger.clone(),
                publish: Some(publish),
                ..ComposeOptions::default()
            },
        )
        .await
        .unwrap();
        state.set_download_submitter(Arc::new(submitter)).await;
        ScenarioApp {
            router: mp_api::router(state.clone()),
            state,
            tags,
        }
    }

    async fn request(&self, app: &Router, request: &Value) -> Value {
        let request = denormalize(request, &self.root, self.site_port);
        let user = request["user"].as_str().unwrap();
        let builder = Request::builder()
            .method(request["method"].as_str().unwrap())
            .uri(format!("/api/v1{}", request["path"].as_str().unwrap()))
            .header("authorization", self.tokens[user].as_str().unwrap())
            .header("content-type", "application/json");
        let body = if let Some(raw) = request.get("raw").and_then(Value::as_str) {
            Body::from(raw.to_owned())
        } else {
            Body::from(
                request
                    .get("body")
                    .cloned()
                    .unwrap_or(Value::Null)
                    .to_string(),
            )
        };
        let (status, body) = send(app, builder.body(body).unwrap()).await;
        json!({"status": status.as_u16(), "json": body})
    }

    fn normalize(&self, value: &Value) -> Value {
        normalize(value, &self.root, self.site_port)
    }
}

fn check(failures: &mut Vec<String>, label: &str, actual: &Value, expected: &Value) {
    if !common::json_equal(actual, expected) {
        failures.push(format!("{label}：\n  期望 {expected}\n  实际 {actual}"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_add_api_matches_python_contract() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let logs = Logs::default();
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(logs.clone()))
        .unwrap();
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let mut failures = Vec::new();
    let mut cleared = 0;
    for profile in contract["profiles"].as_array().unwrap() {
        let profile_name = profile["name"].as_str().unwrap();
        for scenario in profile["scenarios"].as_array().unwrap() {
            let name = format!("{profile_name}/{}", scenario["name"].as_str().unwrap());
            let recorded = scenario["qbittorrent"].as_array().unwrap();
            let server = MockServer::start(recorded).await;
            let downloaders = denormalize(
                &server.substitute(&contract["downloaders"]),
                &harness.root,
                harness.site_port,
            );
            reset_tables(&harness.pool).await;
            harness.published.lock().unwrap().clear();
            harness.site_requests.lock().unwrap().clear();
            let sleeper = Arc::new(RecordingSleeper::default());
            let app = harness.app(downloaders, Arc::clone(&sleeper)).await;
            for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
                harness.recognizer.calls.lock().unwrap().clear();
                harness.messenger.take();
                let actual = harness.request(&app.router, &exchange["request"]).await;
                let label = format!(
                    "{name} #{index} {}",
                    exchange["request"]["path"].as_str().unwrap_or_default()
                );
                check(
                    &mut failures,
                    &format!("{label} 响应"),
                    &server.normalize(&harness.normalize(&actual)),
                    &exchange["response"],
                );
                let calls = harness.normalize(&Value::Array(
                    harness.recognizer.calls.lock().unwrap().clone(),
                ));
                check(
                    &mut failures,
                    &format!("{label} 识别调用"),
                    &calls,
                    &exchange["recognize_calls"],
                );
                let messages = harness.normalize(&Value::Array(harness.messenger.take()));
                check(
                    &mut failures,
                    &format!("{label} 消息"),
                    &messages,
                    &exchange["messages"],
                );
            }
            let mut expected = scenario["tables"].clone();
            cleared += without_credentials(&mut expected);
            check(
                &mut failures,
                &format!("{name} 表"),
                &server.normalize(&harness.normalize(&tables(&harness.pool).await)),
                &expected,
            );
            check(
                &mut failures,
                &format!("{name} 即时投递"),
                &json!(*harness.published.lock().unwrap()),
                &scenario["published"],
            );
            check(
                &mut failures,
                &format!("{name} 站点请求"),
                &json!(*harness.site_requests.lock().unwrap()),
                &scenario["site_requests"],
            );
            check(
                &mut failures,
                &format!("{name} 临时标签"),
                &json!(*app.tags.lock().unwrap()),
                &scenario["tags"],
            );
            let sleeps: Vec<f64> = sleeper.log.lock().unwrap().clone();
            check(
                &mut failures,
                &format!("{name} 等待"),
                &json!(sleeps),
                &scenario["sleeps"],
            );
            let requests: Vec<Value> = recorded
                .iter()
                .map(|e| {
                    let mut e = e.clone();
                    e["request"] = denormalize(&e["request"], &harness.root, harness.site_port);
                    e
                })
                .collect();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                server.assert_requests(&name, &requests);
            }));
            if let Err(panic) = outcome {
                let message = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .unwrap_or_else(|| "请求不一致".to_owned());
                failures.push(message);
            }
        }
    }
    assert_eq!(cleared, 27);
    // 有意差异：失败日志写站点与种子名称，不写可能带有 passkey 的下载地址。
    let logs = logs.0.lock().unwrap().clone();
    assert!(
        logs.contains("添加下载任务失败：测试站 - Show.S01.1080p.WEB-DL，"),
        "{logs}"
    );
    let site = format!("http://127.0.0.1:{}/", harness.site_port);
    let leaked: Vec<&str> = logs.lines().filter(|line| line.contains(&site)).collect();
    assert!(leaked.is_empty(), "日志里有下载地址：{leaked:?}");
    assert!(
        failures.is_empty(),
        "{} 处不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// 点了下载马上离开页面：任务已经交给下载器，下载记录也要照常保存（Python 不因客户端断开而中断处理）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_is_recorded_after_client_disconnects() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let scenario = contract["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|profile| profile["scenarios"].as_array().unwrap())
        .find(|scenario| {
            scenario["exchanges"].as_array().unwrap().len() == 1
                && scenario["exchanges"][0]["response"]["json"]["success"] == true
                && scenario["tables"]["downloadhistory"]
                    .as_array()
                    .is_some_and(|rows| rows.len() == 1)
        })
        .unwrap();
    let server = MockServer::start(scenario["qbittorrent"].as_array().unwrap()).await;
    let downloaders = denormalize(
        &server.substitute(&contract["downloaders"]),
        &harness.root,
        harness.site_port,
    );
    reset_tables(&harness.pool).await;
    let app = harness
        .app(downloaders, Arc::new(RecordingSleeper::default()))
        .await;

    // 让写下载记录停住，在这时断开
    let mut lock = harness.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE downloadhistory IN SHARE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let blocked = async {
        let waiting = "SELECT count(*) FROM pg_locks WHERE relation = 'downloadhistory'::regclass AND NOT granted";
        while sqlx::query_scalar::<_, i64>(waiting)
            .fetch_one(&mut *lock)
            .await
            .unwrap()
            == 0
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        reply = harness.request(&app.router, &scenario["exchanges"][0]["request"]) => panic!("没有停住：{reply}"),
        () = blocked => {}
        () = tokio::time::sleep(Duration::from_secs(30)) => panic!("没有走到写下载记录"),
    }
    lock.rollback().await.unwrap();

    for _ in 0..200 {
        let tables = tables(&harness.pool).await;
        if tables["downloadhistory"].as_array().unwrap().len() == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("断开后没有保存下载记录");
}

/// 只有 `indexer` 有意义的资源包接口：站点定义的地址与站点表不同。
#[derive(Debug)]
struct Definition(String);

impl SitesApi for Definition {
    fn auth_level(&self) -> BoxFuture<'_, Result<i64, BridgeError>> {
        Box::pin(async { Ok(2) })
    }
    fn authsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(async { Ok(json!({})) })
    }
    fn indexsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
        Box::pin(async { Ok(json!({})) })
    }
    fn indexer<'a>(&'a self, _domain: &'a str) -> BoxFuture<'a, Result<Value, BridgeError>> {
        Box::pin(async { Ok(json!({"id": 1, "domain": self.0})) })
    }
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, BridgeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn check<'a>(&'a self, _domain: &'a str) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(async { Ok((false, String::new())) })
    }
    fn check_user<'a>(
        &'a self,
        _site: Option<&'a str>,
        _params: Option<Value>,
    ) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
        Box::pin(async { Ok((false, String::new())) })
    }
}

/// 唯一的站点，Cookie 为 `uid=1`。
async fn seed_site(pool: &PgPool, url: &str) {
    execute(pool, "TRUNCATE site RESTART IDENTITY").await;
    sqlx::query(
        "INSERT INTO site (name, domain, url, cookie, is_active) \
         VALUES ('站点1', 'other.example', $1, 'uid=1', true)",
    )
    .bind(url)
    .execute(pool)
    .await
    .unwrap();
}

/// 前端拿不到站点 Cookie：缺少时由服务端补上，但只补给确实属于该站点的下载地址。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_site_cookie_is_restored_only_for_the_site() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let port = harness.site_port;
    let enclosure = format!("http://127.0.0.1:{port}/t/movie.torrent");
    let torrent = |cookie: Value| {
        json!({"site": 1, "site_name": "站点1", "title": "Star.Voyager.2024.1080p",
               "enclosure": enclosure, "site_cookie": cookie})
    };
    let media = json!({"type": "电影", "title": "Star Voyager", "year": "2024"});
    // 依次为：站点表地址、站点定义地址、请求自带的 Cookie、站点应收到的 Cookie。
    let own = format!("http://127.0.0.1:{port}/");
    let other = "https://other.example/";
    let cases = [
        ("地址一致", own.as_str(), None, Value::Null, "uid=1"),
        ("地址不属于站点", other, None, Value::Null, ""),
        ("定义也对不上", other, Some(other), Value::Null, ""),
        (
            "与站点定义一致",
            other,
            Some(own.as_str()),
            Value::Null,
            "uid=1",
        ),
        ("请求自带", other, None, json!("mine=1"), "mine=1"),
    ];
    for path in ["/download/", "/download/add"] {
        for (name, url, definition, cookie, expected) in &cases {
            reset_tables(&harness.pool).await;
            seed_site(&harness.pool, url).await;
            let app = harness
                .app(json!([]), Arc::new(RecordingSleeper::default()))
                .await;
            if let Some(definition) = definition {
                app.state
                    .set_sites_api(Arc::new(Definition((*definition).to_owned())));
            }
            harness.site_cookies.lock().unwrap().clear();
            let body = json!({"media_in": media, "torrent_in": torrent(cookie.clone()),
                              "allow_unrecognized": true});
            let request = json!({"method": "POST", "path": path, "user": "admin", "body": body});
            let reply = harness.request(&app.router, &request).await;
            assert_eq!(reply["status"], 200, "{path} {name}: {reply}");
            assert!(
                !reply.to_string().contains("uid=1"),
                "{path} {name}: {reply}"
            );
            let seen = harness.site_cookies.lock().unwrap().clone();
            assert!(!seen.is_empty(), "{path} {name}: 没有请求种子，{reply}");
            assert!(
                seen.iter().all(|cookie| cookie == expected),
                "{path} {name}: {seen:?}"
            );
        }
    }
}

/// 搜索结果里的下载地址是加密串，原样交回即可下载；改动过或换了站点时提示重新搜索，不访问站点。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sealed_search_results_can_be_downloaded() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    // 站点表里的地址与下载地址不同：能补上 Cookie 只因为地址由服务端发出。
    seed_site(&harness.pool, "https://other.example/").await;
    for path in ["/download/", "/download/add"] {
        download_sealed(&harness, path).await;
    }
}

/// 以普通用户取得搜索结果，再交给 `path` 下载；每次使用清空了种子缓存的应用。
async fn download_sealed(harness: &Harness, path: &str) {
    let app = harness
        .app(json!([]), Arc::new(RecordingSleeper::default()))
        .await;
    let enclosure = format!(
        "http://127.0.0.1:{}/t/movie.torrent?passkey=top-secret",
        harness.site_port
    );
    let torrent = json!({"site": 1, "site_name": "站点1", "title": "Star.Voyager.2024.1080p",
                         "enclosure": enclosure, "site_cookie": "uid=1"});
    let service = app.state.auth().unwrap();
    let search = app.state.search_service(&service).await.unwrap();
    let context = DownloadContext::new(
        MetaInfo::default(),
        MediaInfo::default(),
        TorrentInfo::from_dict(torrent.as_object().unwrap()),
    );
    search.state().save_results(vec![context]).await.unwrap();
    let request = json!({"method": "GET", "path": "/search/last", "user": "viewer"});
    let found = harness.request(&app.router, &request).await;
    let text = found.to_string();
    assert!(
        !text.contains("top-secret") && !text.contains("uid=1"),
        "{text}"
    );
    let results = found["json"]["data"]
        .as_array()
        .or_else(|| found["json"].as_array())
        .unwrap_or_else(|| panic!("{text}"));
    let torrent = results[0]["torrent_info"].clone();
    let sealed = torrent["enclosure"].as_str().unwrap().to_owned();
    assert!(sealed.starts_with("mp-sealed:"), "{sealed}");

    let mut moved = torrent.clone();
    moved["site"] = json!(2);
    let mut forged = torrent.clone();
    forged["enclosure"] = json!(format!("{sealed}AAAA"));
    for (name, torrent, accepted) in [
        ("原样交回", &torrent, true),
        ("换了站点", &moved, false),
        ("改动内容", &forged, false),
    ] {
        reset_tables(&harness.pool).await;
        harness.site_cookies.lock().unwrap().clear();
        harness.site_requests.lock().unwrap().clear();
        let media = json!({"type": "电影", "title": "Star Voyager", "year": "2024"});
        let body = json!({"media_in": media, "torrent_in": torrent, "allow_unrecognized": true});
        let request = json!({"method": "POST", "path": path, "user": "admin", "body": body});
        let reply = harness.request(&app.router, &request).await;
        let text = reply.to_string();
        assert!(!text.contains("top-secret"), "{path} {name}: {text}");
        let requests = harness.site_requests.lock().unwrap().clone();
        let cookies = harness.site_cookies.lock().unwrap().clone();
        if accepted {
            assert!(!requests.is_empty(), "{path} {name}: {text}");
            assert!(
                requests
                    .iter()
                    .all(|line| line.ends_with("/t/movie.torrent?passkey=top-secret")),
                "{requests:?}"
            );
            assert!(
                cookies.iter().all(|cookie| cookie == "uid=1"),
                "{cookies:?}"
            );
        } else {
            assert_eq!(reply["json"]["success"], false, "{path} {name}: {text}");
            assert_eq!(
                reply["json"]["message"], "下载地址已失效，请重新搜索后再下载",
                "{path} {name}"
            );
            assert_eq!(requests, Vec::<String>::new(), "{path} {name}");
        }
    }
}
