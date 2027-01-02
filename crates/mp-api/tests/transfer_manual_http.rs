//! 手动整理、目的路径、集数定位推荐与完整整理队列接口的契约回放（工单 #51）。
//!
//! `contracts/transfer_api/api.json` 由 `scripts/export_transfer_api_contract.py` 在 Python 版上导出：每组场景
//! 先重建同一临时目录树、按 `seed` 写回整理记录，再按 `x-contract-user` 指定的主体依次发请求。这里在临时库上
//! 建同名用户（权限相同），系统配置取契约中的 `Directories`/`Storages` 与本组的集数定位规则表，识别服务按
//! 来源与编号返回契约中的固定结果（并记录调用参数），整理工作流的入队由探针记录（Python 替换
//! `put_to_queue`）。逐项比较状态码与响应体、入队任务的规划输入投影与请求参数、识别调用，最后比较整理记录表
//! 与目录树。整理队列组在每个请求前把契约任务登记到作业视图，请求后移除（Python 每次请求新建作业视图）。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery, ParseConfig};
use mp_api::transfer_flow::SettlementHooks;
use mp_api::{AppState, Health, HistoryRuntime};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_history::{FailedRetryCache, HistoryClock};
use mp_meta::{MediaType, MetaInfo, ParseOptions, parse_metainfo_path};
use mp_recognize::MediaInfo;
use mp_runtime::clock::ManualClock;
use mp_storage::FileItem;
use mp_transfer::planner::build_planning_input;
use mp_transfer_flow::jobs::JobTaskRef;
use mp_transfer_flow::workflow::FlowTask;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const ROOT: &str = "<root>";
const TABLES: [&str; 2] = ["transferhistory", "transferpending"];

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/transfer_api/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）；路径经规范化，与 Python 侧 `tempfile.mkdtemp` 一样不含符号链接。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // 目录名会参与父目录识别：进程号前后都接字母，免得 1963 这类数字被认成年份
        let path = std::env::temp_dir().join(format!("mp-api-{label}-p{}n{n}", std::process::id()));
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

/// 导出脚本 `_normalize`：临时根目录写成 `<root>`，遮盖随文件系统变化的文件项字段。
fn normalize(value: &Value, root: &str) -> Value {
    match value {
        Value::Object(map) => {
            let mut out: Map<String, Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), normalize(v, root)))
                .collect();
            if out.get("change_time_ns").is_some_and(|v| !v.is_null()) {
                out.insert("change_time_ns".into(), json!("<change_time_ns>"));
            }
            if out.contains_key("storage")
                && out.contains_key("path")
                && out.get("fileid").is_some_and(|v| !v.is_null())
            {
                out.insert("fileid".into(), json!("<fileid>"));
            }
            if out.get("type").and_then(Value::as_str) == Some("dir")
                && out.contains_key("path")
                && out.get("size").is_some_and(|v| v.is_i64() || v.is_u64())
            {
                out.insert("size".into(), json!("<dir_size>"));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(|v| normalize(v, root)).collect()),
        Value::String(text) => Value::String(text.replace(root, ROOT)),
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

/// 清空根目录后按契约的 `tree`（相对路径与字节数）重建，文件与目录的修改时间固定为 `mtime`。
fn rebuild_tree(root: &Path, entries: &[Value], mtime: f64) {
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
    }
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(mtime);
    let times = || {
        std::fs::FileTimes::new()
            .set_accessed(time)
            .set_modified(time)
    };
    let mut dirs = std::collections::BTreeSet::new();
    for entry in entries {
        let rel = entry["path"].as_str().unwrap();
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(entry["size"].as_u64().unwrap()).unwrap();
        file.set_times(times()).unwrap();
        let mut parent = Path::new(rel).parent();
        while let Some(dir) = parent.filter(|p| !p.as_os_str().is_empty()) {
            dirs.insert(dir.to_path_buf());
            parent = dir.parent();
        }
    }
    let mut ordered: Vec<_> = dirs.into_iter().collect();
    ordered.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    ordered.push(PathBuf::new());
    for dir in ordered {
        std::fs::File::open(root.join(dir))
            .unwrap()
            .set_times(times())
            .unwrap();
    }
}

/// `_tree`：相对路径、是否目录与文件大小，按路径字节序。
fn tree(root: &Path) -> Value {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(Vec<u8>, Value)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let is_dir = meta.is_dir();
            out.push((
                rel.clone().into_bytes(),
                json!({"path": rel, "dir": is_dir, "size": (!is_dir).then_some(meta.len())}),
            ));
            if is_dir {
                walk(root, &path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Value::Array(out.into_iter().map(|(_, v)| v).collect())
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
            // 构造时分类取 `library_category or category`，不依赖键的顺序。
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
        _query: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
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
            "episode_group": episode_group,
            "media_id": media_id,
            "media_source": media_source,
            "mtype": mtype.map(MediaType::as_str),
        }));
        let media = self.recognized.get(media_id).and_then(media_from_spec);
        Box::pin(async move { Ok(media) })
    }
}

