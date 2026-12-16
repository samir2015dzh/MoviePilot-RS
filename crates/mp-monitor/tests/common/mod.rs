//! 契约回放公共设施：契约读取、数值宽松的 JSON 比对、`<root>` 路径替换、固定时钟与各端口的替身。
//!
//! 替身与导出脚本中的 Python 替身一一对应：`_Fsproxy`（[`FakeFiles`]）、`_History`（[`FakeHistory`]）、
//! `TransferChain`（[`FakeIntake`]）与系统配置（[`SharedConfig`]）。

#![allow(dead_code, clippy::float_cmp)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use mp_monitor::config::MonitorConfigSource;
use mp_monitor::dispatcher::{
    BoxFuture, FileStat, FileVersion, HistoryGate, MonitorFiles, ProbeError, TransferIntake,
    TransferSubmission,
};
use mp_monitor::settings::MonitorSettings;
use mp_storage::FileItem;
use serde_json::{Map, Value, json};

/// 导出脚本里临时根目录的占位符。
pub const ROOT_MARK: &str = "<root>";

/// 读取 `contracts/monitor/<name>`。
pub fn load_contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/monitor")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("读取 {} 失败：{e}", path.display()));
    serde_json::from_str(&text).expect("契约 JSON")
}

/// JSON 相等；数值按值比较（Python 的 `100` 与 pydantic 转换后的 `100.0` 相等）。
pub fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(x), Some(y)) => x == y,
            _ => x == y,
        },
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| json_equal(a, b))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| json_equal(v, w)))
        }
        _ => a == b,
    }
}

/// 比对并在失败时给出场景、步骤与字段。
#[track_caller]
pub fn assert_json(context: &str, actual: &Value, expected: &Value) {
    assert!(
        json_equal(actual, expected),
        "{context} 不一致：\n  期望 {expected}\n  实际 {actual}"
    );
}

