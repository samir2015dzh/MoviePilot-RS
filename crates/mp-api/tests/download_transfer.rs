//! 下载器整理联动与定时整理的契约回放（工单 #59）。
//!
//! `contracts/download_transfer/transfer.json` 由 `scripts/export_download_transfer_contract.py` 在 Python 版上导出：
//! 对模拟 qBittorrent `WebUI` 的三个版本画像，每组场景重建临时目录树、按 `seed` 插入下载与整理历史、登记作业视图
//! 任务并预置扫描大小记录，再依次执行定时整理（`process`）、结算后的下载器联动（`settle`）与下载源文件删除
//! （`deleted`）。这里按同一顺序调用 [`TransferFlow::process_downloader`]、[`TransferFlow::downloader_settled`] 与
//! [`DownloaderRuntime::download_file_deleted`]：整理工作流由 `mp_api::transfer_flow::compose` 装配，接入按录制顺序
//! 应答的模拟服务；交给整理的请求、待确认核对、手动处理通知与挂载盘判断经 [`DownloaderLink`] 的端口记录。
//!
//! 逐项比较每步结果与进度、交给整理的请求（源文件项、媒体信息 `to_dict`、媒体类型、下载器、哈希与未下载完成的
//! 文件）、识别调用、待确认核对、通知、事件、挂载盘判断、扫描大小记录、整理历史的清理状态列、目录树与模拟服务
//! 收到的请求序列。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

#[path = "../../mp-downloader/tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use common::{MockServer, RecordingSleeper};
use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery, ParseConfig};
use mp_api::transfer_flow::SettlementHooks;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_download::DownloaderRuntime;
use mp_downloader::qbittorrent::{ClientDeps, ModuleDeps, QbittorrentModule};
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_storage::FileItem;
use mp_transfer_flow::TransferFlow;
use mp_transfer_flow::downloader::{CleanupMessenger, CleanupNotice, DownloaderLink};
use mp_transfer_flow::jobs::JobTaskRef;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;

const ROOT: &str = "<root>";
const TABLES: [&str; 2] = ["downloadhistory", "transferhistory"];

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/download_transfer/transfer.json");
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

fn replace_strings(value: &Value, from: &str, to: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace(from, to)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|v| replace_strings(v, from, to)).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), replace_strings(v, from, to)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `MediaInfo(**spec)`（同 `download_add_http.rs`）。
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

/// 识别替身：按来源与编号返回契约中的固定结果并记录调用参数（同导出脚本的 `FakeMediaChain`）。
#[derive(Debug)]
struct ContractRecognizer {
    options: Arc<ParseOptions>,
    recognized: Map<String, Value>,
    calls: Arc<Mutex<Vec<Value>>>,
    /// 按识别名返回的结果（契约回放为空，端到端用例按文件名识别）。
    by_name: Map<String, Value>,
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
        meta: &'a mut MetaInfo,
        _query: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let media = self.by_name.get(&meta.name()).and_then(media_from_spec);
        Box::pin(async move { Ok(media) })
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
        let mut call = json!({
            "method": "recognize_media",
            "media_id": media_id,
            "media_source": media_source,
        });
        if let Some(mtype) = mtype {
            call["mtype"] = json!(mtype.as_str());
        }
        call["episode_group"] = json!(episode_group);
        self.calls.lock().unwrap().push(call);
        let media = self.recognized.get(media_id).and_then(media_from_spec);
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
        self.recognize_media(mtype, media_source, media_id, episode_group)
    }
}

/// 记录手动处理通知。
#[derive(Default)]
struct Notices(Mutex<Vec<Value>>);

impl CleanupMessenger for Notices {
    fn post(&self, notice: CleanupNotice) -> mp_transfer_flow::recognizer::BoxFuture<'_, ()> {
        self.0.lock().unwrap().push(json!({
            "title": notice.title, "text": notice.text,
            "username": notice.username, "link": notice.link,
        }));
        Box::pin(async {})
    }
}

async fn execute(pool: &PgPool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

async fn set_config(pool: &PgPool, key: &str, value: Option<&Value>) {
    sqlx::query("DELETE FROM systemconfig WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
    if let Some(value) = value {
        sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
            .bind(key)
            .bind(value.to_string())
            .execute(pool)
            .await
            .unwrap();
    }
}

/// 导出脚本 `_seed`：清表后按列名插入（`json_populate_record`），主键从 1 起。
async fn seed(pool: &PgPool, seed: &Value, root: &str) {
    for table in TABLES {
        execute(pool, &format!("DELETE FROM {table}")).await;
        for (index, row) in seed
            .get(table)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let mut row = replace_strings(row, ROOT, root);
            row["id"] = json!(index + 1);
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {table} SELECT (json_populate_record(NULL::{table}, CAST($1 AS json))).*"
            )))
            .bind(row.to_string())
            .execute(pool)
            .await
            .unwrap();
        }
        execute(
            pool,
            &format!(
                "SELECT setval(pg_get_serial_sequence('{table}', 'id'), \
                 coalesce((SELECT max(id) FROM {table}), 0) + 1, false)"
            ),
        )
        .await;
    }
}

