//! 进程内 TLRU 缓存，对应 Python `MemoryBackend`（`cachetools.TLRUCache`，每个键独立过期时间）。
//!
//! 语义：读取命中时刷新最近使用顺序，过期条目读取时视为未命中并移除；写入前先清理全部过期条目，
//! 容量已满时淘汰最久未使用的条目；TTL ≤ 0 的写入改为删除该键。时钟用 `tokio::time::Instant`，
//! 测试可用 `tokio::time::pause` 推进。
//!
//! [`fresh_scope`] / [`is_fresh`] 对应 Python `app.runtime.cache.fresh` / `is_fresh`：强制刷新作用域内，
//! `@cached` 对应的响应缓存（TMDB、豆瓣、Fanart）跳过读取，但照常写入新结果。作用域是任务本地的
//! （`tokio::task_local!`，对应 Python `contextvars`），嵌套时只能打开不能关闭。

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use indexmap::IndexMap;
use tokio::time::Instant;

tokio::task_local! {
    static FRESH: bool;
}

/// 在强制刷新作用域内执行 `future`（Python `async with async_fresh(fresh)`）；外层已强制刷新时保持。
pub async fn fresh_scope<F: Future>(fresh: bool, future: F) -> F::Output {
    FRESH.scope(fresh || is_fresh(), future).await
}

/// 当前任务是否处于强制刷新作用域（Python `is_fresh()`）。
#[must_use]
pub fn is_fresh() -> bool {
    FRESH.try_with(|fresh| *fresh).unwrap_or(false)
}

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

    /// 删除指定键，返回删除前未过期的值。
    pub fn remove(&self, key: &str) -> Option<V> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let (expires, value) = entries.shift_remove(key)?;
        (expires > Instant::now()).then_some(value)
    }

    /// 未过期条目的副本（按最近使用顺序，最旧的在前）及剩余存活时间。
    #[must_use]
    pub fn items(&self) -> Vec<(String, V, Duration)> {
        let now = Instant::now();
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(_, (expires, _))| *expires > now)
            .map(|(key, (expires, value))| (key.clone(), value.clone(), *expires - now))
            .collect()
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

    #[tokio::test]
    async fn fresh_scope_nests_without_closing() {
        assert!(!is_fresh());
        fresh_scope(false, async { assert!(!is_fresh()) }).await;
        fresh_scope(true, async {
            assert!(is_fresh());
            // 内层关闭不了外层已开启的强制刷新
            fresh_scope(false, async { assert!(is_fresh()) }).await;
        })
        .await;
        assert!(!is_fresh());
    }

    #[tokio::test(start_paused = true)]
    async fn remove_and_items() {
        let cache = TlruCache::new(4);
        cache.set("a", 1, Duration::from_secs(10));
        cache.set("b", 2, Duration::from_secs(100));
        tokio::time::advance(Duration::from_secs(20)).await;
        assert_eq!(
            cache.items(),
            vec![("b".to_owned(), 2, Duration::from_secs(80))]
        );
        assert_eq!(cache.remove("a"), None);
        assert_eq!(cache.remove("b"), Some(2));
        assert!(cache.items().is_empty());
    }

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
