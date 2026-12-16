//! `mp-transfer` 集成测试的公共部分：契约读取、临时库、固定时钟与表行快照。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use mp_history::HistoryClock;
use mp_runtime::clock::ManualClock;
use mp_transfer::error::TransferError;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

pub use crate::support::TestDb;

/// 契约中的固定起始时刻与宿主时区。
pub const T0: &str = "2026-08-27T10:00:00Z";
/// 契约导出时的宿主时区。
pub const TIMEZONE: &str = "Asia/Shanghai";
/// 契约中临时根目录的占位符。
pub const ROOT: &str = "<root>";

/// 读取 `contracts/transfer/{name}`。
pub fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/transfer")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

/// 已执行全新安装的临时库与连接池。
pub async fn fresh_db(label: &str) -> (TestDb, PgPool) {
    let db = TestDb::create(label).await;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(8)
        .connect_with(db.options())
        .await
        .expect("连接测试库失败");
    mp_db::prepare_database(&pool).await.expect("准备结构");
    (db, pool)
}

/// 起始时刻。
pub fn t0() -> Timestamp {
    T0.parse().unwrap()
}

/// 相对起始时刻若干秒（可带小数）。
pub fn at(seconds: f64) -> Timestamp {
    t0().checked_add(SignedDuration::from_secs_f64(seconds))
        .unwrap()
}

/// 手动时钟与契约时区组成的历史时钟。
pub fn manual_clock() -> (Arc<ManualClock>, HistoryClock) {
    let manual = Arc::new(ManualClock::new(t0()));
    let clock = HistoryClock::new(manual.clone(), TimeZone::get(TIMEZONE).unwrap());
    (manual, clock)
}

/// 错误的契约形式（Python 异常类名与消息）。
pub fn error_json(error: &TransferError) -> Value {
    json!({"error": error.python_type(), "message": error.to_string()})
}

const INT_COLUMNS: [&str; 6] = [
    "id",
    "input_version",
    "checkpoint_version",
    "attempt_count",
    "retry_generation",
    "retry_count",
];
const PENDING_COLUMNS: [&str; 23] = [
    "id",
    "task_id",
    "storage",
    "src_path",
    "created_at",
    "state",
    "updated_at",
    "last_error",
    "input_version",
    "planning_input",
    "input_fingerprint",
    "checkpoint_version",
    "checkpoint_payload",
    "planned_at",
    "lease_owner",
    "lease_token",
    "lease_expires_at",
    "heartbeat_at",
    "attempt_count",
    "execution_state",
    "retry_generation",
    "retry_count",
    "retry_due_at",
];

