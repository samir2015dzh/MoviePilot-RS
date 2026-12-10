//! 进程内 TLRU 缓存，对应 Python `MemoryBackend`（`cachetools.TLRUCache`，每个键独立过期时间）。
//!
//! 语义：读取命中时刷新最近使用顺序，过期条目读取时视为未命中并移除；写入前先清理全部过期条目，
//! 容量已满时淘汰最久未使用的条目；TTL ≤ 0 的写入改为删除该键。时钟用 `tokio::time::Instant`，
//! 测试可用 `tokio::time::pause` 推进。

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use indexmap::IndexMap;
use tokio::time::Instant;

/// 每个键独立 TTL 的 LRU 缓存。
#[derive(Debug)]
pub struct TlruCache<V> {
    maxsize: usize,
    entries: Mutex<IndexMap<String, (Instant, V)>>,
}

impl<V: Clone> TlruCache<V> {
    /// 创建容量为 `maxsize` 的缓存；容量为 0 时不缓存任何内容。
    #[must_use]
    pub fn new(maxsize: usize) -> Self {
        Self {
            maxsize,
            entries: Mutex::new(IndexMap::new()),
        }
    }

    /// 读取未过期的值（返回副本，调用方的修改不会影响缓存）。
    pub fn get(&self, key: &str) -> Option<V> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let index = entries.get_index_of(key)?;
        if entries[index].0 <= Instant::now() {
            entries.shift_remove_index(index);
            return None;
        }
        let last = entries.len() - 1;
        entries.move_index(index, last);
        Some(entries[last].1.clone())
    }

    /// 以指定存活时间写入；`ttl` 为零时删除该键。
    pub fn set(&self, key: &str, value: V, ttl: Duration) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if ttl.is_zero() {
            entries.shift_remove(key);
            return;
        }
        if self.maxsize == 0 {
            return;
        }
        let now = Instant::now();
        entries.retain(|_, (expires, _)| *expires > now);
        entries.shift_remove(key);
        while entries.len() >= self.maxsize {
            entries.shift_remove_index(0);
        }
        entries.insert(key.to_owned(), (now + ttl, value));
    }

    /// 清空缓存。
    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// 当前条目数（含尚未清理的过期条目）。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 把秒数（Python 配置中的 `int`）转换为存活时间，负数视为 0。
#[must_use]
pub fn seconds(value: i64) -> Duration {
    Duration::from_secs(u64::try_from(value).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn expires_and_evicts_lru() {
        let cache = TlruCache::new(2);
        cache.set("a", 1, Duration::from_secs(10));
        cache.set("b", 2, Duration::from_secs(100));
        assert_eq!(cache.get("a"), Some(1));
        cache.set("c", 3, Duration::from_secs(100));
        // b 最久未使用，被淘汰
        assert_eq!(cache.get("b"), None);
        assert_eq!(cache.get("a"), Some(1));
        tokio::time::advance(Duration::from_secs(11)).await;
        assert_eq!(cache.get("a"), None);
        assert_eq!(cache.get("c"), Some(3));
        cache.set("c", 4, Duration::ZERO);
        assert_eq!(cache.get("c"), None);
    }
}
