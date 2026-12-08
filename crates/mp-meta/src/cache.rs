//! 有界最近最少使用缓存（LRU），避免运行时规则配置造成无界内存增长。
//!
//! 移植自上游 `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later）`src/support/cache.rs`。

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

/// 带容量上限的最近最少使用（LRU）缓存。
pub struct BoundedCache<K, V> {
    capacity: usize,
    entries: HashMap<K, V>,
    usage: VecDeque<K>,
}

impl<K, V> BoundedCache<K, V>
where
    K: Clone + Eq + Hash,
{
    /// 创建指定容量的缓存；容量为 0 时不会保存任何条目。
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            usage: VecDeque::new(),
        }
    }

    /// 读取并克隆命中条目，同时更新其最近使用顺序。
    pub fn get_cloned(&mut self, key: &K) -> Option<V>
    where
        V: Clone,
    {
        let value = self.entries.get(key)?.clone();
        self.touch(key);
        Some(value)
    }

    /// 插入或更新条目，超出容量时淘汰最久未使用的条目。
    pub fn insert(&mut self, key: K, value: V) {
        if self.capacity == 0 {
            return;
        }
        self.touch(&key);
        self.entries.insert(key, value);
        while self.entries.len() > self.capacity {
            if let Some(oldest) = self.usage.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }

    /// 清空全部缓存条目。
    pub fn clear(&mut self) {
        self.entries.clear();
        self.usage.clear();
    }

    /// 返回当前缓存条目数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 返回缓存是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 将键移动到最近使用位置。
    fn touch(&mut self, key: &K) {
        if let Some(index) = self.usage.iter().position(|item| item == key) {
            self.usage.remove(index);
        }
        self.usage.push_back(key.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::BoundedCache;

    #[test]
    fn evicts_least_recently_used_entry() {
        let mut cache = BoundedCache::new(2);
        cache.insert("first", 1);
        cache.insert("second", 2);
        assert_eq!(cache.get_cloned(&"first"), Some(1));

        cache.insert("third", 3);

        assert_eq!(cache.get_cloned(&"second"), None);
        assert_eq!(cache.get_cloned(&"first"), Some(1));
        assert_eq!(cache.get_cloned(&"third"), Some(3));
    }

    #[test]
    fn updates_existing_entry_and_clears() {
        let mut cache = BoundedCache::new(1);
        cache.insert("key", 1);
        cache.insert("key", 2);
        assert_eq!(cache.get_cloned(&"key"), Some(2));
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert!(cache.is_empty());
    }
}