/// `transferpending` 全表快照（列与导出脚本的 `PENDING_COLUMNS` 相同，按主键排序）。
pub async fn pending_rows(pool: &PgPool) -> Vec<Value> {
    let rows = sqlx::query(
        "SELECT id, task_id, storage, src_path, created_at, state, updated_at, last_error, \
         input_version, planning_input::text AS planning_input, input_fingerprint, \
         checkpoint_version, checkpoint_payload::text AS checkpoint_payload, planned_at, \
         lease_owner, lease_token, lease_expires_at, heartbeat_at, attempt_count, execution_state, \
         retry_generation, retry_count, retry_due_at FROM transferpending ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.iter()
        .map(|row| {
            let mut out = Map::new();
            for column in PENDING_COLUMNS {
                let value = if INT_COLUMNS.contains(&column) {
                    row.get::<Option<i32>, _>(column)
                        .map_or(Value::Null, Value::from)
                } else {
                    row.get::<Option<String>, _>(column)
                        .map_or(Value::Null, Value::String)
                };
                out.insert(column.to_owned(), value);
            }
            Value::Object(out)
        })
        .collect()
}

/// 把 `<root>` 换成实际根目录。
pub fn denormalize(value: &Value, root: &str) -> Value {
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

/// 逐项比较两个 JSON 值，失败时给出第一个差异的路径。
pub fn assert_json_eq(actual: &Value, expected: &Value, context: &str) {
    if let Some(path) = first_difference(actual, expected, String::new()) {
        panic!(
            "{context}：{path} 不一致\n实际：{}\n期望：{}",
            pointer(actual, &path),
            pointer(expected, &path)
        );
    }
}

fn pointer(value: &Value, path: &str) -> String {
    value
        .pointer(path)
        .map_or_else(|| "<缺失>".to_owned(), ToString::to_string)
}

fn first_difference(actual: &Value, expected: &Value, path: String) -> Option<String> {
    match (actual, expected) {
        (Value::Object(a), Value::Object(e)) => {
            for key in a.keys().chain(e.keys()) {
                let child = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
                match (a.get(key), e.get(key)) {
                    (Some(av), Some(ev)) => {
                        if let Some(found) = first_difference(av, ev, child) {
                            return Some(found);
                        }
                    }
                    _ => return Some(child),
                }
            }
            None
        }
        (Value::Array(a), Value::Array(e)) => {
            if a.len() != e.len() {
                return Some(path);
            }
            a.iter()
                .zip(e)
                .enumerate()
                .find_map(|(i, (av, ev))| first_difference(av, ev, format!("{path}/{i}")))
        }
        _ => (actual != expected).then_some(path),
    }
}

/// 导出脚本 `_normalize`：临时根目录写成 `<root>`，遮盖随文件系统变化的文件项字段。
pub fn normalize(value: &Value, root: &str) -> Value {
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

/// 临时目录（删除时清理）。
pub struct TempDir(pub PathBuf);

impl TempDir {
    /// 在系统临时目录下新建。
    pub fn new(prefix: &str) -> Self {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).unwrap();
        let name = u64::from_le_bytes(bytes);
        let path = std::env::temp_dir().join(format!("{prefix}{name:016x}"));
        std::fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    /// 根目录文本。
    pub fn root(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 导出脚本 `_build_tree`：文件内容为条目文本，文件与目录的修改时间固定。
pub fn build_tree(root: &std::path::Path, entries: &[Value], mtime: f64) {
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(mtime);
    for entry in entries {
        let entry = entry.as_str().unwrap();
        let path = root.join(entry.trim_end_matches('/'));
        if entry.ends_with('/') {
            std::fs::create_dir_all(&path).unwrap();
        } else {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, entry.as_bytes()).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_times(
                std::fs::FileTimes::new()
                    .set_accessed(time)
                    .set_modified(time),
            )
            .unwrap();
        }
    }
    let mut dirs: Vec<&str> = entries
        .iter()
        .filter_map(Value::as_str)
        .filter(|e| e.ends_with('/'))
        .collect();
    dirs.sort_by_key(|e| std::cmp::Reverse(e.len()));
    for entry in dirs {
        let dir = std::fs::File::open(root.join(entry.trim_end_matches('/'))).unwrap();
        dir.set_times(
            std::fs::FileTimes::new()
                .set_accessed(time)
                .set_modified(time),
        )
        .unwrap();
    }
}

/// 不经文件系统代理的本地存储。
pub fn local_storage() -> mp_storage::LocalStorage {
    let settings: mp_fsworker::SettingsProvider = Arc::new(|| mp_fsworker::FsProxySettings {
        enabled: false,
        ..mp_fsworker::FsProxySettings::default()
    });
    let fs = mp_fsworker::FsProxy::new(PathBuf::from("/nonexistent"), Vec::new(), settings);
    mp_storage::LocalStorage::new(
        Arc::new(fs),
        Arc::new(mp_storage::LocalSettings::default),
        mp_runtime::progress::ProgressStore::new(),
        mp_storage::TransferStops::new(),
    )
}

/// 由导出的元数据快照还原 `MetaInfo`（含离散集号）。
pub fn meta_from_snapshot(snapshot: &Value) -> Option<mp_meta::MetaInfo> {
    let Value::Object(map) = snapshot else {
        return None;
    };
    let mut fields = map.clone();
    let episodes: Vec<i64> = fields
        .remove("episode_list")
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let explicit: Option<Vec<i64>> = fields
        .remove("explicit_episodes")
        .and_then(|v| serde_json::from_value(v).ok());
    let mut meta: mp_meta::MetaInfo = serde_json::from_value(Value::Object(fields)).unwrap();
    if meta.episode_list() != episodes {
        meta.set_episode_list(&episodes);
    }
    meta.set_explicit_episodes(explicit);
    assert_eq!(meta.episode_list(), episodes);
    Some(meta)
}

/// `MediaInfo(**spec)`。
pub fn media_from_spec(spec: &Value) -> Option<mp_recognize::MediaInfo> {
    let Value::Object(map) = spec else {
        return None;
    };
    let mut media = mp_recognize::MediaInfo::new();
    for (key, value) in map {
        if key == "type" {
            media.set_type(value.as_str().and_then(mp_meta::MediaType::from_zh));
        } else {
            media.set(key, value.clone());
        }
    }
    Some(media)
}

/// 任意查询的行快照：`INT4` 列为整数，其余列按文本读取（`json` 列需在 SQL 中转为 `::text`）。
pub async fn query_rows(pool: &PgPool, sql: &'static str) -> Vec<Value> {
    use sqlx::{Column, TypeInfo};
    let rows = sqlx::query(sql).fetch_all(pool).await.unwrap();
    rows.iter()
        .map(|row| {
            let mut out = Map::new();
            for column in row.columns() {
                let name = column.name();
                let value = if column.type_info().name() == "INT4" {
                    row.get::<Option<i32>, _>(name)
                        .map_or(Value::Null, Value::from)
                } else {
                    row.get::<Option<String>, _>(name)
                        .map_or(Value::Null, Value::String)
                };
                out.insert(name.to_owned(), value);
            }
            Value::Object(out)
        })
        .collect()
}

/// 规划契约中的命名配置（模板默认值、扩展名与固定主机名）。
pub fn naming_settings(doc: &Value) -> mp_naming::NamingSettings {
    let strings = |v: &Value| -> Vec<String> { serde_json::from_value(v.clone()).unwrap() };
    let defaults = &doc["defaults"];
    mp_naming::NamingSettings {
        movie_rename_format: defaults["MOVIE_RENAME_FORMAT"].as_str().unwrap().to_owned(),
        tv_rename_format: defaults["TV_RENAME_FORMAT"].as_str().unwrap().to_owned(),
        default_sub: defaults["DEFAULT_SUB"].as_str().map(str::to_owned),
        media_extensions: strings(&doc["media_extensions"]),
        subtitle_extensions: strings(&doc["subtitle_extensions"]),
        audio_extensions: strings(&doc["audio_extensions"]),
        instance_name: doc["meta"]["hostname"].as_str().unwrap().to_owned(),
    }
}
