//! 微信 `ClawBot` 登录状态的文件存储（Python `FileCache()`：`<配置目录>/temp/DEFAULT/<键>`）。
//!
//! 状态里有机器人令牌：文件只允许属主读写，经同目录临时文件改名写入，日志不含内容。

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mp_notify::clawbot::bot::StateStore;

/// 区域目录名（`DEFAULT_CACHE_REGION`）。
const REGION: &str = "DEFAULT";

/// 文件状态存储。
#[derive(Debug, Clone)]
pub struct FileStateStore {
    dir: PathBuf,
}

impl FileStateStore {
    /// `temp` 为配置目录下的临时目录（Python `settings.TEMP_PATH`）。
    #[must_use]
    pub fn new(temp: &Path) -> Self {
        Self {
            dir: temp.join(REGION),
        }
    }

    /// 键由客户端生成，只含字母、数字与下划线；其他写法一律拒绝，不能越出目录。
    fn path(&self, key: &str) -> Option<PathBuf> {
        let valid = !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        valid.then(|| self.dir.join(key))
    }

    fn write(&self, path: &Path, value: &[u8]) -> std::io::Result<()> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(&self.dir)?;
        let temp = self.dir.join(format!(
            ".clawbot.{}.{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let result = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .and_then(|mut file| {
                file.write_all(value)?;
                file.sync_all()
            })
            .and_then(|()| std::fs::rename(&temp, path));
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
}

impl StateStore for FileStateStore {
    fn get(&self, key: &str) -> Option<Vec<u8>> {
        match std::fs::read(self.path(key)?) {
            Ok(content) => Some(content),
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::error!("读取微信 ClawBot 登录状态失败：{error}");
                }
                None
            }
        }
    }

    fn set(&self, key: &str, value: &[u8]) {
        let Some(path) = self.path(key) else { return };
        if let Err(error) = self.write(&path, value) {
            tracing::error!("保存微信 ClawBot 登录状态失败：{error}");
        }
    }

    fn delete(&self, key: &str) {
        let Some(path) = self.path(key) else { return };
        if let Err(error) = std::fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::error!("删除微信 ClawBot 登录状态失败：{error}");
        }
    }

    fn exists(&self, key: &str) -> bool {
        self.path(key).is_some_and(|path| path.exists())
    }
}
