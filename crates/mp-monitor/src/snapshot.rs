//! 远程目录快照的存取、比对与监控间隔（Python `app/monitor/snapshot.py`）。
//!
//! 快照保存在本地文件缓存 `CACHE_PATH/snapshots/snapshots/{存储}_snapshot`（Python `FileCache` 的
//! `snapshots` 区域），内容是 `json.dumps(…, ensure_ascii=False, indent=2)` 的 UTF-8 文本，Rust 与
//! Python 写出的文件逐字节相同、可以互读。

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use tracing::{debug, error, info};

use crate::pyval;

/// 一份快照：路径到文件信息（通常是含 `size`、`modify_time`、`fileid` 的对象，旧格式可以是裸数字）。
pub type Snapshot = Map<String, Value>;

/// 快照格式版本（Python `SnapshotStore.VERSION`）。
pub const VERSION: i64 = 2;

/// 缓存区域名。
pub const REGION: &str = "snapshots";

/// 快照缓存后端（Python `CacheBackend` 在 `snapshots` 区域上的四个操作）。
pub trait SnapshotCache: Send + Sync {
    /// 读取；不存在时为 `None`。
    fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>>;
    /// 写入（整体替换）。
    fn set(&self, key: &str, value: &[u8]) -> io::Result<()>;
    /// 是否存在。
    fn exists(&self, key: &str) -> io::Result<bool>;
    /// 删除。
    fn delete(&self, key: &str) -> io::Result<()>;
}

/// 本地文件缓存（Python `FileBackend`）：`{base}/{region}/{key}`，写入先落同目录临时文件再原子替换。
#[derive(Debug, Clone)]
pub struct FileSnapshotCache {
    base: PathBuf,
}

impl FileSnapshotCache {
    /// 以 `CACHE_PATH/snapshots` 为根；目录不存在时创建。
    pub fn new(base: impl Into<PathBuf>) -> io::Result<Self> {
        let base = base.into();
        std::fs::create_dir_all(&base)?;
        Ok(Self { base })
    }

    /// 按配置的 `CACHE_PATH` 构造（Python 默认 `CACHE_PATH / "snapshots"`）。
    pub fn from_cache_path(cache_path: &Path) -> io::Result<Self> {
        Self::new(cache_path.join("snapshots"))
    }

    fn path(&self, key: &str) -> PathBuf {
        self.base.join(REGION).join(key)
    }
}

impl SnapshotCache for FileSnapshotCache {
    fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        let path = self.path(key);
        if !path.exists() {
            return Ok(None);
        }
        std::fs::read(path).map(Some)
    }

    fn set(&self, key: &str, value: &[u8]) -> io::Result<()> {
        let path = self.path(key);
        let parent = path
            .parent()
            .map_or_else(|| self.base.clone(), Path::to_path_buf);
        std::fs::create_dir_all(&parent)?;
        let mut attempt = 0_u32;
        loop {
            let temp = parent.join(format!(".tmp{}{attempt}", std::process::id()));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)
            {
                Ok(mut file) => {
                    let written = io::Write::write_all(&mut file, value);
                    drop(file);
                    if let Err(e) = written.and_then(|()| std::fs::rename(&temp, &path)) {
                        let _ = std::fs::remove_file(&temp);
                        return Err(e);
                    }
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 100 => {
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn exists(&self, key: &str) -> io::Result<bool> {
        Ok(self.path(key).exists())
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        let path = self.path(key);
        if path.is_file() {
            std::fs::remove_file(path)
        } else if path.exists() {
            let _ = std::fs::remove_dir_all(path);
            Ok(())
        } else {
            Ok(())
        }
    }
}

/// 进程内快照缓存（测试与契约回放用）。
#[derive(Debug, Default)]
pub struct MemorySnapshotCache {
    entries: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemorySnapshotCache {
    /// 新建空缓存。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 直接写入原始内容（测试预置损坏数据用）。
    pub fn insert_raw(&self, key: &str, value: Vec<u8>) {
        self.lock().insert(key.to_owned(), value);
    }

    /// 原始内容。
    #[must_use]
    pub fn raw(&self, key: &str) -> Option<Vec<u8>> {
        self.lock().get(key).cloned()
    }

    /// 全部键（排序）。
    #[must_use]
    pub fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.lock().keys().cloned().collect();
        keys.sort();
        keys
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<u8>>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl SnapshotCache for MemorySnapshotCache {
    fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        Ok(self.lock().get(key).cloned())
    }

    fn set(&self, key: &str, value: &[u8]) -> io::Result<()> {
        self.lock().insert(key.to_owned(), value.to_vec());
        Ok(())
    }

    fn exists(&self, key: &str) -> io::Result<bool> {
        Ok(self.lock().contains_key(key))
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        self.lock().remove(key);
        Ok(())
    }
}

/// 墙钟（Unix 秒）。
pub type WallClock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// 系统墙钟。
#[must_use]
pub fn system_wall_clock() -> WallClock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    })
}

/// 快照比对结果（只含新增与修改，不处理删除）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Changes {
    /// 新增文件（按路径排序；Python 为集合差的任意顺序）。
    pub added: Vec<String>,
    /// 修改文件（按路径排序）。
    pub modified: Vec<String>,
}

