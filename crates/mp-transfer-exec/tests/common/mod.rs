//! 契约回放共用部分：一次性库的种子与表快照、临时目录树，以及与导出脚本
//! `scripts/export_transfer_execution_contract.py::normalize` 相同的规范化规则。

#![allow(dead_code)]

#[path = "../../../mp-db/tests/support/mod.rs"]
pub mod db;

use std::collections::HashMap;
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fancy_regex::{Captures, Regex};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_fsworker::{FsProxy, FsProxySettings};
use mp_history::HistoryClock;
use mp_meta::ParseOptions;
use mp_runtime::clock::ManualClock;
use mp_runtime::progress::ProgressStore;
use mp_storage::{LocalSettings, LocalStorage, TransferStops};
use mp_transfer_exec::handler::HandlerEnv;
use mp_transfer_exec::identity::checkpoint_fingerprint;
use mp_transfer_exec::runner::FaultHook;
use serde_json::{Map, Value};
use sqlx::PgPool;

/// 与导出脚本相同的四张表（种子与快照顺序）。
pub const TABLES: [&str; 4] = [
    "transferpending",
    "transferexecutionstep",
    "transferhistory",
    "transfersettlementreceipt",
];

/// 导出时的固定 UTC 时刻（本地时间 2026-08-27 09:30:00，Asia/Shanghai）。
pub const FIXED_UTC: &str = "2026-08-27T01:30:00Z";
/// 宿主时区。
pub const TIMEZONE: &str = "Asia/Shanghai";
/// 源文件固定修改时间（秒）。
pub const SOURCE_MTIME: u64 = 1_767_225_600;
/// [`SOURCE_MTIME`] 的浮点形式（`FileItem.modify_time`）。
const SOURCE_MTIME_SECONDS: f64 = 1_767_225_600.0;
/// 失败重试上限（`MAX_FAILED_RETRIES`）。
pub const MAX_FAILED_RETRIES: i64 = 3;
/// 场景任务标识。
pub const TASK_ID: &str = "task-47";
/// 初始租约。
pub const LEASE: &str = "lease-1";
/// 远期租约到期时间。
pub const LEASE_EXPIRES: &str = "2099-01-01 00:00:00.000000";
/// 认领时的 UTC 文本。
pub const LEASE_NOW: &str = "2026-08-27 01:30:00.000000";
/// 认领时的本地审计时间。
pub const FIXED_LOCAL: &str = "2026-08-27 09:30:00";

/// Python 默认 `RMT_MEDIAEXT`。
pub const MEDIA_EXTS: [&str; 18] = [
    ".mp4", ".mkv", ".ts", ".iso", ".rmvb", ".avi", ".mov", ".mpeg", ".mpg", ".wmv", ".3gp",
    ".asf", ".m4v", ".flv", ".m2ts", ".strm", ".tp", ".f4v",
];
/// Python 默认 `RMT_SUBEXT`。
pub const SUBTITLE_EXTS: [&str; 4] = [".srt", ".ass", ".ssa", ".sup"];
/// Python 默认 `RMT_AUDIOEXT`。
pub const AUDIO_EXTS: [&str; 38] = [
    ".aac", ".ac3", ".amr", ".caf", ".cda", ".dsf", ".dff", ".kar", ".m4a", ".mp1", ".mp2", ".mp3",
    ".mid", ".mod", ".mka", ".mpc", ".nsf", ".ogg", ".pcm", ".rmi", ".s3m", ".snd", ".spx", ".tak",
    ".tta", ".vqf", ".wav", ".wma", ".aifc", ".aiff", ".alac", ".adif", ".adts", ".ape", ".flac",
    ".midi", ".opus", ".sfalc",
];

