//! 待确认下载核对的契约回放（工单 #57）。
//!
//! `contracts/download_pending/reconcile.json` 由 `scripts/export_download_pending_contract.py` 在 Python 版上导出：
//! 对模拟 qBittorrent `WebUI` 的三个版本画像，每组场景先启动按录制顺序应答的模拟服务、按契约装配下载器模块，
//! 清空下载记录、失败、待确认与 Outbox 表并按 `seed` 插入待确认与下载历史行，再依次调用
//! `list_pending_downloads`、`clear_pending_downloads_for_media` 与 `reconcile_pending_downloads`。这里按同一顺序
//! 调用 [`mp_download::submission::DownloadSubmitter`] 的同名方法：提交链由 `mp_api::download_submit::compose`
//! 装配，注入固定时钟、时区与下载事实标识，`DownloadAdded` 的即时投递只记录事件键。`concurrent` 场景在两个任务里
//! 同时核对，比较两次各自转正的条数（排序后）。
//!
//! 逐项比较调用结果，场景结束时比较五张表、即时投递的事件键、模拟服务收到的请求序列与等待记录。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

#[path = "../../mp-downloader/tests/common/mod.rs"]
mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use common::{MockServer, RecordingSleeper, with_priority_read_back};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_api::download_submit::{ComposeOptions, PublishFn};
use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery, ParseConfig};
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_download::records::settlement::Occurrence;
use mp_download::submission::DownloadSubmitter;
use mp_download::{DownloaderRuntime, PendingReconciliationResult};
use mp_downloader::qbittorrent::{ClientDeps, ModuleDeps, QbittorrentModule};
use mp_meta::{MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_runtime::clock::ManualClock;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;

const ROOT: &str = "<root>";
const TABLES: [&str; 5] = [
    "downloadhistory",
    "downloadfiles",
    "downloadfailure",
    "downloadpending",
    "outboxmessage",
];

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/download_pending/reconcile.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）。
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

/// 核对不调用识别服务；保留解析选项供标题元数据重建使用。
#[derive(Debug)]
struct NoRecognizer {
    options: Arc<ParseOptions>,
}

impl MediaRecognizer for NoRecognizer {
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
        Box::pin(async { Err("未使用".to_owned()) })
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
        _mtype: Option<mp_meta::MediaType>,
        _media_source: &'a str,
        _media_id: &'a str,
        _episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async { Err("未使用".to_owned()) })
    }

    fn recognize_media_with_meta<'a>(
        &'a self,
        _meta: &'a mut MetaInfo,
        _mtype: Option<mp_meta::MediaType>,
        _media_source: &'a str,
        _media_id: &'a str,
        _episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async { Err("未使用".to_owned()) })
    }
}

/// 固定的下载事实标识。
struct FixedOccurrence(String);

impl Occurrence for FixedOccurrence {
    fn next_hex(&self) -> String {
        self.0.clone()
    }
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

/// 导出脚本 `_seed`：按列名插入（`json_populate_record`）。
async fn seed(pool: &PgPool, seed: &Value, root: &str) {
    for (table, key) in [
        ("downloadpending", "pending"),
        ("downloadhistory", "history"),
    ] {
        for row in seed
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let row = replace_strings(row, ROOT, root);
            let columns: Vec<&str> = row
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            let columns = columns.join(", ");
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {table} ({columns}) SELECT {columns} \
                 FROM json_populate_record(NULL::{table}, CAST($1 AS json))"
            )))
            .bind(row.to_string())
            .execute(pool)
            .await
            .unwrap();
        }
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

struct Harness {
    _db: TestDb,
    _config: TempDir,
    _sandbox: TempDir,
    root: String,
    pool: PgPool,
    service: Arc<AuthService>,
    options: Arc<ParseOptions>,
    published: Arc<Mutex<Vec<String>>>,
    clock: Arc<ManualClock>,
    tz: TimeZone,
    occurrence: String,
    torrent_tag: String,
}