/// 远程目录监控快照的存取与比对（Python `SnapshotStore`）。
pub struct SnapshotStore {
    cache: Arc<dyn SnapshotCache>,
    aliases: RwLock<IndexMap<String, String>>,
    clock: WallClock,
}

impl std::fmt::Debug for SnapshotStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnapshotStore").finish_non_exhaustive()
    }
}

fn cache_key(storage: &str) -> String {
    format!("{storage}_snapshot")
}

impl SnapshotStore {
    /// 用缓存后端与墙钟构造（墙钟只在快照没有任何修改时间时作为游标）。
    #[must_use]
    pub fn new(cache: Arc<dyn SnapshotCache>, clock: WallClock) -> Self {
        Self {
            cache,
            aliases: RwLock::new(IndexMap::new()),
            clock,
        }
    }

    /// 绑定旧单实例账号的稳定缓存归属（实例 ID 到旧类型键）。
    pub fn configure_storage_aliases(&self, aliases: IndexMap<String, String>) {
        *self.aliases.write().unwrap_or_else(PoisonError::into_inner) = aliases;
    }

    fn alias(&self, storage: &str) -> Option<String> {
        self.aliases
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(storage)
            .cloned()
    }

    /// 保存快照；`snapshot_time` 为强制游标（部分路径失败时固定游标不前进）。
    ///
    /// 游标取「上次游标」与「本轮最大修改时间」的较大者；条目缺少修改时间时按 0 计，
    /// 修改时间为 `null` 或不可比较时与 Python 一样保存失败。
    pub fn save(
        &self,
        storage: &str,
        snapshot: &Snapshot,
        file_count: usize,
        last_snapshot_time: Option<&Value>,
        snapshot_time: Option<&Value>,
    ) -> bool {
        match self.try_save(
            storage,
            snapshot,
            file_count,
            last_snapshot_time,
            snapshot_time,
        ) {
            Ok(()) => {
                debug!("快照已保存到缓存: {storage}");
                true
            }
            Err(e) => {
                error!("保存快照失败: {e}");
                false
            }
        }
    }

    fn try_save(
        &self,
        storage: &str,
        snapshot: &Snapshot,
        file_count: usize,
        last_snapshot_time: Option<&Value>,
        snapshot_time: Option<&Value>,
    ) -> Result<(), String> {
        let timestamp = if let Some(pinned) = snapshot_time {
            pinned.clone()
        } else {
            let zero = json!(0);
            let last = last_snapshot_time
                .filter(|v| pyval::truthy(v))
                .unwrap_or(&zero);
            let mut newest: Option<Value> = None;
            for item in snapshot.values() {
                let Value::Object(item) = item else {
                    return Err(format!(
                        "'{}' object has no attribute 'get'",
                        pyval::type_name(item)
                    ));
                };
                let modify_time = pyval::get_or(item, "modify_time", &zero);
                newest = Some(match newest {
                    None => modify_time.clone(),
                    Some(current) => pyval::max2(&current, modify_time)?,
                });
            }
            let cursor = pyval::max2(last, newest.as_ref().unwrap_or(&zero))?;
            if pyval::truthy(&cursor) {
                cursor
            } else {
                json!((self.clock)())
            }
        };
        let mut data = Map::new();
        data.insert("version".into(), json!(VERSION));
        data.insert("timestamp".into(), timestamp);
        data.insert("file_count".into(), json!(file_count));
        data.insert("snapshot".into(), Value::Object(snapshot.clone()));
        let text = pyval::dumps_indent2(&Value::Object(data));
        self.cache
            .set(&cache_key(storage), text.as_bytes())
            .map_err(|e| e.to_string())
    }

    fn read(&self, storage: &str) -> io::Result<Option<Vec<u8>>> {
        self.cache.get(&cache_key(storage))
    }

    /// 加载快照，并区分「不存在」（`(None, true)`）与「读取失败」（`(None, false)`）。
    ///
    /// 读取失败不能当作首次快照处理，否则会静默丢弃已有基线。内容不是对象或 `snapshot` 不是对象时
    /// 视为读取失败。
    #[must_use]
    pub fn load_checked(&self, storage: &str) -> (Option<Map<String, Value>>, bool) {
        match self.try_load(storage) {
            Ok(Some(data)) => (Some(data), true),
            Ok(None) => {
                debug!("快照文件不存在: {storage}");
                (None, true)
            }
            Err(e) => {
                error!("加载快照失败: {e}");
                (None, false)
            }
        }
    }

