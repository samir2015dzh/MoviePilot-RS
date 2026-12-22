//! 进度快照（Python `app/runtime/progress.py` 的 `ProgressHelper`/`AsyncProgressHelper`）。
//!
//! 按业务键保存 `{"enable", "value", "text", "data"}` 形状的快照，供调度任务与前端进度查询共享。
//! 存储与 Python 版内存后端相同：区域 `progress`，最多 1024 个键（满时淘汰最久未用），24 小时过期。
//!
//! 与 Python 版的差异：同步与异步入口合一（Rust 版的存储操作不阻塞）；不支持 Redis 后端。

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde_json::{Map, Value, json};

/// 进度区域的容量（Python `TTLCache(maxsize=1024)`）。
pub const PROGRESS_MAXSIZE: usize = 1024;
/// 进度快照的存活时间（Python `ttl=24 * 60 * 60`）。
pub const PROGRESS_TTL: Duration = Duration::from_hours(24);

#[derive(Debug, Default)]
struct Entries {
    map: IndexMap<String, (Instant, Map<String, Value>)>,
}

/// 进度存储，克隆后共享同一份数据。
#[derive(Debug, Clone, Default)]
pub struct ProgressStore {
    inner: Arc<Mutex<Entries>>,
}

impl ProgressStore {
    /// 新建空存储。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with<R>(
        &self,
        f: impl FnOnce(&mut IndexMap<String, (Instant, Map<String, Value>)>) -> R,
    ) -> R {
        let mut entries = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        entries.map.retain(|_, (expires, _)| *expires > now);
        f(&mut entries.map)
    }

    fn read(&self, key: &str) -> Option<Map<String, Value>> {
        self.with(|map| {
            let index = map.get_index_of(key)?;
            let last = map.len() - 1;
            map.move_index(index, last);
            map.get(key).map(|(_, value)| value.clone())
        })
    }

    fn write(&self, key: &str, value: Map<String, Value>) {
        self.with(|map| {
            map.shift_remove(key);
            while map.len() >= PROGRESS_MAXSIZE {
                map.shift_remove_index(0);
            }
            map.insert(key.to_owned(), (Instant::now() + PROGRESS_TTL, value));
        });
    }

    /// 绑定一个业务键。
    #[must_use]
    pub fn helper(&self, key: impl Into<String>) -> ProgressHelper {
        ProgressHelper {
            store: self.clone(),
            key: key.into(),
        }
    }
}

/// 一个业务键上的进度操作。
#[derive(Debug, Clone)]
pub struct ProgressHelper {
    store: ProgressStore,
    key: String,
}

/// 限制到 0 至 100；越界时写入整数界限，与 Python 的 `max(min(float(value), 100), 0)` 相同。
fn clamp(value: f64) -> Value {
    if value > 100.0 {
        json!(100)
    } else if value < 0.0 {
        json!(0)
    } else {
        json!(value)
    }
}

fn merge_data(current: &mut Map<String, Value>, data: &Map<String, Value>) {
    let slot = current
        .entry("data")
        .or_insert_with(|| Value::Object(Map::new()));
    if !slot.is_object() || slot.as_object().is_some_and(Map::is_empty) {
        *slot = Value::Object(Map::new());
    }
    if let Some(target) = slot.as_object_mut() {
        for (key, value) in data {
            target.insert(key.clone(), value.clone());
        }
    }
}

impl ProgressHelper {
    /// 清空上一轮并启用进度显示。
    pub fn start(&self) {
        let mut snapshot = Map::new();
        snapshot.insert("enable".into(), Value::Bool(true));
        snapshot.insert("value".into(), json!(0));
        snapshot.insert("text".into(), Value::String("请稍候...".into()));
        snapshot.insert("data".into(), Value::Object(Map::new()));
        self.store.write(&self.key, snapshot);
    }

    /// 更新已启用的快照；未开始或已结束时不修改。
    pub fn update(
        &self,
        value: Option<f64>,
        text: Option<&str>,
        data: Option<&Map<String, Value>>,
    ) {
        let Some(mut current) = self.store.read(&self.key) else {
            return;
        };
        if !current.get("enable").is_some_and(truthy) {
            return;
        }
        if let Some(value) = value {
            current.insert("value".into(), clamp(value));
        }
        if let Some(text) = text {
            current.insert("text".into(), Value::String(text.to_owned()));
        }
        if let Some(data) = data {
            merge_data(&mut current, data);
        }
        self.store.write(&self.key, current);
    }

    /// 关闭进度显示并写入终态；没有快照时仍落地终态（Python `AsyncProgressHelper.end`）。
    pub fn end(&self, text: &str, data: Option<&Map<String, Value>>, value: Option<f64>) {
        let mut current = self.store.read(&self.key).unwrap_or_else(|| {
            let mut snapshot = Map::new();
            snapshot.insert("enable".into(), Value::Bool(false));
            snapshot.insert("value".into(), json!(0));
            snapshot.insert("text".into(), Value::String(String::new()));
            snapshot.insert("data".into(), Value::Object(Map::new()));
            snapshot
        });
        if let Some(data) = data {
            merge_data(&mut current, data);
        }
        current.insert("enable".into(), Value::Bool(false));
        if let Some(value) = value {
            current.insert("value".into(), clamp(value));
        }
        current.insert("text".into(), Value::String(text.to_owned()));
        self.store.write(&self.key, current);
    }

    /// 当前快照的副本。
    #[must_use]
    pub fn get(&self) -> Option<Map<String, Value>> {
        self.store.read(&self.key).filter(|m| !m.is_empty())
    }
}

/// Python 真值判断（用于读取进度快照中的 `enable` 等字段）。
#[must_use]
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_update_end() {
        let store = ProgressStore::new();
        let progress = store.helper("scheduler:a");
        progress.update(Some(10.0), None, None);
        assert!(progress.get().is_none());
        progress.start();
        let mut data = Map::new();
        data.insert("id".into(), json!("a"));
        progress.update(Some(150.0), Some("运行"), Some(&data));
        let snapshot = progress.get().unwrap();
        assert_eq!(snapshot["value"], json!(100));
        assert_eq!(snapshot["data"]["id"], json!("a"));
        progress.end("完成", None, Some(100.0));
        let snapshot = progress.get().unwrap();
        assert_eq!(snapshot["enable"], json!(false));
        assert_eq!(snapshot["text"], json!("完成"));
        progress.update(Some(1.0), None, None);
        assert_eq!(progress.get().unwrap()["value"], json!(100.0));
    }

    #[test]
    fn evicts_least_recently_used() {
        let store = ProgressStore::new();
        for i in 0..=PROGRESS_MAXSIZE {
            store.helper(format!("k{i}")).start();
        }
        assert!(store.helper("k0").get().is_none());
        assert!(store.helper(format!("k{PROGRESS_MAXSIZE}")).get().is_some());
    }
}