async fn transfer_rows(pool: &PgPool) -> Value {
    let raw: String = sqlx::query_scalar(
        "SELECT coalesce(json_agg(json_build_object('id', id, 'src', src, 'download_hash', download_hash, \
         'status', status, 'cleanup_status', cleanup_status, 'cleanup_error', cleanup_error, \
         'failure_stage', failure_stage, 'recovery_action', recovery_action) ORDER BY id), '[]')::text \
         FROM transferhistory",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    serde_json::from_str(&raw).unwrap()
}

/// 导出脚本 `_build_tree`：目录以 `/` 结尾，文件写入 1024 字节。
fn build_tree(root: &Path, entries: &[&str]) {
    for entry in entries {
        let path = root.join(entry.trim_end_matches('/'));
        if entry.ends_with('/') {
            std::fs::create_dir_all(&path).unwrap();
        } else {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, vec![b'x'; 1024]).unwrap();
        }
    }
}

fn tree(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if entry.file_type().unwrap().is_dir() {
                out.push(format!("{rel}/"));
                walk(root, &path, out);
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// 作业视图任务的源文件项（导出脚本 `job_task`）。
fn job_fileitem(path: &str, kind: &str) -> FileItem {
    let name = Path::new(path)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut item = FileItem::with_path(path);
    item.kind = Some(kind.to_owned());
    item.name = Some(name.clone().into());
    if kind == "file" {
        let p = Path::new(&name);
        item.basename = p.file_stem().map(std::ffi::OsStr::to_os_string);
        item.extension = Some(
            p.extension()
                .map(std::ffi::OsStr::to_os_string)
                .unwrap_or_default(),
        );
    }
    item
}

fn fileitem_record(item: &FileItem) -> Value {
    let text =
        |v: &Option<std::ffi::OsString>| v.as_ref().map(|s| s.to_string_lossy().into_owned());
    json!({
        "storage": item.storage, "type": item.kind, "path": text(&item.path),
        "name": text(&item.name), "basename": text(&item.basename),
        "extension": text(&item.extension), "size": item.size,
    })
}

struct Recorders {
    requests: Arc<Mutex<Vec<Value>>>,
    pending: Arc<Mutex<Vec<String>>>,
    notices: Arc<Notices>,
    network: Arc<Mutex<Vec<Value>>>,
    events: Vec<Value>,
}

struct Harness {
    _db: TestDb,
    _config: TempDir,
    sandbox: TempDir,
    root: String,
    pool: PgPool,
    service: Arc<AuthService>,
    options: Arc<ParseOptions>,
    recognized: Map<String, Value>,
    calls: Arc<Mutex<Vec<Value>>>,
    torrent_tag: String,
    by_name: Map<String, Value>,
}

impl Harness {
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("download_transfer").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new("download-transfer-sandbox");
        let config = TempDir::new("download-transfer-config");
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
                ("FS_PROXY_ENABLED".to_owned(), "false".to_owned()),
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
        set_config(&pool, "Storages", Some(&contract["storages"])).await;
        set_config(
            &pool,
            "TransferExcludeWords",
            Some(&contract["exclude_words"]),
        )
        .await;
        Self {
            _db: db,
            _config: config,
            sandbox,
            root,
            pool,
            service,
            options,
            recognized: contract["recognized"].as_object().unwrap().clone(),
            calls: Arc::new(Mutex::new(Vec::new())),
            torrent_tag,
            by_name: Map::new(),
        }
    }

    fn runtime(&self, downloaders: Value, sleeper: Arc<RecordingSleeper>) -> DownloaderRuntime {
        let tag = self.torrent_tag.clone();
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
            random_string: Arc::new(|length| "MPTAG00001".chars().take(length).collect()),
        }));
        DownloaderRuntime::new(module, config_reader)
    }

    /// 由 `mp_api::transfer_flow::compose` 装配的整理工作流（尚未接入下载器联动）。
    async fn compose(&self) -> Arc<TransferFlow> {
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&self.service));
        state.set_recognizer(Arc::new(ContractRecognizer {
            options: Arc::clone(&self.options),
            recognized: self.recognized.clone(),
            calls: Arc::clone(&self.calls),
            by_name: self.by_name.clone(),
        }));
        mp_api::transfer_flow::compose(&state, &self.service, SettlementHooks::default())
            .await
            .unwrap()
    }

    /// 本组场景的整理工作流：新的作业视图与扫描记录，下载器联动接入模拟服务与记录端口。
    async fn flow(
        &self,
        runtime: DownloaderRuntime,
        network_fs: bool,
        recorders: &Recorders,
    ) -> Arc<TransferFlow> {
        let flow = self.compose().await;
        let mut link = DownloaderLink::new(runtime);
        link.messenger = recorders.notices.clone();
        let pending = Arc::clone(&recorders.pending);
        link.pending = Some(Arc::new(move || {
            pending.lock().unwrap().push("reconcile".to_owned());
            Box::pin(async { Ok(()) })
        }));
        let network = Arc::clone(&recorders.network);
        link.network_filesystem = Arc::new(move |path: &Path| {
            network.lock().unwrap().push(json!({
                "path": path.to_string_lossy(), "include_local_fuse": true,
            }));
            network_fs
        });
        let requests = Arc::clone(&recorders.requests);
        link.request_probe = Some(Arc::new(move |request| {
            requests.lock().unwrap().push(json!({
                "fileitem": fileitem_record(&request.fileitem),
                "mediainfo": request.mediainfo.as_ref().map(|m| Value::Object(m.to_dict())),
                "mtype": request.mtype.map(MediaType::as_str),
                "downloader": request.downloader,
                "download_hash": request.download_hash,
                "incomplete_files": (!request.incomplete_files.is_empty())
                    .then(|| request.incomplete_files.clone()),
            }));
        }));
        flow.set_downloader_link(link);
        flow
    }
}