    fn try_load(&self, storage: &str) -> Result<Option<Map<String, Value>>, String> {
        let mut raw = self.read(storage).map_err(|e| e.to_string())?;
        if raw.as_ref().is_none_or(Vec::is_empty)
            && let Some(alias) = self.alias(storage)
        {
            raw = self.read(&alias).map_err(|e| e.to_string())?;
        }
        let Some(raw) = raw.filter(|r| !r.is_empty()) else {
            return Ok(None);
        };
        let text = std::str::from_utf8(&raw).map_err(|e| e.to_string())?;
        let data: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let Value::Object(data) = data else {
            return Err(format!(
                "'{}' object has no attribute 'get'",
                pyval::type_name(&data)
            ));
        };
        match data.get("snapshot") {
            None | Some(Value::Object(_)) => {}
            Some(other) => {
                return Err(format!("快照内容不是对象: {}", pyval::type_name(other)));
            }
        }
        let count = data
            .get("snapshot")
            .and_then(Value::as_object)
            .map_or(0, Map::len);
        debug!("成功加载快照: {storage}, 包含 {count} 个文件");
        Ok(Some(data))
    }

    /// 加载快照（读取失败与不存在都为 `None`）。
    #[must_use]
    pub fn load(&self, storage: &str) -> Option<Map<String, Value>> {
        self.load_checked(storage).0
    }

    /// 重置快照（同时清理旧类型别名下的历史快照），下次扫描重新建立基准。
    pub fn reset(&self, storage: &str) -> bool {
        let alias = self.alias(storage).unwrap_or_else(|| storage.to_owned());
        let mut references = vec![storage.to_owned()];
        if alias != storage {
            references.push(alias);
        }
        for reference in references {
            let key = cache_key(&reference);
            let result = self.cache.exists(&key).and_then(|exists| {
                if exists {
                    self.cache.delete(&key)
                } else {
                    Ok(())
                }
            });
            if let Err(e) = result {
                error!("重置快照失败: {storage} - {e}");
                return false;
            }
        }
        info!("快照已重置: {storage}");
        true
    }
}

fn entry_field<'a>(info: &'a Value, key: &str, default: &'a Value) -> &'a Value {
    match info {
        Value::Object(map) => pyval::get_or(map, key, default),
        _ => default,
    }
}

/// 比对快照，找出新增与修改的文件（大小变化、双方都有且不同的修改时间或文件标识）。
#[must_use]
pub fn compare(old: &Snapshot, new: &Snapshot) -> Changes {
    let mut changes = Changes::default();
    let zero = json!(0);
    let null = Value::Null;
    for (path, new_info) in new {
        let Some(old_info) = old.get(path) else {
            changes.added.push(path.clone());
            continue;
        };
        let size = |info: &'_ Value| -> Value {
            match info {
                Value::Object(map) => pyval::get_or(map, "size", &zero).clone(),
                other => other.clone(),
            }
        };
        let old_size = size(old_info);
        let new_size = size(new_info);
        let old_time = entry_field(old_info, "modify_time", &zero);
        let new_time = entry_field(new_info, "modify_time", &zero);
        let old_fileid = entry_field(old_info, "fileid", &null);
        let new_fileid = entry_field(new_info, "fileid", &null);
        if !pyval::eq(&old_size, &new_size)
            || (pyval::truthy(old_time)
                && pyval::truthy(new_time)
                && !pyval::eq(old_time, new_time))
            || (pyval::truthy(old_fileid)
                && pyval::truthy(new_fileid)
                && !pyval::eq(old_fileid, new_fileid))
        {
            changes.modified.push(path.clone());
        }
    }
    changes.added.sort();
    changes.modified.sort();
    changes
}

/// 根据文件数量调整轮询间隔（分钟）。
#[must_use]
pub const fn adjust_interval(file_count: usize) -> u64 {
    if file_count < 100 {
        5
    } else if file_count < 500 {
        10
    } else if file_count < 1000 {
        15
    } else {
        30
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(value: Value) -> Snapshot {
        match value {
            Value::Object(map) => map,
            _ => unreachable!(),
        }
    }

    #[test]
    fn compare_rules() {
        let old = snap(
            json!({"/a": {"size": 1, "modify_time": 100}, "/b": 5, "/c": {"size": 1, "fileid": "x"}}),
        );
        let new = snap(
            json!({"/a": {"size": 1, "modify_time": 100.0}, "/b": 6, "/c": {"size": 1, "fileid": "y"}, "/d": {}}),
        );
        let changes = compare(&old, &new);
        assert_eq!(changes.added, vec!["/d"]);
        assert_eq!(changes.modified, vec!["/b", "/c"]);
    }

    #[test]
    fn save_cursor_and_text() {
        let cache = Arc::new(MemorySnapshotCache::new());
        let store = SnapshotStore::new(cache.clone(), Arc::new(|| 5.5));
        let snapshot = snap(json!({"/m/a.mkv": {"size": 1, "modify_time": 50}}));
        assert!(store.save("alist", &snapshot, 1, Some(&json!(100)), None));
        let text = String::from_utf8(cache.raw("alist_snapshot").unwrap()).unwrap();
        assert!(text.starts_with("{\n  \"version\": 2,\n  \"timestamp\": 100,"));
        assert!(store.save("empty", &Snapshot::new(), 0, None, None));
        let (data, ok) = store.load_checked("empty");
        assert!(ok);
        assert_eq!(data.unwrap()["timestamp"], json!(5.5));
        let broken = snap(json!({"/x": {"size": 1, "modify_time": null}}));
        assert!(!store.save("bad", &broken, 1, None, None));
    }
}
