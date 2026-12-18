//! 种子文件缓存（Python `FileCache()` 的 `torrents` 区域）与无效地址记忆
//! （`TorrentHelper._invalid_torrents`，`invalid_torrents` 区域、128 项、24 小时）。

use std::collections::VecDeque;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// 种子缓存区域名。
pub const TORRENT_CACHE_REGION: &str = "torrents";
/// 无效地址记忆的容量。
pub const INVALID_TORRENT_MAXSIZE: usize = 128;
/// 无效地址记忆的有效期。
pub const INVALID_TORRENT_TTL: Duration = Duration::from_hours(24);

/// 本地文件缓存（`FileBackend`）：`base/torrents/<key>`，写入经同目录临时文件替换。
#[derive(Debug, Clone)]
pub struct TorrentFileCache {
    base: PathBuf,
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl TorrentFileCache {
    /// 以缓存根目录（Python `TEMP_PATH`）创建。
    #[must_use]
    pub fn new(base: impl Into<PathBuf>) -> Self {
        Self { base: base.into() }
    }

    /// 缓存根目录。
    #[must_use]
    pub fn base(&self) -> &Path {
        &self.base
    }

    /// 键对应的绝对路径。
    #[must_use]
    pub fn path(&self, key: &str) -> PathBuf {
        self.base.join(TORRENT_CACHE_REGION).join(key)
    }

    /// 读取缓存文件；不存在时为 `Ok(None)`。
    pub fn get(&self, key: &str) -> std::io::Result<Option<Vec<u8>>> {
        match std::fs::read(self.path(key)) {
            Ok(content) => Ok(Some(content)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// 写入缓存文件（同目录临时文件后原子替换）。
    pub fn set(&self, key: &str, content: &[u8]) -> std::io::Result<()> {
        let path = self.path(key);
        let parent = path.parent().unwrap_or(&self.base);
        std::fs::create_dir_all(parent)?;
        let temp = parent.join(format!(
            ".tmp-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| {
            let mut file = std::fs::File::create(&temp)?;
            file.write_all(content)?;
            file.sync_all()?;
            std::fs::rename(&temp, &path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }

    /// 删除缓存文件（不存在时不操作）。
    pub fn delete(&self, key: &str) -> std::io::Result<()> {
        let path = self.path(key);
        if path.is_file() {
            std::fs::remove_file(path)?;
        } else if path.exists() {
            std::fs::remove_dir_all(path)?;
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
struct InvalidInner {
    entries: VecDeque<(String, Instant)>,
}

/// 无效种子地址记忆：进程内共享，满时淘汰最早加入的地址，过期后自动失效。
#[derive(Debug, Clone)]
pub struct InvalidTorrentCache {
    inner: Arc<Mutex<InvalidInner>>,
    ttl: Duration,
    maxsize: usize,
}

impl Default for InvalidTorrentCache {
    fn default() -> Self {
        Self::with_limits(INVALID_TORRENT_MAXSIZE, INVALID_TORRENT_TTL)
    }
}

impl InvalidTorrentCache {
    /// 指定容量与有效期创建（测试用）。
    #[must_use]
    pub fn with_limits(maxsize: usize, ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(InvalidInner::default())),
            ttl,
            maxsize,
        }
    }

    fn purge(&self, inner: &mut InvalidInner) {
        let now = Instant::now();
        inner
            .entries
            .retain(|(_, at)| now.duration_since(*at) < self.ttl);
    }

    /// `is_invalid`：空地址视为无效。
    #[must_use]
    pub fn is_invalid(&self, url: Option<&str>) -> bool {
        let Some(url) = url.filter(|u| !u.is_empty()) else {
            return true;
        };
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        self.purge(&mut inner);
        inner.entries.iter().any(|(u, _)| u == url)
    }

    /// `add_invalid`：已记录的地址不刷新有效期。
    pub fn add_invalid(&self, url: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        self.purge(&mut inner);
        if inner.entries.iter().any(|(u, _)| u == url) {
            return;
        }
        while inner.entries.len() >= self.maxsize.max(1) {
            inner.entries.pop_front();
        }
        inner.entries.push_back((url.to_owned(), Instant::now()));
    }

    /// `async_remove_invalid`：人工确认后清除该地址的无效标记。
    pub fn remove_invalid(&self, url: Option<&str>) {
        let Some(url) = url.filter(|u| !u.is_empty()) else {
            return;
        };
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.entries.retain(|(u, _)| u != url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_cache_bounds() {
        let cache = InvalidTorrentCache::with_limits(2, Duration::from_mins(1));
        assert!(cache.is_invalid(None));
        cache.add_invalid("a");
        cache.add_invalid("b");
        cache.add_invalid("c");
        assert!(!cache.is_invalid(Some("a")));
        assert!(cache.is_invalid(Some("b")) && cache.is_invalid(Some("c")));
        cache.remove_invalid(Some("b"));
        assert!(!cache.is_invalid(Some("b")));
    }

    #[test]
    fn file_cache_round_trip() {
        let dir = std::env::temp_dir().join(format!("mp-torrent-cache-{}", std::process::id()));
        let cache = TorrentFileCache::new(&dir);
        assert_eq!(cache.get("x.torrent").unwrap(), None);
        cache.set("x.torrent", b"abc").unwrap();
        assert_eq!(
            cache.get("x.torrent").unwrap().as_deref(),
            Some(&b"abc"[..])
        );
        cache.delete("x.torrent").unwrap();
        assert_eq!(cache.get("x.torrent").unwrap(), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
