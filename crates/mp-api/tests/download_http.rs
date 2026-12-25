//! 下载任务管理接口与下载器仪表盘统计的契约回放（工单 #52）。
//!
//! `contracts/download_tasks/api.json` 由 `scripts/export_download_tasks_contract.py` 在 Python 版上导出：
//! 对模拟 qBittorrent `WebUI` 的三个版本画像，每组场景先启动按录制顺序应答的模拟服务、初始化下载器模块并
//! 按契约写回下载记录，再以契约主体依次发请求。这里在临时库上建同名用户（权限相同），系统配置取契约中的
//! `Downloaders`（端口换成本次模拟服务）、`Directories`、`Storages`，识别服务按来源与编号返回契约中的
//! 固定结果（按元数据识别为空）并记录调用参数。逐项比较状态码与响应体、识别调用，最后比较模拟服务收到的
//! 请求序列（方法、路径、查询、五个录制请求头与请求体）与等待记录。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

#[path = "../../mp-downloader/tests/common/mod.rs"]
mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use common::{MockServer, RecordingSleeper};
use http_body_util::BodyExt;
use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery, ParseConfig};
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_download::DownloaderRuntime;
use mp_downloader::qbittorrent::ClientDeps;
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const ROOT: &str = "<root>";
const FREE_SPACE: &str = "<free_space>";

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/download_tasks/api.json");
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

/// 导出脚本 `_normalize`：临时根目录写成 `<root>`。
fn normalize(value: &Value, root: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace(root, ROOT)),
        Value::Array(items) => Value::Array(items.iter().map(|v| normalize(v, root)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), normalize(v, root)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// 把 `<root>` 换成实际根目录。
fn denormalize(value: &Value, root: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace(ROOT, root)),
        Value::Array(items) => Value::Array(items.iter().map(|v| denormalize(v, root)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), denormalize(v, root)))
                .collect(),
        ),
        other => other.clone(),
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
            "episode_group": query.episode_group,
            "media_source": query.media_source,
            "mtype": query.mtype.map(MediaType::as_str),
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
        self.calls.lock().unwrap().push(json!({
            "method": "recognize_media",
            "episode_group": episode_group,
            "media_id": media_id,
            "media_source": media_source,
            "mtype": mtype.map(MediaType::as_str),
        }));
        let media = self.recognized.get(media_id).and_then(media_from_spec);
        Box::pin(async move { Ok(media) })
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

/// 清空下载记录后按导出时的行原样写回，并把序列推进到最大主键之后。
async fn seed(pool: &PgPool, rows: &[Value]) {
    execute(pool, "DELETE FROM downloadhistory").await;
    execute(
        pool,
        "SELECT setval(pg_get_serial_sequence('downloadhistory', 'id'), 1, false)",
    )
    .await;
    for row in rows {
        sqlx::query(
            "INSERT INTO downloadhistory \
             SELECT * FROM json_populate_record(NULL::downloadhistory, $1::json)",
        )
        .bind(row.to_string())
        .execute(pool)
        .await
        .unwrap();
    }
    if !rows.is_empty() {
        execute(
            pool,
            "SELECT setval(pg_get_serial_sequence('downloadhistory', 'id'), \
             (SELECT max(id) FROM downloadhistory))",
        )
        .await;
    }
}

async fn history(pool: &PgPool, root: &str) -> Value {
    let columns = support::contract_columns(pool, "downloadhistory").await;
    let raw: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT coalesce(json_agg(t ORDER BY t.id), '[]')::text FROM (SELECT {} FROM downloadhistory) t",
        columns.join(", ")
    )))
    .fetch_one(pool)
    .await
    .unwrap();
    normalize(&serde_json::from_str(&raw).unwrap(), root)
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
    _config: TempDir,
    _sandbox: TempDir,
    root: String,
    pool: PgPool,
    service: Arc<AuthService>,
    tokens: Map<String, Value>,
    recognizer: Arc<ContractRecognizer>,
    options: Arc<ParseOptions>,
}

impl Harness {
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("download_http").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new("download-sandbox");
        let config = TempDir::new("download-config");
        let home = config.0.display().to_string();
        for dir in ["config", "secrets", "public"] {
            std::fs::create_dir_all(config.0.join(dir)).unwrap();
        }
        let root = sandbox.0.display().to_string();
        for rel in contract["tree"].as_array().unwrap() {
            let path = sandbox.0.join(rel.as_str().unwrap());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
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
        let config_values = denormalize(&contract["system_config"], &root);
        for (key, value) in config_values.as_object().unwrap() {
            set_config(&pool, key, value).await;
        }
        let mut tokens = Map::new();
        for principal in principals {
            let name = principal["name"].as_str().unwrap();
            tokens.insert(name.to_owned(), json!(login(&app, name).await));
        }
        Self {
            _db: db,
            _config: config,
            _sandbox: sandbox,
            root,
            pool,
            service,
            tokens,
            recognizer,
            options,
        }
    }

