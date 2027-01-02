//! `mp-transfer-flow` 集成测试的公共部分：契约读取、临时库与目录树、规范化与比较。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;

use jiff::tz::TimeZone;
use mp_history::HistoryClock;
use mp_runtime::clock::ManualClock;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

pub use crate::support::TestDb;

/// 契约中临时根目录的占位符。
pub const ROOT: &str = "<root>";

/// 读取 `contracts/transfer_workflow/{name}`。
pub fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/transfer_workflow")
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

/// 固定时刻的历史时钟（宿主时区 Asia/Shanghai）。
pub fn clock() -> (Arc<ManualClock>, HistoryClock) {
    let manual = Arc::new(ManualClock::new("2026-08-27T01:30:00Z".parse().unwrap()));
    let clock = HistoryClock::new(manual.clone(), TimeZone::get("Asia/Shanghai").unwrap());
    (manual, clock)
}

/// 按契约的 `tree`（相对路径与字节数）建目录树，文件与目录的修改时间固定为 `mtime`。
pub fn build_sized_tree(root: &std::path::Path, entries: &[Value], mtime: f64) {
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(mtime);
    let mut dirs = std::collections::BTreeSet::new();
    for entry in entries {
        let rel = entry["path"].as_str().unwrap();
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(entry["size"].as_u64().unwrap()).unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_accessed(time)
                .set_modified(time),
        )
        .unwrap();
        let mut parent = std::path::Path::new(rel).parent();
        while let Some(dir) = parent.filter(|p| !p.as_os_str().is_empty()) {
            dirs.insert(dir.to_path_buf());
            parent = dir.parent();
        }
    }
    let mut ordered: Vec<_> = dirs.into_iter().collect();
    ordered.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    ordered.push(PathBuf::new());
    for dir in ordered {
        let handle = std::fs::File::open(root.join(dir)).unwrap();
        handle
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(time)
                    .set_modified(time),
            )
            .unwrap();
    }
}

/// 表的全部行（`json_agg` 按主键排序）。
pub async fn table_rows(pool: &PgPool, table: &str) -> Vec<Value> {
    let columns = crate::support::contract_columns(pool, table)
        .await
        .join(", ");
    let sql = format!(
        "SELECT coalesce(json_agg(t ORDER BY t.id), '[]')::text FROM (SELECT {columns} FROM {table}) t"
    );
    let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

/// 按导出时的表行写入种子数据，并把主键序列推进到最大值。
pub async fn seed_table(pool: &PgPool, table: &str, rows: &Value) {
    let sql = format!(
        "INSERT INTO {table} SELECT * FROM json_populate_recordset(NULL::{table}, $1::json)"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(rows.to_string())
        .execute(pool)
        .await
        .unwrap();
    let sql = format!(
        "SELECT setval(pg_get_serial_sequence('{table}', 'id'), coalesce(max(id), 0) + 1, false) FROM {table}"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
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

/// 不经文件系统代理的本地存储。
pub fn local_storage() -> mp_storage::LocalStorage {
    let settings: mp_fsworker::SettingsProvider = Arc::new(|| mp_fsworker::FsProxySettings {
        enabled: false,
        ..mp_fsworker::FsProxySettings::default()
    });
    storage_with(settings)
}

/// 按给定的文件系统代理配置建本地存储；启用代理时因程序不存在而操作失败。
pub fn storage_with(settings: mp_fsworker::SettingsProvider) -> mp_storage::LocalStorage {
    let fs = mp_fsworker::FsProxy::new(PathBuf::from("/nonexistent"), Vec::new(), settings);
    mp_storage::LocalStorage::new(
        Arc::new(fs),
        Arc::new(mp_storage::LocalSettings::default),
        mp_runtime::progress::ProgressStore::new(),
        mp_storage::TransferStops::new(),
    )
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
