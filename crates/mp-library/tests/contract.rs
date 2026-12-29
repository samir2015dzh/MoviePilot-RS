//! 回放 `contracts/mediaserver/{units,sync,existence}.json`（`scripts/export_mediaserver_contract.py` 在 Python 版上
//! 导出）：Emby 换成按录制顺序应答的本机模拟服务，逐项比较结果、进度、条目表与发出的请求。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-mediaserver/tests/common/mod.rs"]
mod common;
#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use common::{MockServer, json_equal};
use mp_download::existence::MediaServerItemCache;
use mp_fsworker::{FsProxy, FsProxySettings};
use mp_library::store::SyncItem;
use mp_library::sync::normalize_item_type;
use mp_library::{
    IdentityRecognizer, LibraryExistence, LibrarySync, LocalLibrary, MediaServerChain,
    MediaServerItemStore, MediaServerRuntime, SyncError, SyncHost, service_configs, sign,
    sync_schedules,
};
use mp_mediaserver::emby::ClientDeps;
use mp_meta::{MediaType, ParseOptions};
use mp_naming::directory::DeviceTopology;
use mp_naming::{CategoryResolver, DirectoryConf, DirectoryHelper, NamingSettings};
use mp_recognize::MediaInfo;
use mp_storage::{LocalSettings, LocalStorage, TransferStops};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;

/// Python 内部异常的占位文本。
const INTERNAL: &str = "<内部异常>";

fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/mediaserver")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn list(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

fn report(failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

async fn runtime(mock: &MockServer, configs: &Value) -> MediaServerRuntime {
    MediaServerRuntime::assemble(
        mock.substitute(configs),
        Arc::new(|| Some("admin".to_owned())),
        ClientDeps::default(),
    )
    .await
}

#[test]
fn units_match_python_contract() {
    let contract = contract("units.json");
    let secret = contract["secret"].as_str().unwrap();
    let mut failures = Vec::new();
    for case in list(&contract["sign"]) {
        let actual = sign::sign_url(case["url"].as_str().unwrap(), secret);
        if case["signed"] != json!(actual) {
            failures.push(format!("{case}\n  实际 {actual}"));
        }
    }
    for case in list(&contract["types"]) {
        let actual = normalize_item_type(case["input"].as_str());
        if case["type"] != json!(actual) {
            failures.push(format!("{case}\n  实际 {actual}"));
        }
    }
    for case in list(&contract["schedules"]) {
        let configs = service_configs(&case["configs"], true);
        let schedules: Vec<Value> = sync_schedules(&configs, case["default"].as_i64().unwrap())
            .into_iter()
            .map(|s| json!({"id": s.job_id, "name": s.name, "server": s.server, "interval": s.hours}))
            .collect();
        let enabled: Vec<_> = service_configs(&case["configs"], false)
            .into_iter()
            .map(|conf| conf.name)
            .collect();
        if case["schedules"] != json!(schedules) || case["enabled"] != json!(enabled) {
            failures.push(format!("{case}\n  实际 {schedules:?} {enabled:?}"));
        }
    }
    report(&failures);
}

/// 记录进度，第 `stop_after` 次进度后置停止标志。
#[derive(Default)]
struct Recorder {
    progress: Mutex<Vec<Value>>,
    stop_after: Option<usize>,
}

impl SyncHost for Recorder {
    fn stopped(&self) -> bool {
        self.stop_after
            .is_some_and(|after| self.progress.lock().unwrap().len() >= after)
    }

    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>) {
        self.progress
            .lock()
            .unwrap()
            .push(json!({"value": value, "text": text, "data": data}));
    }
}

const TABLE: &str = "SELECT coalesce(json_agg(json_build_object(\
    'id', id::text, 'server', server, 'library', library, 'item_id', item_id, 'item_type', item_type, \
    'title', title, 'original_title', original_title, 'year', year, 'path', path, \
    'seasoninfo', seasoninfo::text, 'note', note::text, 'lst_mod_date', lst_mod_date, \
    'media_source', media_source, 'media_id', media_id) ORDER BY id), '[]')::text FROM mediaserveritem";

/// JSON 列按值比较（两边键间空格不同）。
fn parse_json_columns(row: &mut Value) {
    for column in ["seasoninfo", "note"] {
        if let Some(text) = row[column].as_str() {
            row[column] = json!({"json": serde_json::from_str::<Value>(text).unwrap()});
        }
    }
}