/// 读取 `contracts/transfer_execution/<name>`。
pub fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/transfer_execution")
        .join(name);
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// 扩展名列表。
pub fn exts(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

/// 固定时钟。
pub fn clock() -> HistoryClock {
    let now: Timestamp = FIXED_UTC.parse().unwrap();
    HistoryClock::new(
        Arc::new(ManualClock::new(now)),
        TimeZone::get(TIMEZONE).unwrap(),
    )
}

/// 不经文件系统代理的本地存储。
pub fn local_storage() -> LocalStorage {
    let settings: mp_fsworker::SettingsProvider = Arc::new(|| FsProxySettings {
        enabled: false,
        ..FsProxySettings::default()
    });
    let fs = FsProxy::new(PathBuf::from("/nonexistent"), Vec::new(), settings);
    LocalStorage::new(
        Arc::new(fs),
        Arc::new(LocalSettings::default),
        ProgressStore::new(),
        TransferStops::new(),
    )
}

/// 计划执行环境的持有者（本地存储、默认识别选项与 Python 默认扩展名）。
pub struct Fixture {
    pub storage: LocalStorage,
    parse_options: ParseOptions,
    subtitle: Vec<String>,
    audio: Vec<String>,
    media: Vec<String>,
}

impl Fixture {
    /// 新建。
    pub fn new() -> Self {
        Self {
            storage: local_storage(),
            parse_options: ParseOptions::default(),
            subtitle: exts(&SUBTITLE_EXTS),
            audio: exts(&AUDIO_EXTS),
            media: exts(&MEDIA_EXTS),
        }
    }

    /// 执行环境（无历史目标清理能力）。
    pub fn env(&self) -> HandlerEnv<'_> {
        HandlerEnv {
            storage: &self.storage,
            parse_options: &self.parse_options,
            subtitle_exts: &self.subtitle,
            audio_exts: &self.audio,
            media_exts: &self.media,
            cleanup: None,
        }
    }
}

/// 建一次性库并建表。
pub async fn database(label: &str) -> (db::TestDb, PgPool) {
    let db = db::TestDb::create(label).await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    (db, pool)
}

/// `_reset`：清空四张表并把主键序列重置为 1。
pub async fn reset(pool: &PgPool) {
    for table in TABLES {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT setval(pg_get_serial_sequence('{table}', 'id'), 1, false)"
        )))
        .execute(pool)
        .await
        .unwrap();
    }
}

/// 写入导出时执行前的表行（主键原样），并把序列推进到最大主键之后。
pub async fn seed(pool: &PgPool, seed: &Value) {
    for table in TABLES {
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
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT setval(pg_get_serial_sequence('{table}', 'id'), (SELECT max(id) FROM {table}))"
            )))
            .execute(pool)
            .await
            .unwrap();
        }
    }
}

/// `_tables`：四张表全部行（步骤按序号、其余按主键排序）。
pub async fn tables(pool: &PgPool) -> Value {
    let mut out = Map::new();
    for table in TABLES {
        out.insert(table.to_owned(), table_rows(pool, table).await);
    }
    Value::Object(out)
}

/// 单张表的全部行。
pub async fn table_rows(pool: &PgPool, table: &str) -> Value {
    let order = if table == "transferexecutionstep" {
        "t.ordinal"
    } else {
        "t.id"
    };
    let columns = db::contract_columns(pool, table).await.join(", ");
    let raw: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT coalesce(json_agg(t ORDER BY {order}), '[]')::text FROM (SELECT {columns} FROM {table}) t"
    )))
    .fetch_one(pool)
    .await
    .unwrap();
    serde_json::from_str(&raw).unwrap()
}

/// 结算前读取步骤表；`interrupt` 为真时在此中断。
pub fn settle_probe(pool: PgPool, steps: Arc<Mutex<Option<Value>>>, interrupt: bool) -> FaultHook {
    Arc::new(move |boundary: &str, _ordinal: i64| {
        if boundary != "settle" {
            return Ok(());
        }
        let rows = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(table_rows(&pool, "transferexecutionstep"))
        });
        *steps.lock().unwrap() = Some(rows);
        if interrupt {
            Err("模拟结算中断".to_owned())
        } else {
            Ok(())
        }
    })
}