/// 把值里的 `<root>` 换成实际目录。
pub fn sub_root(value: &Value, root: &str) -> Value {
    match value {
        Value::String(s) => Value::String(s.replace(ROOT_MARK, root)),
        Value::Array(items) => Value::Array(items.iter().map(|v| sub_root(v, root)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.replace(ROOT_MARK, root), sub_root(v, root)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// 把文本里的实际目录换回 `<root>`。
pub fn rel(text: &str, root: Option<&str>) -> String {
    match root {
        Some(root) => text.replace(root, ROOT_MARK),
        None => text.to_owned(),
    }
}

/// 可写的固定时钟。
#[derive(Debug, Clone)]
pub struct Clock(Arc<Mutex<f64>>);

impl Clock {
    /// 从 `start` 开始。
    pub fn new(start: f64) -> Self {
        Self(Arc::new(Mutex::new(start)))
    }

    /// 当前值。
    pub fn now(&self) -> f64 {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 设置。
    pub fn set(&self, value: f64) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = value;
    }

    /// 前进。
    pub fn advance(&self, seconds: f64) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) += seconds;
    }

    /// 作为时钟函数。
    pub fn func(&self) -> Arc<dyn Fn() -> f64 + Send + Sync> {
        let inner = self.clone();
        Arc::new(move || inner.now())
    }
}

/// 临时目录（结束时删除）。
#[derive(Debug)]
pub struct Sandbox(pub PathBuf);

impl Sandbox {
    /// 新建一个空目录（已解析符号链接，与 Python `os.path.realpath` 一致）。
    pub fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("mp-monitor-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(std::fs::canonicalize(&path).unwrap())
    }

    /// 根目录文本。
    pub fn root(&self) -> String {
        self.0.to_str().unwrap().to_owned()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}

/// 由 `units.json` 的 `settings_defaults` 加上覆盖值（Python `get_runtime_setting` 的运行时值）构造配置。
pub fn monitor_settings(overrides: &Value) -> MonitorSettings {
    let units = load_contract("units.json");
    let mut values = units["settings_defaults"].as_object().unwrap().clone();
    if let Some(map) = overrides.as_object() {
        for (k, v) in map {
            values.insert(k.clone(), v.clone());
        }
    }
    MonitorSettings {
        media_extensions: strings(&values["RMT_MEDIAEXT"]),
        subtitle_extensions: strings(&values["RMT_SUBEXT"]),
        audio_extensions: strings(&values["RMT_AUDIOEXT"]),
        download_tmpext: strings(&values["DOWNLOAD_TMPEXT"]),
        network_fast_mode: values["MONITOR_NETWORK_FAST_MODE"].as_bool().unwrap(),
        poll_delay_network: values["MONITOR_POLL_DELAY_NETWORK"].as_i64().unwrap(),
        rescan_delays: values["MONITOR_RESCAN_DELAYS"].as_str().unwrap().to_owned(),
        cache_path: std::env::temp_dir(),
    }
}

/// 可在场景之间替换的运行配置。
#[derive(Clone)]
pub struct SharedSettings(Arc<Mutex<MonitorSettings>>);

impl SharedSettings {
    /// 以默认值加覆盖值新建。
    pub fn new(overrides: &Value) -> Self {
        Self(Arc::new(Mutex::new(monitor_settings(overrides))))
    }

    /// 重新设置为默认值加覆盖值。
    pub fn reset(&self, overrides: &Value) {
        *self.0.lock().unwrap() = monitor_settings(overrides);
    }

    /// 在当前值上叠加 Python 运行时配置的覆盖值。
    pub fn update(&self, overrides: &Map<String, Value>) {
        let mut settings = self.0.lock().unwrap();
        for (key, value) in overrides {
            match key.as_str() {
                "DOWNLOAD_TMPEXT" => settings.download_tmpext = strings(value),
                "RMT_MEDIAEXT" => settings.media_extensions = strings(value),
                "RMT_SUBEXT" => settings.subtitle_extensions = strings(value),
                "RMT_AUDIOEXT" => settings.audio_extensions = strings(value),
                "MONITOR_RESCAN_DELAYS" => {
                    value
                        .as_str()
                        .unwrap()
                        .clone_into(&mut settings.rescan_delays);
                }
                "MONITOR_NETWORK_FAST_MODE" => {
                    settings.network_fast_mode = value.as_bool().unwrap();
                }
                "MONITOR_POLL_DELAY_NETWORK" => {
                    settings.poll_delay_network = value.as_i64().unwrap();
                }
                other => panic!("未知配置 {other}"),
            }
        }
    }

    /// 配置来源。
    pub fn provider(&self) -> mp_monitor::SettingsProvider {
        let inner = self.0.clone();
        Arc::new(move || inner.lock().unwrap().clone())
    }
}

/// 可替换的系统配置（`Directories`/`Storages`）。
#[derive(Debug, Default)]
pub struct SharedConfig {
    /// 目录配置。
    pub directories: Mutex<Value>,
    /// 存储配置。
    pub storages: Mutex<Value>,
}

impl SharedConfig {
    /// 设置两项配置。
    pub fn set(&self, directories: Value, storages: Value) {
        *self.directories.lock().unwrap() = directories;
        *self.storages.lock().unwrap() = storages;
    }
}

impl MonitorConfigSource for SharedConfig {
    fn directories(&self) -> Value {
        self.directories.lock().unwrap().clone()
    }

    fn storages(&self) -> Value {
        self.storages.lock().unwrap().clone()
    }
}

/// `fsproxy` 替身：stat、蓝光临时文件检查与目录规模统计按表应答，并记录调用。
#[derive(Debug)]
pub struct FakeFiles {
    /// 路径（`<root>` 形式）→ `{"size", "mtime", "is_dir"}` 或 `"error"`；缺失为文件不存在。
    pub stat_table: Mutex<Map<String, Value>>,
    /// 目录 → `true`/`false`/`"error"`。
    pub suffix_table: Mutex<Map<String, Value>>,
    /// 统计结果或 `"error"`。
    pub counts: Mutex<Value>,
    /// 调用记录。
    pub calls: Mutex<Vec<Value>>,
    /// 临时根目录（记录与查表时换回 `<root>`）。
    pub root: Mutex<Option<String>>,
    /// 为真时 stat 读取真实文件系统（监控门面回放用）。
    pub real_stat: bool,
}

impl FakeFiles {
    /// 新建。
    pub fn new(real_stat: bool) -> Self {
        Self {
            stat_table: Mutex::new(Map::new()),
            suffix_table: Mutex::new(Map::new()),
            counts: Mutex::new(json!({"file_count": 0, "dir_count": 0})),
            calls: Mutex::new(Vec::new()),
            root: Mutex::new(None),
            real_stat,
        }
    }

    fn key(&self, path: &Path) -> String {
        rel(path.to_str().unwrap(), self.root.lock().unwrap().as_deref())
    }

    /// 取出并清空调用记录。
    pub fn take_calls(&self) -> Vec<Value> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl MonitorFiles for FakeFiles {
    fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<FileStat, ProbeError>> {
        Box::pin(async move {
            if self.real_stat {
                return match std::fs::metadata(path) {
                    Ok(meta) => Ok(FileStat {
                        size: meta.len(),
                        mtime: 0.0,
                        is_dir: meta.is_dir(),
                    }),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        Err(ProbeError::NotFound(e.to_string()))
                    }
                    Err(e) => Err(ProbeError::Other(e.to_string())),
                };
            }
            let key = self.key(path);
            self.calls.lock().unwrap().push(json!(["stat", key]));
            match self.stat_table.lock().unwrap().get(&key) {
                None => Err(ProbeError::NotFound(format!("文件不存在: {key}"))),
                Some(Value::String(s)) if s == "error" => {
                    Err(ProbeError::Other("挂载读取超时".to_owned()))
                }
                Some(value) => Ok(FileStat {
                    size: value["size"].as_u64().unwrap(),
                    mtime: value["mtime"].as_f64().unwrap(),
                    is_dir: value
                        .get("is_dir")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                }),
            }
        })
    }

    fn has_file_suffix<'a>(
        &'a self,
        directory: &'a Path,
        extensions: &'a [String],
    ) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            let key = self.key(directory);
            self.calls
                .lock()
                .unwrap()
                .push(json!(["has_file_suffix", key, extensions]));
            match self.suffix_table.lock().unwrap().get(&key) {
                Some(Value::String(s)) if s == "error" => Err("挂载读取超时".to_owned()),
                Some(Value::Bool(b)) => Ok(*b),
                _ => Ok(false),
            }
        })
    }

    fn count_entries<'a>(
        &'a self,
        directory: &'a Path,
        max_check: i64,
    ) -> BoxFuture<'a, Result<(i64, i64), String>> {
        Box::pin(async move {
            let key = self.key(directory);
            self.calls
                .lock()
                .unwrap()
                .push(json!(["count_entries", key, max_check]));
            let counts = self.counts.lock().unwrap().clone();
            if counts == json!("error") {
                return Err("统计超时".to_owned());
            }
            Ok((
                counts["file_count"].as_i64().unwrap(),
                counts["dir_count"].as_i64().unwrap(),
            ))
        })
    }
}