async fn execute(pool: &PgPool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

/// 比较一轮同步的进度与条目表。
async fn compare_run(label: &str, run: &Value, progress: &Value, pool: &PgPool) -> Vec<String> {
    let mut failures = Vec::new();
    for (step, (expected, actual)) in list(&run["progress"])
        .iter()
        .zip(list(progress))
        .enumerate()
    {
        if !json_equal(expected, actual) {
            failures.push(format!(
                "{label} 进度 {step}\n  期望 {expected}\n  实际 {actual}"
            ));
        }
    }
    if list(&run["progress"]).len() != list(progress).len() {
        failures.push(format!("{label} 进度条数不同：实际 {progress}"));
    }
    let text: String = sqlx::query_scalar(TABLE).fetch_one(pool).await.unwrap();
    let mut actual: Value = serde_json::from_str(&text).unwrap();
    let mut expected = run["table"].clone();
    for rows in [&mut actual, &mut expected] {
        rows.as_array_mut()
            .unwrap()
            .iter_mut()
            .for_each(parse_json_columns);
    }
    if actual != expected {
        failures.push(format!(
            "{label} 条目表\n  期望 {expected}\n  实际 {actual}"
        ));
    }
    failures
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_matches_python_contract() {
    let contract = contract("sync.json");
    let db = TestDb::create("library_sync").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let mut failures = Vec::new();
    for scenario in list(&contract["scenarios"]) {
        let name = scenario["name"].as_str().unwrap();
        execute(&pool, "TRUNCATE mediaserveritem RESTART IDENTITY").await;
        for statement in list(&scenario["seed"]) {
            execute(&pool, statement.as_str().unwrap()).await;
        }
        let exchanges = list(&scenario["exchanges"]);
        let mock = MockServer::start(exchanges).await;
        let runtime = runtime(&mock, &scenario["configs"]).await;
        let ticks = Arc::new(AtomicU32::new(0));
        let sync = LibrarySync::new(
            runtime.clone(),
            MediaServerChain::new(runtime, "unused"),
            MediaServerItemStore::new(pool.clone()),
        )
        .with_clock(Arc::new(move || {
            let tick = ticks.fetch_add(1, Ordering::SeqCst) + 1;
            format!("2026-01-02 03:04:05.{tick:06}")
        }));
        for (index, run) in list(&scenario["runs"]).iter().enumerate() {
            let host = Recorder {
                stop_after: run["stop_after"]
                    .as_u64()
                    .map(|n| usize::try_from(n).unwrap()),
                ..Recorder::default()
            };
            let error = match sync.sync(&host, run["server"].as_str()).await {
                Ok(()) => Value::Null,
                Err(SyncError::Read(_)) => json!(INTERNAL),
                Err(err) => json!(err.to_string()),
            };
            let label = format!("{name}#{index}");
            if error != run["error"] {
                failures.push(format!(
                    "{label} 错误\n  期望 {}\n  实际 {error}",
                    run["error"]
                ));
            }
            let progress = Value::Array(host.progress.into_inner().unwrap());
            failures.extend(compare_run(&label, run, &progress, &pool).await);
        }
        mock.assert_requests(name, exchanges);
    }
    report(&failures);
}

/// 不会被调用的识别。
struct NoRecognizer;

impl IdentityRecognizer for NoRecognizer {
    fn recognize_media<'a>(
        &'a self,
        _: Option<MediaType>,
        _: &'a str,
        _: &'a str,
        _: Option<&'a str>,
    ) -> mp_download::submission::BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        unreachable!("存在性查询不识别媒体")
    }
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_tree(root: &Path, tree: &Value) {
    for name in list(tree) {
        let name = name.as_str().unwrap();
        let path = root.join(name);
        if name.ends_with('/') {
            std::fs::create_dir_all(path).unwrap();
        } else {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
    }
}

/// 直接访问磁盘的本地存储。
fn local_storage() -> LocalStorage {
    let settings: mp_fsworker::SettingsProvider = Arc::new(|| FsProxySettings {
        enabled: false,
        ..FsProxySettings::default()
    });
    LocalStorage::new(
        Arc::new(FsProxy::new(
            PathBuf::from("/nonexistent"),
            Vec::new(),
            settings,
        )),
        Arc::new(LocalSettings::default),
        mp_runtime::progress::ProgressStore::new(),
        TransferStops::new(),
    )
}

fn local_library(scenario: &Value, root: &str) -> LocalLibrary {
    let env = mp_config::Environment::new([("CONFIG_DIR".to_owned(), format!("{root}/config"))]);
    let values = mp_config::SettingValues::defaults(&env);
    let settings = mp_config::Settings::from_values(env, values);
    let mut naming = NamingSettings::from_settings(&settings, "contract");
    let overrides = &scenario["settings"];
    if let Some(format) = overrides["MOVIE_RENAME_FORMAT"].as_str() {
        format.clone_into(&mut naming.movie_rename_format);
    }
    if let Some(format) = overrides["TV_RENAME_FORMAT"].as_str() {
        format.clone_into(&mut naming.tv_rename_format);
    }
    let directories: Value =
        serde_json::from_str(&scenario["directories"].to_string().replace("<root>", root)).unwrap();
    LocalLibrary {
        enabled: overrides["LOCAL_EXISTS_SEARCH"].as_bool().unwrap_or(true),
        settings: naming,
        resolver: CategoryResolver::new(None),
        directories: DirectoryHelper::new(
            DirectoryConf::list(&directories),
            Vec::new(),
            CategoryResolver::new(None),
            Arc::new(DeviceTopology),
        ),
        storages: Vec::new(),
        storage: Arc::new(local_storage()),
        options: ParseOptions::default_shared(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn existence_matches_python_contract() {
    let contract = contract("existence.json");
    let sandbox =
        TempDir(std::env::temp_dir().join(format!("mp-library-existence-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&sandbox.0);
    make_tree(&sandbox.0, &contract["tree"]);
    let root = sandbox.0.display().to_string();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://nobody@127.0.0.1:1/none")
        .unwrap();
    let mut failures = Vec::new();
    for scenario in list(&contract["scenarios"]) {
        let name = scenario["name"].as_str().unwrap();
        let exchanges = list(&scenario["exchanges"]);
        let mock = MockServer::start(exchanges).await;
        let existence = LibraryExistence::new(
            runtime(&mock, &scenario["configs"]).await,
            MediaServerItemCache::new(pool.clone()),
            local_library(scenario, &root),
            Arc::new(NoRecognizer),
        );
        for (index, call) in list(&scenario["calls"]).iter().enumerate() {
            let media = MediaInfo::from_dict(call["media"].as_object().unwrap()).unwrap();
            let outcome = existence
                .find(
                    &media,
                    call["itemid"].as_str(),
                    call["server"].as_str(),
                    call["raise"].as_bool().unwrap_or(false),
                )
                .await;
            let (key, actual) = match outcome {
                Ok(found) => (
                    "result",
                    found.map_or(
                        Value::Null,
                        |found| json!({"seasons": found.seasons.into_iter().collect::<Vec<_>>()}),
                    ),
                ),
                Err(err) => ("error", json!(err.0)),
            };
            if call.get(key) != Some(&actual) {
                failures.push(format!("{name}#{index} {call}\n  实际 {key} {actual}"));
            }
        }
        mock.assert_requests(name, exchanges);
    }
    report(&failures);
}

/// 这一轮读不到分集时保留上次同步的季集：清空会让已经入库的剧集被当成缺失，重新下载。
#[tokio::test]
async fn unreadable_episodes_keep_the_last_known_ones() {
    let db = TestDb::create("library_seasons").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let store = MediaServerItemStore::new(pool.clone());
    let entry = |seasons| SyncItem {
        server: "Emby".to_owned(),
        item_type: "电视剧".to_owned(),
        seasons,
        sync_time: "2026-12-29 10:00:00".to_owned(),
        item: mp_mediaserver::MediaServerItem {
            item_id: Some("1".to_owned()),
            title: Some("剧集".to_owned()),
            ..mp_mediaserver::MediaServerItem::default()
        },
    };
    let known = json!({"1": [1, 2, 3]});
    for (seasons, wanted) in [
        (None, json!({})),
        (Some(vec![(1, vec![1, 2, 3])]), known.clone()),
        (None, known),
        (Some(Vec::new()), json!({})),
    ] {
        store.upsert(&entry(seasons)).await.unwrap();
        let stored: String =
            sqlx::query_scalar("SELECT seasoninfo::text FROM mediaserveritem WHERE item_id = '1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&stored).unwrap(), wanted);
    }
}