fn check(failures: &mut Vec<String>, label: &str, actual: &Value, expected: &Value) {
    if !common::json_equal(actual, expected) {
        failures.push(format!("{label}：\n  期望 {expected}\n  实际 {actual}"));
    }
}

/// 本仓有意不同：剧集包里只删了一集，任务保留继续做种，只把这一集设为不下载。由录制的单文件场景改成。
fn one_of_many_deleted(single: &Value) -> Value {
    let mut scenario = single.clone();
    scenario["name"] = json!("deleted_one_of_many");
    let hash = "1111111111111111111111111111111111111111";
    let src = "<root>/downloads/Show/Show.S01E01.1080p.mkv";
    scenario["results"][0]["step"]["data"]["src"] = json!(src);
    scenario["events"] = json!([]);
    scenario["tree"] = json!(["downloads/Show/Show.S01E02.1080p.mkv"]);
    scenario["tree_after"] = json!([
        "downloads/",
        "downloads/Show/",
        "downloads/Show/Show.S01E02.1080p.mkv",
        "library/"
    ]);
    let requests = scenario["qbittorrent"].as_array_mut().unwrap();
    let info = requests[3]["response"]["body"].as_str().unwrap();
    requests[3]["response"]["body"] =
        json!(info.replace("/downloads/Show.S01E01.1080p.mkv", "/downloads/Show"));
    let mut files = requests[3].clone();
    let names = ["Show/Show.S01E01.1080p.mkv", "Show/Show.S01E02.1080p.mkv"];
    let listed: Vec<Value> = names
        .iter()
        .enumerate()
        .map(|(index, name)| json!({"index": index, "name": name, "size": 1, "progress": 1, "priority": 1}))
        .collect();
    files["request"]["path"] = json!("/api/v2/torrents/files");
    files["request"]["body"] = json!(format!("hash={hash}"));
    files["request"]["headers"]["Content-Length"] = json!("45");
    files["response"]["body"] = json!(Value::from(listed).to_string());
    let skip = &mut requests[4]["request"];
    skip["path"] = json!("/api/v2/torrents/filePrio");
    skip["body"] = json!(format!("hash={hash}&id=0&priority=0"));
    skip["headers"]["Content-Length"] = json!("61");
    requests.insert(4, files);
    scenario
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_transfer_matches_python_contract() {
    if std::env::var_os("MOVIEPILOT_TEST_PG_URL").is_none() {
        eprintln!("未设置 MOVIEPILOT_TEST_PG_URL，跳过需要数据库的用例");
        return;
    }
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let root_path = harness.sandbox.0.clone();
    let mut failures = Vec::new();
    for profile in contract["profiles"].as_array().unwrap() {
        let profile_name = profile["name"].as_str().unwrap();
        let mut scenarios = profile["scenarios"].as_array().unwrap().clone();
        let single = scenarios.iter().find(|s| s["name"] == "deleted_found");
        let partial = single.map(one_of_many_deleted);
        scenarios.extend(partial);
        for scenario in &scenarios {
            let name = format!("{profile_name}/{}", scenario["name"].as_str().unwrap());
            let mut scenario = scenario.clone();
            if scenario["name"] == json!("cleanup_torrent_not_done") {
                // 契约录制时任务都结束就打“已整理”标签；官方版 v3.3.10 起还有失败的文件就不打，只剩登录与读设置，
                // 扫描记录也留着。
                scenario["qbittorrent"].as_array_mut().unwrap().truncate(3);
                scenario["scan_sizes_after"] = scenario["scan_sizes"].clone();
            }
            let recorded = scenario["qbittorrent"].as_array().unwrap();
            let server = MockServer::start(recorded).await;
            let root = harness.root.clone();
            let downloaders =
                replace_strings(&server.substitute(&contract["downloaders"]), ROOT, &root);
            // 目录树、系统配置与表。
            for entry in std::fs::read_dir(&root_path).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    std::fs::remove_dir_all(&path).unwrap();
                } else {
                    std::fs::remove_file(&path).unwrap();
                }
            }
            let mut entries = vec!["downloads/", "library/"];
            entries.extend(
                scenario["tree"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap()),
            );
            build_tree(&root_path, &entries);
            let directories = replace_strings(
                &contract["directories"][scenario["directories"].as_str().unwrap()],
                ROOT,
                &root,
            );
            set_config(&harness.pool, "Directories", Some(&directories)).await;
            set_config(&harness.pool, "Downloaders", Some(&downloaders)).await;
            set_config(
                &harness.pool,
                "MountedLocalDiskDeleteEmptyDirs",
                (!scenario["mounted"].is_null()).then_some(&scenario["mounted"]),
            )
            .await;
            seed(&harness.pool, &scenario["seed"], &root).await;
            harness.calls.lock().unwrap().clear();
            let sleeper = Arc::new(RecordingSleeper::default());
            let runtime = harness.runtime(downloaders, Arc::clone(&sleeper));
            runtime.qbittorrent().init_module().await.unwrap();
            let mut recorders = Recorders {
                requests: Arc::new(Mutex::new(Vec::new())),
                pending: Arc::new(Mutex::new(Vec::new())),
                notices: Arc::new(Notices::default()),
                network: Arc::new(Mutex::new(Vec::new())),
                events: Vec::new(),
            };
            let flow = harness
                .flow(
                    runtime.clone(),
                    scenario["network_fs"].as_bool().unwrap_or(false),
                    &recorders,
                )
                .await;
            // 作业视图与扫描记录。
            let jobs: Vec<Value> = scenario["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|job| replace_strings(job, ROOT, &root))
                .collect();
            let job_items: Vec<(FileItem, MetaInfo, Option<MediaInfo>)> = jobs
                .iter()
                .map(|job| {
                    let path = job["path"].as_str().unwrap();
                    let meta = mp_meta::parse_metainfo_path(path, None, &harness.options);
                    let media = job["media"]
                        .as_str()
                        .and_then(|id| harness.recognized.get(id))
                        .and_then(media_from_spec);
                    (
                        job_fileitem(path, job["type"].as_str().unwrap()),
                        meta,
                        media,
                    )
                })
                .collect();
            let job_ref = |index: usize| {
                let job = &jobs[index];
                let (item, meta, media) = &job_items[index];
                JobTaskRef {
                    fileitem: item,
                    meta: Some(meta),
                    media: media.as_ref(),
                    downloader: job["downloader"].as_str(),
                    download_hash: job["download_hash"].as_str(),
                    username: job["username"].as_str(),
                    download_path: job["download_path"].as_str(),
                }
            };
            for (index, job) in jobs.iter().enumerate() {
                assert!(
                    flow.jobs()
                        .add_task(&job_ref(index), job["state"].as_str().unwrap())
                );
            }
            for item in scenario["scan_sizes"].as_array().unwrap() {
                flow.set_transfer_scan_size(
                    item[0].as_str().map(str::to_owned),
                    item[1].as_str().unwrap().to_owned(),
                    item[2].as_f64(),
                );
            }
            // 步骤。
            for (index, item) in scenario["results"].as_array().unwrap().iter().enumerate() {
                let step = &item["step"];
                let actual = match step["op"].as_str().unwrap() {
                    "process" => {
                        let progress = Arc::new(Mutex::new(Vec::new()));
                        let sink = Arc::clone(&progress);
                        let callback =
                            move |value: f64, text: &str, data: Option<Map<String, Value>>| {
                                sink.lock().unwrap().push(json!({
                                    "value": value, "text": text,
                                    "data": data.map(Value::Object),
                                }));
                            };
                        let result = flow.process_downloader(Some(&callback)).await.unwrap();
                        json!({"result": result, "progress": *progress.lock().unwrap()})
                    }
                    "settle" => {
                        let env = flow.load_env().await.unwrap();
                        let job = usize::try_from(step["job"].as_u64().unwrap()).unwrap();
                        flow.downloader_settled(
                            &env,
                            &job_ref(job),
                            step["transfer_type"].as_str(),
                            i32::try_from(step["history_id"].as_i64().unwrap()).unwrap(),
                        )
                        .await;
                        Value::Null
                    }
                    "deleted" => {
                        let data = replace_strings(&step["data"], ROOT, &root);
                        let extensions = [".mkv".to_owned()];
                        if let Some(payload) =
                            runtime.download_file_deleted(&data, &extensions).await
                        {
                            recorders
                                .events
                                .push(json!({"type": "download.deleted", "data": payload}));
                        }
                        Value::Null
                    }
                    other => panic!("未知步骤 {other}"),
                };
                check(
                    &mut failures,
                    &format!("{name} #{index} {step}"),
                    &server.normalize(&replace_strings(&actual, &root, ROOT)),
                    &item["result"],
                );
            }
            let transferhistory = transfer_rows(&harness.pool).await;
            let observed = [
                ("requests", json!(*recorders.requests.lock().unwrap())),
                ("recognize_calls", json!(*harness.calls.lock().unwrap())),
                ("pending", json!(*recorders.pending.lock().unwrap())),
                ("notices", json!(*recorders.notices.0.lock().unwrap())),
                ("events", json!(recorders.events)),
                ("network_calls", json!(*recorders.network.lock().unwrap())),
                (
                    "scan_sizes_after",
                    json!(
                        flow.transfer_scan_sizes()
                            .into_iter()
                            .map(|(d, h, s)| json!([d, h, s]))
                            .collect::<Vec<_>>()
                    ),
                ),
                ("transferhistory", transferhistory),
                ("tree_after", json!(tree(&root_path))),
                ("sleeps", json!(*sleeper.log.lock().unwrap())),
            ];
            for (key, actual) in observed {
                check(
                    &mut failures,
                    &format!("{name} {key}"),
                    &server.normalize(&replace_strings(&actual, &root, ROOT)),
                    &scenario[key],
                );
            }
            let requests: Vec<Value> = recorded
                .iter()
                .map(|e| {
                    let mut e = e.clone();
                    e["request"] = replace_strings(&e["request"], ROOT, &root);
                    e
                })
                .collect();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                server.assert_requests(&name, &requests);
            }));
            if let Err(panic) = outcome {
                failures.push(
                    panic
                        .downcast_ref::<String>()
                        .cloned()
                        .unwrap_or_else(|| "请求不一致".to_owned()),
                );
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

// ---------------------------------------------------------------------------------------------
// 端到端：有状态的模拟 qBittorrent，下载完成 → 定时整理 → 已整理标签/删种，含杀进程后恢复。
// ---------------------------------------------------------------------------------------------

/// 有状态的模拟 qBittorrent `WebUI`：按表单维护种子列表，记录每个请求的路径与正文。
#[derive(Default)]
struct QbState {
    torrents: Vec<Value>,
    files: Map<String, Value>,
    log: Vec<(String, String)>,
}

type SharedQb = Arc<Mutex<QbState>>;

fn form(body: &str) -> Map<String, Value> {
    form_urlencoded::parse(body.as_bytes())
        .map(|(k, v)| (k.into_owned(), Value::String(v.into_owned())))
        .collect()
}

async fn qb_handler(
    axum::extract::State(state): axum::extract::State<SharedQb>,
    uri: axum::http::Uri,
    body: String,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let path = uri.path().to_owned();
    let mut qb = state.lock().unwrap();
    qb.log.push((path.clone(), body.clone()));
    let args = form(&body);
    let arg = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
    let hashes: Vec<String> = arg("hashes")
        .split('|')
        .filter(|h| !h.is_empty())
        .map(str::to_owned)
        .collect();
    let text = match path.as_str() {
        "/api/v2/auth/login" => {
            return (
                [(
                    axum::http::header::SET_COOKIE,
                    "SID=sid-e2e; HttpOnly; path=/",
                )],
                "Ok.",
            )
                .into_response();
        }
        "/api/v2/app/preferences" => "{}".to_owned(),
        "/api/v2/app/version" => "v4.6.7".to_owned(),
        "/api/v2/app/webapiVersion" => "2.9.3".to_owned(),
        "/api/v2/torrents/info" => {
            let completed = arg("filter") == "completed";
            let list: Vec<&Value> = qb
                .torrents
                .iter()
                .filter(|t| {
                    hashes.is_empty() || hashes.iter().any(|h| t["hash"].as_str() == Some(h))
                })
                .filter(|t| !completed || t["progress"].as_f64().unwrap_or(0.0) >= 1.0)
                .collect();
            json!(list).to_string()
        }
        "/api/v2/torrents/files" => qb
            .files
            .get(arg("hash"))
            .cloned()
            .unwrap_or_else(|| json!([]))
            .to_string(),
        "/api/v2/torrents/addTags" => {
            let tags = arg("tags").to_owned();
            for torrent in &mut qb.torrents {
                if hashes.iter().any(|h| torrent["hash"].as_str() == Some(h)) {
                    let old = torrent["tags"].as_str().unwrap_or_default().to_owned();
                    torrent["tags"] = json!(if old.is_empty() {
                        tags.clone()
                    } else {
                        format!("{old}, {tags}")
                    });
                }
            }
            String::new()
        }
        "/api/v2/torrents/delete" => {
            qb.torrents
                .retain(|t| !hashes.iter().any(|h| t["hash"].as_str() == Some(h)));
            String::new()
        }
        _ => String::new(),
    };
    text.into_response()
}

/// 启动有状态模拟服务，返回端口。
async fn start_qb(state: SharedQb) -> u16 {
    let app = axum::Router::new().fallback(qb_handler).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    port
}

/// 单文件种子（下载目录映射为 `/downloads`）。
fn single_file_torrent(hash: &str, name: &str, tag: &str, progress: f64) -> (Value, Value) {
    let info = json!({
        "added_on": 1_765_000_000, "amount_left": if progress >= 1.0 { 0 } else { 512 },
        "category": "", "completed": 1024, "content_path": format!("/downloads/{name}"),
        "dl_limit": 0, "dlspeed": 0, "hash": hash, "infohash_v1": hash, "infohash_v2": "",
        "name": name, "progress": progress, "ratio_limit": -2, "save_path": "/downloads",
        "seeding_time_limit": -2, "size": 1024,
        "state": if progress >= 1.0 { "stalledUP" } else { "downloading" },
        "tags": tag, "total_size": 1024, "up_limit": 0, "upspeed": 0,
    });
    let files = json!([{
        "availability": 1, "index": 0, "is_seed": progress >= 1.0, "name": name,
        "piece_range": [0, 1], "priority": 1, "progress": progress, "size": 1024,
    }]);
    (info, files)
}

fn set_progress(qb: &SharedQb, hash: &str, progress: f64) {
    let mut qb = qb.lock().unwrap();
    for torrent in &mut qb.torrents {
        if torrent["hash"].as_str() == Some(hash) {
            torrent["progress"] = json!(progress);
            torrent["amount_left"] = json!(0);
            torrent["state"] = json!("stalledUP");
        }
    }
    if let Some(Value::Array(files)) = qb.files.get_mut(hash) {
        for file in files {
            file["progress"] = json!(progress);
            file["is_seed"] = json!(true);
        }
    }
}

/// 模拟服务收到的、指定路径的请求正文。
fn qb_calls(qb: &SharedQb, path: &str) -> Vec<String> {
    qb.lock()
        .unwrap()
        .log
        .iter()
        .filter(|(p, _)| p == path)
        .map(|(_, body)| body.clone())
        .collect()
}

async fn scalar(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// 等待条件成立（最多 60 秒），超时返回最后一次的说明。
async fn wait_for<F, Fut>(mut check: F) -> Result<(), String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let mut last = String::new();
    for _ in 0..600 {
        match check().await {
            Ok(()) => return Ok(()),
            Err(why) => last = why,
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Err(last)
}

const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const TRANSFERRED: &str = "tags=%E5%B7%B2%E6%95%B4%E7%90%86";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloader_completion_e2e_with_restart() {
    if std::env::var_os("MOVIEPILOT_TEST_PG_URL").is_none() {
        eprintln!("未设置 MOVIEPILOT_TEST_PG_URL，跳过需要数据库的用例");
        return;
    }
    let contract = contract();
    let mut harness = Harness::new(&contract).await;
    harness.by_name = json!({
        "Other": {"type": "电影", "title": "另一部电影", "year": "2025", "tmdb_id": 101,
                  "media_source": "themoviedb", "media_id": "101", "category": "华语电影"},
    })
    .as_object()
    .unwrap()
    .clone();
    let root_path = harness.sandbox.0.clone();
    let root = harness.root.clone();
    build_tree(
        &root_path,
        &[
            "downloads/Movie.2026.1080p.mkv",
            "downloads/Other.2025.1080p.mkv",
            "library/",
        ],
    );
    let tag = harness.torrent_tag.clone();
    let qb: SharedQb = Arc::new(Mutex::new(QbState::default()));
    {
        let mut state = qb.lock().unwrap();
        for (hash, name, progress) in [
            (HASH_A, "Movie.2026.1080p.mkv", 0.5),
            (HASH_B, "Other.2025.1080p.mkv", 1.0),
        ] {
            let (info, files) = single_file_torrent(hash, name, &tag, progress);
            state.torrents.push(info);
            state.files.insert(hash.to_owned(), files);
        }
        // 种子 B 由上一进程送进整理后中断，先藏起来，避免本进程的定时整理抢先处理。
        state.torrents.retain(|t| t["hash"] != HASH_B);
    }
    let port = start_qb(Arc::clone(&qb)).await;
    let downloaders = replace_strings(
        &replace_strings(&contract["downloaders"], "<port>", &port.to_string()),
        ROOT,
        &root,
    );
    set_config(&harness.pool, "Downloaders", Some(&downloaders)).await;
    let mut directories = replace_strings(&contract["directories"]["monitor"], ROOT, &root);
    set_config(&harness.pool, "Directories", Some(&directories)).await;
    seed(
        &harness.pool,
        &json!({"downloadhistory": [{
            "date": "2026-12-10 16:00:00", "download_hash": HASH_A, "downloader": "qb",
            "episodes": "", "media_id": "100", "media_source": "themoviedb",
            "path": format!("{ROOT}/downloads/Movie.2026.1080p.mkv"), "seasons": "",
            "title": "测试电影", "torrent_name": "Movie.2026.1080p.mkv", "type": "电影",
            "username": "admin", "year": "2026"}]}),
        &root,
    )
    .await;
    let recorders = Recorders {
        requests: Arc::new(Mutex::new(Vec::new())),
        pending: Arc::new(Mutex::new(Vec::new())),
        notices: Arc::new(Notices::default()),
        network: Arc::new(Mutex::new(Vec::new())),
        events: Vec::new(),
    };
    let new_runtime =
        || harness.runtime(downloaders.clone(), Arc::new(RecordingSleeper::default()));
    let pool = harness.pool.clone();

    // 一、下载中：定时整理没有可整理的任务。
    // 端到端走真正的整理（不接对拍用的请求探针）。
    let flow = e2e_flow(&harness, new_runtime(), &recorders).await;
    flow.start(1);
    // 与 Python 相同：没有已完成未整理的任务时返回 false。
    let idle = flow.process_downloader(None).await;
    if !matches!(idle, Ok(false)) {
        flow.close().await;
        panic!("下载中时定时整理应无任务：{idle:?}");
    }
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM transferhistory").await,
        0
    );
    assert!(qb_calls(&qb, "/api/v2/torrents/addTags").is_empty());

    // 二、下载完成：定时整理移动入库、打上已整理标签并删种（含文件）。
    set_progress(&qb, HASH_A, 1.0);
    let started = flow.process_downloader(None).await;
    let settled = wait_for(|| {
        let pool = pool.clone();
        let qb = Arc::clone(&qb);
        async move {
            let done = scalar(&pool, "SELECT count(*) FROM transferhistory WHERE status").await;
            let deleted = qb_calls(&qb, "/api/v2/torrents/delete");
            if done == 1 && !deleted.is_empty() {
                Ok(())
            } else {
                Err(format!("整理历史 {done} 条，删种请求 {deleted:?}"))
            }
        }
    })
    .await;
    flow.close().await;
    assert!(started.unwrap());
    settled.unwrap();
    assert_eq!(
        qb_calls(&qb, "/api/v2/torrents/addTags"),
        vec![format!("hashes={HASH_A}&{TRANSFERRED}")]
    );
    assert_eq!(
        qb_calls(&qb, "/api/v2/torrents/delete"),
        vec![format!("hashes={HASH_A}&deleteFiles=True")]
    );
    assert!(qb.lock().unwrap().torrents.is_empty());
    let after = tree(&root_path);
    assert!(
        !after.contains(&"downloads/Movie.2026.1080p.mkv".to_owned()),
        "{after:?}"
    );
    assert!(
        after
            .iter()
            .any(|p| p.starts_with("library/") && p.ends_with("1080p.mkv")),
        "{after:?}"
    );
    assert!(recorders.notices.0.lock().unwrap().is_empty());
    drop(flow);

    // 三、杀进程后恢复：上一进程已把种子 B（复制）持久准入，未执行就被杀，租约未释放并已过期。
    directories[0]["transfer_type"] = json!("copy");
    set_config(&harness.pool, "Directories", Some(&directories)).await;
    {
        let (info, _) = single_file_torrent(HASH_B, "Other.2025.1080p.mkv", &tag, 1.0);
        qb.lock().unwrap().torrents.push(info);
    }
    let killed = harness.compose().await;
    let item = killed
        .storage()
        .get_item(&root_path.join("downloads/Other.2025.1080p.mkv"))
        .await
        .unwrap()
        .unwrap();
    let mut task = mp_transfer::task::TransferTask::new(item);
    task.meta = Some(mp_meta::parse_metainfo_path(
        &format!("{root}/downloads/Other.2025.1080p.mkv"),
        None,
        &harness.options,
    ));
    task.library_type_folder = None;
    task.library_category_folder = None;
    task.background = Some(true);
    task.manual = Some(false);
    task.downloader = Some("qb".to_owned());
    task.download_hash = Some(HASH_B.to_owned());
    killed
        .leases()
        .admit_transfer(&mut task, None, |t| {
            mp_transfer::planner::build_planning_input(t, None)
        })
        .await
        .unwrap();
    drop(killed);
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM transferpending").await,
        1
    );
    execute(
        &pool,
        "UPDATE transferpending SET lease_expires_at = '2000-01-01T00:00:00+00:00'",
    )
    .await;

    // 新进程：恢复调度认领遗留任务并整理入库。扫描记录随进程丢失、种子又在下载器监控目录内，
    // 结算时与 Python 相同不打标签，留给下一次定时整理。
    let current = e2e_flow(&harness, new_runtime(), &recorders).await;
    current.start(1);
    let replayed = wait_for(|| {
        let pool = pool.clone();
        async move {
            let done = scalar(&pool, "SELECT count(*) FROM transferhistory WHERE status").await;
            let pending = scalar(&pool, "SELECT count(*) FROM transferpending").await;
            if done == 2 && pending == 0 {
                Ok(())
            } else {
                Err(format!("整理历史 {done} 条、遗留登记 {pending} 条"))
            }
        }
    })
    .await;
    let tags_after_replay = qb_calls(&qb, "/api/v2/torrents/addTags").len();
    // 恢复后的定时整理：种子 B 已整理过，跳过整理并补打已整理标签。
    let rerun = if replayed.is_ok() {
        current
            .process_downloader(None)
            .await
            .map_err(|e| format!("{e:?}"))
    } else {
        Ok(false)
    };
    let tagged = wait_for(|| {
        let qb = Arc::clone(&qb);
        async move {
            let tagged = qb_calls(&qb, "/api/v2/torrents/addTags").len();
            if tagged == 2 {
                Ok(())
            } else {
                Err(format!("打标签 {tagged} 次"))
            }
        }
    })
    .await;
    // 再跑一次：已整理的种子不再送进整理。
    let idle = if tagged.is_ok() {
        current
            .process_downloader(None)
            .await
            .map_err(|e| format!("{e:?}"))
    } else {
        Ok(false)
    };
    current.close().await;
    replayed.unwrap();
    assert_eq!(tags_after_replay, 1);
    assert!(rerun.unwrap());
    tagged.unwrap();
    assert!(!idle.unwrap(), "已整理的种子不应再送进整理");
    assert_eq!(
        qb_calls(&qb, "/api/v2/torrents/addTags")[1],
        format!("hashes={HASH_B}&{TRANSFERRED}")
    );
    assert_eq!(qb_calls(&qb, "/api/v2/torrents/delete").len(), 1);
    let torrents = qb.lock().unwrap().torrents.clone();
    assert_eq!(torrents.len(), 1);
    assert!(torrents[0]["tags"].as_str().unwrap().contains("已整理"));
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM transferhistory").await,
        2
    );
    // 复制保留源文件。
    assert!(root_path.join("downloads/Other.2025.1080p.mkv").exists());
}

/// 端到端用的整理工作流：联动接入有状态模拟服务，挂载盘判断为本地盘，待确认核对为空操作。
async fn e2e_flow(
    harness: &Harness,
    runtime: DownloaderRuntime,
    recorders: &Recorders,
) -> Arc<TransferFlow> {
    runtime.qbittorrent().init_module().await.unwrap();
    let flow = harness.compose().await;
    let mut link = DownloaderLink::new(runtime);
    link.messenger = recorders.notices.clone();
    link.pending = Some(Arc::new(|| Box::pin(async { Ok(()) })));
    link.network_filesystem = Arc::new(|_: &Path| false);
    flow.set_downloader_link(link);
    flow
}
