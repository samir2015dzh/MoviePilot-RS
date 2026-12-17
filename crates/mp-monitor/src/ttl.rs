//! 目录事件去重缓存（Python `TTLCache(region="monitor", maxsize=1024, ttl=10)`，底层 `cachetools.TLRUCache`）。
//!
//! 条目在写入 `ttl` 秒后过期（到期时刻当场即视为过期）；容量满时先清理过期条目，再淘汰最久未使用的条目。
//! 读取命中会刷新使用顺序。

use std::sync::Arc;

use indexmap::IndexMap;

/// 单调时钟（秒）。
pub type MonotonicClock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// 系统单调时钟。
#[must_use]
pub fn system_monotonic_clock() -> MonotonicClock {
    let origin = std::time::Instant::now();
    Arc::new(move || origin.elapsed().as_secs_f64())
}

/// 带过期时间与 LRU 淘汰的键集合。
pub struct TtlCache {
    ttl: f64,
    maxsize: usize,
    clock: MonotonicClock,
    /// 键到过期时刻；顺序为最近使用顺序（末尾最新）。
    entries: IndexMap<String, f64>,
}

impl std::fmt::Debug for TtlCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TtlCache")
            .field("ttl", &self.ttl)
            .field("maxsize", &self.maxsize)
            .field("len", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl TtlCache {
    /// 新建。
    #[must_use]
    pub fn new(maxsize: usize, ttl: f64, clock: MonotonicClock) -> Self {
        Self {
            ttl,
            maxsize,
            clock,
            entries: IndexMap::new(),
        }
    }

    fn expire(&mut self, now: f64) {
        self.entries.retain(|_, expires| now < *expires);
    }

    /// 是否命中（未过期）；命中时刷新使用顺序。
    pub fn contains(&mut self, key: &str) -> bool {
        let now = (self.clock)();
        self.expire(now);
        if let Some(index) = self.entries.get_index_of(key) {
            let last = self.entries.len() - 1;
            self.entries.move_index(index, last);
            true
        } else {
            false
        }
    }

    /// 写入（覆盖时重新计时）。
    pub fn insert(&mut self, key: &str) {
        let now = (self.clock)();
        self.expire(now);
        self.entries.shift_remove(key);
        while self.entries.len() >= self.maxsize && !self.entries.is_empty() {
            self.entries.shift_remove_index(0);
        }
        self.entries.insert(key.to_owned(), now + self.ttl);
    }

    /// 删除。
    pub fn remove(&mut self, key: &str) {
        self.entries.shift_remove(key);
    }

    /// 清空。
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn expiry_and_lru() {
        let now = Arc::new(Mutex::new(0.0_f64));
        let clock_now = now.clone();
        let mut cache = TtlCache::new(2, 10.0, Arc::new(move || *clock_now.lock().unwrap()));
        cache.insert("a");
        *now.lock().unwrap() = 9.9;
        assert!(cache.contains("a"));
        *now.lock().unwrap() = 10.0;
        assert!(!cache.contains("a"));
        cache.insert("a");
        cache.insert("b");
        assert!(cache.contains("a"));
        cache.insert("c");
        assert!(cache.contains("a"));
        assert!(!cache.contains("b"));
    }
}