impl Harness {
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("download_pending").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new("download-pending-sandbox");
        let config = TempDir::new("download-pending-config");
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
        let options = ParseConfig::default().parse_options(&settings);
        let torrent_tag = settings.torrent_tag.clone();
        assert_eq!(json!(torrent_tag), contract["torrent_tag"]);
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let config_values = replace_strings(&contract["system_config"], ROOT, &root);
        for (key, value) in config_values.as_object().unwrap() {
            set_config(&pool, key, value).await;
        }
        let now: Timestamp = contract["fixed_now"].as_str().unwrap().parse().unwrap();
        Self {
            _db: db,
            _config: config,
            _sandbox: sandbox,
            root,
            pool,
            service,
            options,
            published: Arc::new(Mutex::new(Vec::new())),
            clock: Arc::new(ManualClock::new(now)),
            tz: TimeZone::get(contract["timezone"].as_str().unwrap()).unwrap(),
            occurrence: contract["occurrence"].as_str().unwrap().to_owned(),
            torrent_tag,
        }
    }

    /// 本组场景的提交链：按本次模拟服务装配的下载器模块。
    async fn submitter(
        &self,
        downloaders: Value,
        sleeper: Arc<RecordingSleeper>,
    ) -> Arc<DownloadSubmitter> {
        set_config(&self.pool, "Downloaders", &downloaders).await;
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&self.service));
        state.set_recognizer(Arc::new(NoRecognizer {
            options: Arc::clone(&self.options),
        }));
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
                publish: Some(publish),
                ..ComposeOptions::default()
            },
        )
        .await
        .unwrap();
        Arc::new(submitter)
    }

    fn summary(&self, result: &PendingReconciliationResult) -> Value {
        let now = self.clock_now();
        json!({
            "confirmed": result.confirmed.iter().map(|item| json!({
                "pending_key": item.record.pending_key,
                "downloader": item.downloader,
                "download_hash": item.download_hash,
                "context": Value::Object(item.context.to_dict(now, &self.tz)),
            })).collect::<Vec<_>>(),
            "still_pending": result.still_pending.iter().map(|r| r.pending_key.clone()).collect::<Vec<_>>(),
            "released": result.released.iter().map(|r| r.pending_key.clone()).collect::<Vec<_>>(),
        })
    }

    fn clock_now(&self) -> Timestamp {
        use mp_runtime::clock::Clock as _;
        self.clock.now()
    }

    async fn invoke(&self, submitter: &Arc<DownloadSubmitter>, call: &Value) -> Value {
        let target_keys: Option<Vec<String>> = call.get("target_keys").map(|keys| {
            keys.as_array()
                .unwrap()
                .iter()
                .map(|k| k.as_str().unwrap().to_owned())
                .collect()
        });
        let subscription_id = call.get("subscription_id").and_then(Value::as_i64);
        match call["op"].as_str().unwrap() {
            "reconcile" => {
                let result = submitter
                    .reconcile_pending_downloads(target_keys.as_deref(), subscription_id)
                    .await
                    .unwrap();
                self.summary(&result)
            }
            "list" => json!(
                submitter
                    .list_pending_downloads(target_keys.as_deref(), subscription_id)
                    .await
                    .into_iter()
                    .map(|r| r.pending_key)
                    .collect::<Vec<_>>()
            ),
            "clear" => {
                let media = match &call["media"] {
                    Value::Object(map) => Some(MediaInfo::from_dict(map).unwrap()),
                    _ => None,
                };
                json!(
                    submitter
                        .clear_pending_downloads_for_media(media.as_ref())
                        .await
                )
            }
            "concurrent" => {
                let spawn = || {
                    let submitter = Arc::clone(submitter);
                    tokio::spawn(async move {
                        submitter
                            .reconcile_pending_downloads(None, None)
                            .await
                            .unwrap()
                            .confirmed
                            .len()
                    })
                };
                let (first, second) = (spawn(), spawn());
                let mut counts = vec![first.await.unwrap(), second.await.unwrap()];
                counts.sort_unstable();
                json!(counts)
            }
            other => panic!("未知调用 {other}"),
        }
    }
}

fn check(failures: &mut Vec<String>, label: &str, actual: &Value, expected: &Value) {
    if !common::json_equal(actual, expected) {
        failures.push(format!("{label}：\n  期望 {expected}\n  实际 {actual}"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_pending_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let mut failures = Vec::new();
    for profile in contract["profiles"].as_array().unwrap() {
        let profile_name = profile["name"].as_str().unwrap();
        for scenario in profile["scenarios"].as_array().unwrap() {
            let name = format!("{profile_name}/{}", scenario["name"].as_str().unwrap());
            let recorded = &with_priority_read_back(scenario["qbittorrent"].as_array().unwrap());
            let server = MockServer::start(recorded).await;
            let downloaders = replace_strings(
                &server.substitute(&contract["downloaders"]),
                ROOT,
                &harness.root,
            );
            reset_tables(&harness.pool).await;
            seed(&harness.pool, &scenario["seed"], &harness.root).await;
            harness.published.lock().unwrap().clear();
            let sleeper = Arc::new(RecordingSleeper::default());
            let submitter = harness.submitter(downloaders, Arc::clone(&sleeper)).await;
            for (index, item) in scenario["results"].as_array().unwrap().iter().enumerate() {
                let actual = harness.invoke(&submitter, &item["call"]).await;
                check(
                    &mut failures,
                    &format!("{name} #{index} {}", item["call"]),
                    &server.normalize(&replace_strings(&actual, &harness.root, ROOT)),
                    &item["result"],
                );
            }
            check(
                &mut failures,
                &format!("{name} 表"),
                &server.normalize(&replace_strings(
                    &tables(&harness.pool).await,
                    &harness.root,
                    ROOT,
                )),
                &scenario["tables"],
            );
            check(
                &mut failures,
                &format!("{name} 即时投递"),
                &json!(*harness.published.lock().unwrap()),
                &scenario["published"],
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
                    e["request"] = replace_strings(&e["request"], ROOT, &harness.root);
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