    /// 本组场景的应用：新的应用状态，下载器模块按本次模拟服务的 `Downloaders` 装配（启动快照）。
    async fn app(&self, downloaders: Value, sleeper: Arc<RecordingSleeper>) -> Router {
        set_config(&self.pool, "Downloaders", &downloaders).await;
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&self.service));
        state.set_recognizer(self.recognizer.clone());
        let tag = self.service.settings().torrent_tag.clone();
        let runtime = DownloaderRuntime::assemble(
            downloaders,
            Arc::new(move || tag.clone()),
            Arc::clone(&self.options),
            ClientDeps {
                sleeper,
                trust_env: false,
            },
        )
        .await;
        state.set_downloader(runtime);
        mp_api::router(state)
    }

    async fn request(&self, app: &Router, request: &Value) -> Value {
        let request = denormalize(request, &self.root);
        let mut uri = format!("/api/v1{}", request["path"].as_str().unwrap());
        if let Some(query) = request.get("query").and_then(Value::as_object) {
            let mut out = form_urlencoded::Serializer::new(String::new());
            for (key, value) in query {
                match value {
                    Value::String(text) => out.append_pair(key, text),
                    other => out.append_pair(key, &other.to_string()),
                };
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
        let (status, mut body) = send(app, builder.body(body).unwrap()).await;
        // 剩余空间随测试机变化：非零时遮盖（与导出脚本一致）。
        if request["path"]
            .as_str()
            .is_some_and(|p| p.starts_with("/dashboard/downloader"))
            && let Some(data) = body.get_mut("data").and_then(Value::as_object_mut)
            && data
                .get("free_space")
                .and_then(Value::as_f64)
                .is_some_and(|v| v != 0.0)
        {
            data.insert("free_space".into(), json!(FREE_SPACE));
        }
        normalize(
            &json!({"status": status.as_u16(), "json": body}),
            &self.root,
        )
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_tasks_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let mut failures = Vec::new();
    for profile in contract["profiles"].as_array().unwrap() {
        let profile_name = profile["name"].as_str().unwrap();
        for scenario in profile["scenarios"].as_array().unwrap() {
            let name = format!("{profile_name}/{}", scenario["name"].as_str().unwrap());
            let recorded = scenario["qbittorrent"].as_array().unwrap();
            let server = MockServer::start(recorded).await;
            let downloaders =
                denormalize(&server.substitute(&contract["downloaders"]), &harness.root);
            let rows = scenario["history"].as_array().unwrap();
            seed(
                &harness.pool,
                &denormalize(&Value::Array(rows.clone()), &harness.root)
                    .as_array()
                    .unwrap()
                    .clone(),
            )
            .await;
            assert_eq!(
                history(&harness.pool, &harness.root).await,
                scenario["history"],
                "{name} 下载记录"
            );
            let sleeper = Arc::new(RecordingSleeper::default());
            let app = harness.app(downloaders, Arc::clone(&sleeper)).await;
            for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
                harness.recognizer.calls.lock().unwrap().clear();
                let actual = harness.request(&app, &exchange["request"]).await;
                if !common::json_equal(&actual, &exchange["response"]) {
                    failures.push(format!(
                        "{name} #{index} {} {}：\n  期望 {}\n  实际 {actual}",
                        exchange["request"]["method"],
                        exchange["request"]["path"],
                        exchange["response"],
                    ));
                }
                let calls = normalize(
                    &Value::Array(harness.recognizer.calls.lock().unwrap().clone()),
                    &harness.root,
                );
                if !common::json_equal(&calls, &exchange["recognize_calls"]) {
                    failures.push(format!(
                        "{name} #{index} 识别调用：\n  期望 {}\n  实际 {calls}",
                        exchange["recognize_calls"],
                    ));
                }
            }
            let sleeps: Vec<f64> = sleeper.log.lock().unwrap().clone();
            let expected_sleeps: Vec<f64> = scenario["sleeps"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_f64().unwrap())
                .collect();
            assert_eq!(sleeps, expected_sleeps, "{name} 等待");
            let requests: Vec<Value> = recorded
                .iter()
                .map(|e| {
                    let mut e = e.clone();
                    e["request"] = denormalize(&e["request"], &harness.root);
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
    assert!(
        failures.is_empty(),
        "{} 处不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}