/// `_claim`：取得新租约，执行状态不变。
pub async fn claim(pool: &PgPool, task_id: &str, lease: &str) {
    sqlx::query(
        "UPDATE transferpending SET lease_owner = 'worker', lease_token = $1, lease_expires_at = $2, \
         heartbeat_at = $3, attempt_count = attempt_count + 1, updated_at = $4 WHERE task_id = $5",
    )
    .bind(lease)
    .bind(LEASE_EXPIRES)
    .bind(LEASE_NOW)
    .bind(FIXED_LOCAL)
    .bind(task_id)
    .execute(pool)
    .await
    .unwrap();
}

/// 把字符串中的 `<ROOT>` 换回实际根目录。
pub fn denormalize(value: &Value, root: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace("<ROOT>", root)),
        Value::Array(items) => Value::Array(items.iter().map(|v| denormalize(v, root)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), denormalize(v, root)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// 由规范化的种子得到本次根目录下的表行：换回根目录并重算规划输入指纹。
pub fn prepare_seed(seed: &Value, root: &str) -> Value {
    let mut seed = denormalize(seed, root);
    for row in seed["transferpending"].as_array_mut().unwrap() {
        let fingerprint = checkpoint_fingerprint(&row["planning_input"]);
        row["input_fingerprint"] = Value::String(fingerprint);
    }
    let text = seed.to_string();
    for placeholder in ["<sha:", "<masked>", "<attempt>", "<hash>"] {
        assert!(!text.contains(placeholder), "种子仍含占位符 {placeholder}");
    }
    seed
}

/// 按契约场景准备目录树与种子，返回本次根目录下的规划输入、计划与种子表行。
pub async fn prepare_scenario(
    pool: &PgPool,
    scenario: &Value,
    root: &Path,
) -> (Value, Value, Value) {
    let root_text = root.to_str().unwrap();
    reset(pool).await;
    // `snapshot_tree` 只用于导出时冻结计划（计划已在种子里），执行前的目录树总是 `tree`。
    write_tree(root, &scenario["spec"]["tree"]);
    let seeded = prepare_seed(&scenario["seed"], root_text);
    seed(pool, &seeded).await;
    (
        denormalize(&scenario["planning_input"], root_text),
        denormalize(&scenario["checkpoint"], root_text),
        tables(pool).await,
    )
}

/// `_write_tree`：写文件并把修改时间固定为 [`SOURCE_MTIME`]。
pub fn write_tree(root: &Path, files: &Value) {
    for (relative, content) in files.as_object().unwrap() {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content.as_str().unwrap()).unwrap();
        let mtime = UNIX_EPOCH + Duration::from_secs(SOURCE_MTIME);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_accessed(mtime).set_modified(mtime))
            .unwrap();
    }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let is_dir = fs::symlink_metadata(&path).unwrap().is_dir();
        out.push(path.clone());
        if is_dir {
            walk(&path, out);
        }
    }
}

/// `_tree`：按相对路径排序的目录树（文件内容、链接数、同 inode 的首个路径、软链接目标）。
pub fn tree(root: &Path) -> Value {
    let mut paths = Vec::new();
    walk(root, &mut paths);
    let mut entries: Vec<(String, PathBuf)> = paths
        .into_iter()
        .map(|p| {
            (
                p.strip_prefix(root).unwrap().to_str().unwrap().to_owned(),
                p,
            )
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let root_text = root.to_str().unwrap();
    let mut inodes: HashMap<u64, String> = HashMap::new();
    let mut out = Vec::new();
    for (relative, path) in entries {
        let meta = fs::symlink_metadata(&path).unwrap();
        let mut entry = Map::new();
        entry.insert("path".into(), Value::String(relative.clone()));
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path).unwrap();
            entry.insert("kind".into(), "symlink".into());
            entry.insert(
                "target".into(),
                Value::String(target.to_str().unwrap().replace(root_text, "<ROOT>")),
            );
        } else if meta.is_dir() {
            entry.insert("kind".into(), "dir".into());
        } else {
            entry.insert("kind".into(), "file".into());
            entry.insert(
                "content".into(),
                Value::String(fs::read_to_string(&path).unwrap()),
            );
            entry.insert("nlink".into(), Value::from(meta.nlink()));
            if meta.nlink() > 1 {
                let first = inodes.entry(meta.ino()).or_insert_with(|| relative.clone());
                entry.insert("same_inode_as".into(), Value::String(first.clone()));
            }
        }
        out.push(Value::Object(entry));
    }
    Value::Array(out)
}