/// 整理历史查重闸替身：按队列应答（默认放行），记录调用。
#[derive(Debug, Default)]
pub struct FakeHistory {
    /// 应答队列（`true`/`false`/`null`）。
    pub queue: Mutex<Vec<Value>>,
    /// 调用记录：[存储, 源路径, 大小, 修改时间, 文件标识]。
    pub calls: Mutex<Vec<Value>>,
    /// 临时根目录。
    pub root: Mutex<Option<String>>,
}

impl FakeHistory {
    /// 取出并清空调用记录。
    pub fn take_calls(&self) -> Vec<Value> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl HistoryGate for FakeHistory {
    fn should_skip<'a>(
        &'a self,
        storage: &'a str,
        src_path: &'a str,
        version: &'a FileVersion,
    ) -> BoxFuture<'a, Option<bool>> {
        Box::pin(async move {
            let root = self.root.lock().unwrap().clone();
            self.calls.lock().unwrap().push(json!([
                storage,
                rel(src_path, root.as_deref()),
                version.size,
                version.modify_time,
                version.fileid
            ]));
            let mut queue = self.queue.lock().unwrap();
            if queue.is_empty() {
                return Some(false);
            }
            queue.remove(0).as_bool()
        })
    }
}

/// `TransferChain.do_transfer` 替身：记录文件项与媒体类型，按队列返回错误。
#[derive(Debug, Default)]
pub struct FakeIntake {
    /// 结果队列（`"ok"` 或异常文本）。
    pub queue: Mutex<Vec<String>>,
    /// 调用记录：`{"fileitem", "mtype"}`。
    pub calls: Mutex<Vec<Value>>,
    /// 临时根目录。
    pub root: Mutex<Option<String>>,
}

impl FakeIntake {
    /// 取出并清空调用记录。
    pub fn take_calls(&self) -> Vec<Value> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

fn os_text(value: Option<&std::ffi::OsString>) -> Value {
    value.map_or(Value::Null, |v| {
        Value::String(v.to_str().unwrap().to_owned())
    })
}

/// 与 Python `_plain_fileitem` 相同的字段。
pub fn plain_fileitem(item: &FileItem, root: Option<&str>) -> Value {
    let path = os_text(item.path.as_ref());
    json!({
        "storage": item.storage,
        "path": path.as_str().map(|p| rel(p, root)),
        "type": item.kind,
        "name": os_text(item.name.as_ref()),
        "basename": os_text(item.basename.as_ref()),
        "extension": os_text(item.extension.as_ref()),
        "size": item.size,
        "modify_time": item.modify_time,
        "fileid": item.fileid,
    })
}

impl TransferIntake for FakeIntake {
    fn submit(&self, submission: TransferSubmission) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let root = self.root.lock().unwrap().clone();
            self.calls.lock().unwrap().push(json!({
                "fileitem": plain_fileitem(&submission.fileitem, root.as_deref()),
                "mtype": submission.mtype.map(|m| m.as_str().to_owned()),
            }));
            let mut queue = self.queue.lock().unwrap();
            let outcome = if queue.is_empty() {
                "ok".to_owned()
            } else {
                queue.remove(0)
            };
            if outcome == "ok" {
                Ok(())
            } else {
                Err(outcome)
            }
        })
    }
}

/// 待重试队列（与 Python `_pending` 相同的列）。
pub fn pending_rows(dispatcher: &mp_monitor::TransferDispatcher, root: Option<&str>) -> Vec<Value> {
    dispatcher
        .pending()
        .into_iter()
        .map(|(key, item)| {
            json!([
                rel(&key, root),
                item.storage,
                rel(item.event_path.to_str().unwrap(), root),
                item.version.size,
                item.version.modify_time,
                item.version.fileid,
                item.attempts
            ])
        })
        .collect()
}

/// 字符串到 `Option<String>`。
pub fn opt_str(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// 记录回调的公共表。
pub type Calls = Arc<Mutex<Vec<Value>>>;

/// 新的空记录表。
pub fn calls() -> Calls {
    Arc::new(Mutex::new(Vec::new()))
}

/// 取出并清空。
pub fn take(calls: &Calls) -> Vec<Value> {
    std::mem::take(&mut *calls.lock().unwrap())
}