/// Python `_task_record`：送入整理队列的任务的规划输入投影与请求参数。
fn task_record(task: &FlowTask, root: &str) -> Value {
    let input = build_planning_input(&task.task, None).unwrap();
    let t = &task.task;
    normalize(
        &json!({
            "planning_input": Value::Object(input.to_payload()),
            "manual": t.manual,
            "background": t.background,
            "preview": t.preview,
            "downloader": t.downloader,
            "download_hash": t.download_hash,
            "username": t.username,
            "admission_task_id": t.admission_task_id(),
        }),
        root,
    )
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

/// 清空整理记录表后按导出时的行原样写回，并把序列推进到最大主键之后。
async fn seed(pool: &PgPool, seed: &Value) {
    for table in TABLES {
        execute(pool, format!("DELETE FROM {table}")).await;
        execute(
            pool,
            format!("SELECT setval(pg_get_serial_sequence('{table}', 'id'), 1, false)"),
        )
        .await;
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

async fn tables(pool: &PgPool, root: &str) -> Value {
    let mut out = Map::new();
    for table in TABLES {
        let columns = support::contract_columns(pool, table).await.join(", ");
        let raw: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT coalesce(json_agg(t ORDER BY t.id), '[]')::text FROM (SELECT {columns} FROM {table}) t"
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        let rows: Value = serde_json::from_str(&raw).unwrap();
        out.insert(table.to_owned(), normalize(&rows, root));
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

/// 整理队列组的契约任务：文件项、元数据（`MetaInfoPath`）与识别结果。
struct QueueTask {
    fileitem: FileItem,
    meta: Option<MetaInfo>,
    media: Option<MediaInfo>,
    downloader: Option<String>,
    download_hash: Option<String>,
    state: String,
}

fn queue_tasks(
    specs: &[Value],
    media: &Value,
    root: &str,
    options: &ParseOptions,
) -> Vec<QueueTask> {
    specs
        .iter()
        .map(|spec| {
            let kind = spec["type"].as_str().unwrap_or("file");
            let path = format!("{root}/{}", spec["path"].as_str().unwrap());
            let trimmed = path.trim_end_matches('/');
            let name = Path::new(trimmed)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let mut fileitem = FileItem {
                storage: Some("local".into()),
                kind: Some(kind.into()),
                path: Some(path.clone().into()),
                name: Some(name.clone().into()),
                ..FileItem::default()
            };
            if kind == "file" {
                let file = Path::new(&name);
                fileitem.basename = file
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned().into());
                fileitem.extension = Some(
                    file.extension()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default()
                        .into(),
                );
                fileitem.size = Some(1024);
            }
            QueueTask {
                meta: spec["meta"]
                    .as_bool()
                    .unwrap_or(true)
                    .then(|| parse_metainfo_path(trimmed, None, options)),
                media: spec["media"]
                    .as_bool()
                    .unwrap_or(false)
                    .then(|| media_from_spec(media))
                    .flatten(),
                downloader: spec["downloader"].as_str().map(str::to_owned),
                download_hash: spec["download_hash"].as_str().map(str::to_owned),
                state: spec["state"].as_str().unwrap_or("waiting").to_owned(),
                fileitem,
            }
        })
        .collect()
}

struct Harness {
    _db: TestDb,
    _config: TempDir,
    sandbox: TempDir,
    root: String,
    pool: PgPool,
    app: Router,
    state: AppState,
    tokens: Map<String, Value>,
    recognizer: Arc<ContractRecognizer>,
    queued: Arc<Mutex<Vec<Value>>>,
    options: Arc<ParseOptions>,
}

impl Harness {
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("transfer_manual_http").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new("manual-sandbox");
        let config = TempDir::new("manual-config");
        let home = config.0.display().to_string();
        for dir in ["config", "secrets", "public"] {
            std::fs::create_dir_all(config.0.join(dir)).unwrap();
        }
        let root = sandbox.0.display().to_string();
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
        assert_eq!(
            settings.transfer_task_timeout,
            contract["transfer_task_timeout"].as_i64().unwrap(),
        );
        let options = ParseConfig::default().parse_options(&settings);
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        state.set_history(HistoryRuntime {
            clock: HistoryClock::new(
                Arc::new(ManualClock::new(
                    "2026-08-27T01:30:00Z".parse::<Timestamp>().unwrap(),
                )),
                TimeZone::get("Asia/Shanghai").unwrap(),
            ),
            retry_cache: Box::leak(Box::new(FailedRetryCache::new())),
        });
        let recognizer = Arc::new(ContractRecognizer {
            options: Arc::clone(&options),
            recognized: contract["recognized"].as_object().unwrap().clone(),
            calls: Mutex::new(Vec::new()),
        });
        state.set_recognizer(recognizer.clone());
        let queued = Arc::new(Mutex::new(Vec::new()));
        let probe_queue = Arc::clone(&queued);
        let probe_root = root.clone();
        let flow = mp_api::transfer_flow::compose_with_probe(
            &state,
            &service,
            SettlementHooks::default(),
            Some(Arc::new(move |task: &FlowTask| {
                probe_queue
                    .lock()
                    .unwrap()
                    .push(task_record(task, &probe_root));
                true
            })),
        )
        .await
        .unwrap();
        state.set_transfer_flow(flow);
        let app = mp_api::router(state.clone());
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
            sandbox,
            root,
            pool,
            app,
            state,
            tokens,
            recognizer,
            queued,
            options,
        }
    }

    async fn request(&self, request: &Value) -> Value {
        let request = denormalize(request, &self.root);
        let mut uri = format!("/api/v1{}", request["path"].as_str().unwrap());
        if let Some(query) = request.get("query").and_then(Value::as_object) {
            let mut out = form_urlencoded::Serializer::new(String::new());
            for (key, value) in query {
                out.append_pair(key, value.as_str().unwrap());
            }
            uri = format!("{uri}?{}", out.finish());
        }
        // 有意差异：查看整理队列要有管理权限。
        let user = match request["path"].as_str() {
            Some("/transfer/queue") => "manager",
            _ => request["user"].as_str().unwrap(),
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
        let (status, body) = send(&self.app, builder.body(body).unwrap()).await;
        normalize(
            &json!({"status": status.as_u16(), "json": body}),
            &self.root,
        )
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transfer_manual_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let flow = harness.state.transfer_flow().unwrap().clone();
    let entries = contract["tree"].as_array().unwrap();
    let mtime = contract["tree_mtime"].as_f64().unwrap();
    let mut failures = Vec::new();
    let mut replaced = 0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        rebuild_tree(&harness.sandbox.0, entries, mtime);
        seed(
            &harness.pool,
            &denormalize(&scenario["seed"], &harness.root),
        )
        .await;
        assert_eq!(
            tables(&harness.pool, &harness.root).await,
            scenario["seed"],
            "{name} 种子"
        );
        set_config(
            &harness.pool,
            "EpisodeFormatRuleTable",
            &scenario["rule_table"],
        )
        .await;
        let jobs = queue_tasks(
            scenario["jobs"].as_array().unwrap(),
            &contract["queue_media"],
            &harness.root,
            &harness.options,
        );
        for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
            harness.queued.lock().unwrap().clear();
            harness.recognizer.calls.lock().unwrap().clear();
            for job in &jobs {
                assert!(flow.jobs().add_task(
                    &JobTaskRef {
                        fileitem: &job.fileitem,
                        meta: job.meta.as_ref(),
                        media: job.media.as_ref(),
                        downloader: job.downloader.as_deref(),
                        download_hash: job.download_hash.as_deref(),
                        username: None,
                        download_path: None,
                    },
                    &job.state,
                ));
            }
            let request = &exchange["request"];
            // 有意差异：身份不同的多选历史各用各的上下文，不再因为不一致而全部失败，
            // 由 `selected_histories_keep_their_own_context` 验证。
            if request["body"]["from_history"] == true
                && request["body"]["logids"].is_array()
                && exchange["response"]["json"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("需要同时提供 media_source 和 media_id"))
            {
                replaced += 1;
                for job in &jobs {
                    flow.jobs().remove_task(&job.fileitem, false);
                }
                continue;
            }
            let actual = harness.request(request).await;
            for job in &jobs {
                flow.jobs().remove_task(&job.fileitem, false);
            }
            let label = format!(
                "{name}#{index} {} {}",
                request["method"].as_str().unwrap(),
                request["path"].as_str().unwrap()
            );
            if actual != exchange["response"] {
                failures.push(format!(
                    "{label}\n  期望 {}\n  实际 {actual}",
                    exchange["response"]
                ));
            }
            let queued = Value::Array(harness.queued.lock().unwrap().clone());
            if queued != exchange["queued"] {
                failures.push(format!(
                    "{label} 入队任务\n  期望 {}\n  实际 {queued}",
                    exchange["queued"]
                ));
            }
            let calls = Value::Array(harness.recognizer.calls.lock().unwrap().clone());
            if calls != exchange["recognize_calls"] {
                failures.push(format!(
                    "{label} 识别调用\n  期望 {}\n  实际 {calls}",
                    exchange["recognize_calls"]
                ));
            }
        }
        assert_eq!(flow.jobs().total(), 0, "{name} 作业视图未清空");
        let actual = tables(&harness.pool, &harness.root).await;
        if actual != scenario["tables"] {
            failures.push(format!(
                "{name} 表行\n  期望 {}\n  实际 {actual}",
                scenario["tables"]
            ));
        }
        let actual = tree(&harness.sandbox.0);
        if actual != scenario["tree"] {
            failures.push(format!(
                "{name} 目录树\n  期望 {}\n  实际 {actual}",
                scenario["tree"]
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(replaced, 2);
}

/// 前台手动整理（契约之外）：不带 `background` 时在请求内完成识别、规划、执行与结算，复制到媒体库并写入
/// 成功整理记录；随后再次整理同一文件按“已整理过”跳过。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn foreground_manual_transfer_copies_into_library() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    rebuild_tree(
        &harness.sandbox.0,
        contract["tree"].as_array().unwrap(),
        contract["tree_mtime"].as_f64().unwrap(),
    );
    seed(
        &harness.pool,
        &json!({"transferhistory": [], "transferpending": []}),
    )
    .await;
    let source = format!("{ROOT}/other/Other.2020.1080p.mkv");
    let request = json!({
        "method": "POST", "path": "/transfer/manual", "user": "manager",
        "body": {"fileitem": {"storage": "local", "type": "file", "path": source,
                              "name": "Other.2020.1080p.mkv"},
                 "media_source": "themoviedb", "media_id": "550", "transfer_type": "copy"},
    });
    let response = harness.request(&request).await;
    assert_eq!(response["status"], 200, "{response}");
    let body = &response["json"];
    assert_eq!(body["success"], true, "{body}");
    let items = body["data"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{body}");
    assert_eq!(items[0]["state"], "completed", "{body}");
    assert!(harness.queued.lock().unwrap().is_empty());
    let target = items[0]["target"]
        .as_str()
        .unwrap()
        .replace(ROOT, &harness.root);
    assert!(
        target.starts_with(&format!("{}/library2/", harness.root)),
        "{target}"
    );
    assert!(Path::new(&target).is_file(), "{target}");
    assert!(
        harness
            .sandbox
            .0
            .join("other/Other.2020.1080p.mkv")
            .is_file()
    );
    let rows = tables(&harness.pool, &harness.root).await;
    let history = rows["transferhistory"].as_array().unwrap();
    assert_eq!(history.len(), 1, "{rows}");
    assert_eq!(history[0]["status"], true);
    assert_eq!(history[0]["src"], json!(source));
    assert_eq!(history[0]["mode"], "copy");

    let response = harness.request(&request).await;
    let body = &response["json"];
    assert_eq!(body["data"]["items"][0]["state"], "skipped", "{body}");
    assert_eq!(
        tables(&harness.pool, &harness.root).await["transferhistory"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

/// 按历史重试时不删别人的文件：因媒体库已有同名文件而失败的记录，目标路径指向的不是自己写入的文件。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retrying_by_history_keeps_a_file_that_was_already_there() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    rebuild_tree(
        &harness.sandbox.0,
        contract["tree"].as_array().unwrap(),
        contract["tree_mtime"].as_f64().unwrap(),
    );
    seed(
        &harness.pool,
        &json!({"transferhistory": [], "transferpending": []}),
    )
    .await;
    let transfer = json!({
        "method": "POST", "path": "/transfer/manual", "user": "manager",
        "body": {"fileitem": {"storage": "local", "type": "file",
                              "path": format!("{ROOT}/other/Other.2020.1080p.mkv"),
                              "name": "Other.2020.1080p.mkv"},
                 "media_source": "themoviedb", "media_id": "550", "transfer_type": "copy"},
    });
    let response = harness.request(&transfer).await;
    let target = response["json"]["data"]["items"][0]["target"]
        .as_str()
        .unwrap()
        .replace(ROOT, &harness.root);
    std::fs::write(&target, "already here").unwrap();
    // 改成一条拒绝覆盖的失败记录，与执行器写下的一致。
    execute(
        &harness.pool,
        "UPDATE transferhistory SET status = false, transfer_task_id = NULL, \
         failure_stage = 'overwrite', errmsg = '媒体库存在同名文件，当前覆盖模式为不覆盖'"
            .into(),
    )
    .await;
    let id: i32 = sqlx::query_scalar("SELECT id FROM transferhistory")
        .fetch_one(&harness.pool)
        .await
        .unwrap();
    let retry = |id: i32| {
        json!({
            "method": "POST", "path": "/transfer/manual", "user": "manager",
            "body": {"logid": id, "media_source": "themoviedb", "media_id": "550",
                     "transfer_type": "copy"},
        })
    };
    let response = harness.request(&retry(id)).await;
    assert_eq!(response["status"], 200, "{response}");
    let kept = || std::fs::read(&target).is_ok_and(|content| content == b"already here");
    assert!(kept(), "{response}");

    // 两条成功记录指向同一路径（洗版覆盖）：按旧的那条重新整理到别处，同样不能删掉后来的文件。
    for sql in [
        "DELETE FROM transferpending",
        "UPDATE transferhistory SET status = true, transfer_task_id = NULL, failure_stage = NULL, \
         errmsg = NULL, date = '2020-01-01 00:00:00'",
        "INSERT INTO transferhistory (src, src_storage, dest, dest_storage, dest_fileitem, mode, \
         status, auto_paused, date) SELECT '/downloads/newer.mkv', 'local', dest, dest_storage, \
         dest_fileitem, mode, true, false, '2020-01-02 00:00:00' FROM transferhistory LIMIT 1",
    ] {
        execute(&harness.pool, sql.into()).await;
    }
    let old: i32 = sqlx::query_scalar("SELECT min(id) FROM transferhistory")
        .fetch_one(&harness.pool)
        .await
        .unwrap();
    let mut request = retry(old);
    request["body"]["target_path"] = json!(format!("{ROOT}/elsewhere"));
    let response = harness.request(&request).await;
    assert_eq!(response["json"]["success"], true, "{response}");
    assert!(kept(), "{response}");
}

/// 多选历史重整时，每条记录用自己的季集、下载任务与成败状态，不再要求全部相同。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn selected_histories_keep_their_own_context() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    rebuild_tree(
        &harness.sandbox.0,
        contract["tree"].as_array().unwrap(),
        contract["tree_mtime"].as_f64().unwrap(),
    );
    let row = |id: i64, file: &str, seasons: &str, episodes: &str| {
        let path = format!("{ROOT}/downloads/Anime/{file}");
        json!({"id": id, "src": path, "src_storage": "local", "mode": "copy", "type": "电视剧",
               "src_fileitem": {"storage": "local", "type": "file", "path": path, "name": file},
               "media_source": "themoviedb", "media_id": "100", "seasons": seasons,
               "episodes": episodes, "status": id == 1, "auto_paused": false,
               "downloader": "qb", "download_hash": format!("hash{id}")})
    };
    let rows = [
        row(1, "[Grp] Anime - 01 [1080p].mkv", "S02", "E05"),
        row(2, "[Grp] Anime - 02 [1080p].mkv", "S03", "E08"),
        // 季集不是单独一季、一段时按文件名识别
        row(3, "[Grp] Anime - 03 [1080p].mkv", "S01-S02", "E03-E01"),
    ];
    seed(
        &harness.pool,
        &denormalize(
            &json!({"transferhistory": rows, "transferpending": []}),
            &harness.root,
        ),
    )
    .await;
    let mut request = json!({
        "method": "POST", "path": "/transfer/manual", "user": "manager",
        "query": {"background": "true"},
        "body": {"logids": [1, 2, 3, 2], "from_history": true, "preview": true},
    });
    let response = harness.request(&request).await;
    let items = response["json"]["data"]["items"].as_array().unwrap();
    // 同名字幕跟着视频一起整理，这里只看视频
    let names: Vec<&str> = items
        .iter()
        .map(|item| {
            let target = item["target"].as_str().unwrap();
            target.rsplit('/').next().unwrap()
        })
        .filter(|name| Path::new(name).extension().is_some_and(|ext| ext == "mkv"))
        .collect();
    assert_eq!(names.len(), 3, "{response}");
    for (name, episode) in names.iter().zip(["S02E05", "S03E08", "S01E03"]) {
        assert!(name.contains(episode), "{names:?}");
    }

    request["body"]["preview"] = json!(false);
    let response = harness.request(&request).await;
    assert_eq!(response["json"]["success"], true, "{response}");
    let queued = harness.queued.lock().unwrap();
    let mut hashes: Vec<&Value> = queued.iter().map(|task| &task["download_hash"]).collect();
    hashes.dedup();
    assert_eq!(hashes, ["hash1", "hash2", "hash3"]);
}