/// 本测试进程内唯一的临时目录（测试结束时删除）。
pub struct TempRoot(pub PathBuf);

impl TempRoot {
    /// 新建。
    pub fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("mp47-{label}-{}-{nanos:x}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 导出脚本的易变键。
const VOLATILE_KEYS: [&str; 4] = ["modify_time", "modify_time_ns", "change_time_ns", "fileid"];

/// `normalize`：按排序后的键深度优先遍历，规则与导出脚本相同。
pub fn normalize(document: &Value, root: &str) -> Value {
    fn walk(value: &Value, text: &mut dyn FnMut(&str) -> String) -> Value {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let mut out = Map::new();
                for key in keys {
                    let item = &map[key];
                    let volatile = VOLATILE_KEYS.contains(&key.as_str())
                        && !item.is_null()
                        && item.as_f64() != Some(SOURCE_MTIME_SECONDS);
                    let value = if volatile {
                        Value::String("<masked>".into())
                    } else if key == "attempt_token" && !item.is_null() {
                        Value::String("<attempt>".into())
                    } else {
                        walk(item, text)
                    };
                    out.insert(key.clone(), value);
                }
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.iter().map(|v| walk(v, text)).collect()),
            Value::String(s) => Value::String(text(s)),
            other => other.clone(),
        }
    }
    let stage = Regex::new(r"(\.?mp-(?:stage|backup)-)[0-9a-f]{24}").unwrap();
    let hex = Regex::new(r"[0-9a-f]{64}").unwrap();
    let mut mapping: HashMap<String, String> = HashMap::new();
    let mut text = |value: &str| -> String {
        let replaced = value.replace(root, "<ROOT>");
        let replaced = stage
            .replace_all(&replaced, |c: &Captures| format!("{}<hash>", &c[1]))
            .into_owned();
        hex.replace_all(&replaced, |c: &Captures| {
            let next = format!("<sha:{}>", mapping.len());
            mapping.entry(c[0].to_owned()).or_insert(next).clone()
        })
        .into_owned()
    };
    walk(document, &mut text)
}

/// 第一处差异的路径与两侧值（便于定位失败）。
pub fn first_difference(expected: &Value, actual: &Value, path: &str) -> Option<String> {
    match (expected, actual) {
        (Value::Object(a), Value::Object(b)) => {
            let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
            keys.sort();
            keys.dedup();
            keys.into_iter()
                .find_map(|key| match (a.get(key), b.get(key)) {
                    (Some(x), Some(y)) => first_difference(x, y, &format!("{path}.{key}")),
                    (x, y) => Some(format!("{path}.{key}: 期望 {x:?}，实际 {y:?}")),
                })
        }
        (Value::Array(a), Value::Array(b)) => {
            if let Some(found) = a
                .iter()
                .zip(b)
                .enumerate()
                .find_map(|(i, (x, y))| first_difference(x, y, &format!("{path}[{i}]")))
            {
                return Some(found);
            }
            (a.len() != b.len()).then(|| format!("{path}: 长度期望 {}，实际 {}", a.len(), b.len()))
        }
        (x, y) if x == y => None,
        (x, y) => Some(format!("{path}: 期望 {x}，实际 {y}")),
    }
}

/// 断言两侧完全一致，否则报告第一处差异。
pub fn assert_same(label: &str, expected: &Value, actual: &Value) {
    if let Some(diff) = first_difference(expected, actual, label) {
        panic!("{diff}");
    }
}
