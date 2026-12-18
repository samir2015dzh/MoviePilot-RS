//! 下载器任务锁（Python `app/runtime/locks.py` 的 `KeyedLocks` 与 `downloader_task_locks`）。
//!
//! 固定 256 段，键按 `crc32(key.lower())` 落段；一次持有多个键时按段号升序加锁。可重入：同一异步任务
//! （`tokio::task_local!`，对应 Python 的同一线程）持锁期间再次进入同一段不会卡住自己；新开的任务（`spawn`）
//! 不继承已持有的段，与 Python 另起线程一样会等待。只在本进程内有效。

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use tokio::sync::Mutex;

/// 默认分段数（Python `_DEFAULT_STRIPES`）。
pub const DEFAULT_STRIPES: usize = 256;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

tokio::task_local! {
    /// 当前异步任务已持有的（锁集合编号, 段号）。
    static HELD: Vec<(u64, usize)>;
}

/// 按字符串键互斥的分段锁集合。
#[derive(Debug)]
pub struct KeyedLocks {
    id: u64,
    stripes: Vec<Arc<Mutex<()>>>,
}

impl Default for KeyedLocks {
    fn default() -> Self {
        Self::new(DEFAULT_STRIPES)
    }
}

impl KeyedLocks {
    /// 创建分段锁；`stripes` 为 0 时按 1 段处理（Python 抛 `ValueError("分段数量必须为正数")`）。
    #[must_use]
    pub fn new(stripes: usize) -> Self {
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            stripes: (0..stripes.max(1))
                .map(|_| Arc::new(Mutex::new(())))
                .collect(),
        }
    }

    /// 键对应的段号（不区分大小写）。
    #[must_use]
    pub fn stripe(&self, key: &str) -> usize {
        let crc = crc32fast::hash(key.to_lowercase().as_bytes());
        usize::try_from(crc).unwrap_or(usize::MAX) % self.stripes.len()
    }

    /// 在 `fut` 执行期间持有给定键对应的锁；空键忽略，没有键时不加锁。
    pub async fn hold<I, K, F>(&self, keys: I, fut: F) -> F::Output
    where
        I: IntoIterator<Item = K>,
        K: AsRef<str>,
        F: Future,
    {
        let mut wanted: Vec<usize> = keys
            .into_iter()
            .filter(|k| !k.as_ref().is_empty())
            .map(|k| self.stripe(k.as_ref()))
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        let held = HELD.try_with(Clone::clone).unwrap_or_default();
        let mut guards = Vec::new();
        let mut now_held = held.clone();
        for stripe in wanted {
            if held.contains(&(self.id, stripe)) {
                continue;
            }
            guards.push(Arc::clone(&self.stripes[stripe]).lock_owned().await);
            now_held.push((self.id, stripe));
        }
        let output = HELD.scope(now_held, fut).await;
        drop(guards);
        output
    }
}

/// 进程内的下载器任务变更锁：同一下载任务（按哈希）上“读取状态 → 据此改动任务或记录”的操作都在锁内完成
/// （启停、改标签、改属性、删除、写“已整理”标签，以及后续工单的提交受理与整理删种）。
pub static DOWNLOADER_TASK_LOCKS: LazyLock<KeyedLocks> = LazyLock::new(KeyedLocks::default);

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn stripe_matches_python_crc32() {
        let locks = KeyedLocks::default();
        // zlib.crc32(b"abc") == 891568578；891568578 % 256 == 194
        assert_eq!(locks.stripe("abc"), 194);
        assert_eq!(locks.stripe("ABC"), 194);
    }

    #[tokio::test]
    async fn reentrant_within_task() {
        let locks = KeyedLocks::default();
        let value = locks
            .hold(["a"], async { locks.hold(["A", "b"], async { 7 }).await })
            .await;
        assert_eq!(value, 7);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn excludes_other_tasks() {
        let locks = Arc::new(KeyedLocks::default());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let first = {
            let (locks, order) = (Arc::clone(&locks), Arc::clone(&order));
            tokio::spawn(async move {
                locks
                    .hold(["hash"], async {
                        let _ = tx.send(());
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        order.lock().unwrap().push(1);
                    })
                    .await;
            })
        };
        rx.await.unwrap();
        locks
            .hold(["HASH"], async { order.lock().unwrap().push(2) })
            .await;
        first.await.unwrap();
        assert_eq!(*order.lock().unwrap(), vec![1, 2]);
    }
}
