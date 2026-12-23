//! 图片磁盘缓存（`CACHE_PATH/images`）。
//!
//! 文件名只由图片地址的 SHA-256 决定。目录与文件都以不跟随符号链接的方式打开，写入先落临时文件再原子替换，读到的
//! 要么是完整的旧内容，要么是完整的新内容。
//!
//! 全部方法都会阻塞，异步代码应在阻塞线程中调用。

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, openat, renameat, statat, unlinkat};
use rustix::io::Errno;
use sha2::{Digest, Sha256};

use crate::transport::MAX_IMAGE_BYTES;

/// 清理时最多下探的目录层数。
const MAX_DEPTH: usize = 16;

/// 图片缓存目录。
#[derive(Debug, Clone)]
pub struct ImageCache {
    dir: PathBuf,
}

/// 图片地址对应的缓存文件名。
#[must_use]
pub fn cache_name(url: &str) -> String {
    format!("proxy_{}", hex::encode(Sha256::digest(url.as_bytes())))
}

fn open_dir(parent: impl AsFd, path: &Path) -> Result<OwnedFd, Errno> {
    openat(
        parent,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

impl ImageCache {
    /// `cache_path` 为 `CACHE_PATH`。
    #[must_use]
    pub fn new(cache_path: &Path) -> Self {
        Self {
            dir: cache_path.join("images"),
        }
    }

    /// 读取缓存；没有、读取失败、不是普通文件或过大时都为 `None`。
    #[must_use]
    pub fn read(&self, url: &str) -> Option<Vec<u8>> {
        let dir = open_dir(CWD, &self.dir).ok()?;
        // 非阻塞：遇到管道时立即返回，再由类型检查拒绝。
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = File::from(openat(&dir, cache_name(url), flags, Mode::empty()).ok()?);
        let metadata = file.metadata().ok()?;
        let limit = MAX_IMAGE_BYTES as u64;
        if !metadata.is_file() || metadata.len() > limit {
            return None;
        }
        let mut content = Vec::new();
        file.take(limit).read_to_end(&mut content).ok()?;
        (!content.is_empty()).then_some(content)
    }

    /// 写入缓存，替换已有内容。
    ///
    /// # Errors
    ///
    /// 目录是符号链接、无法创建，或写入失败。
    pub fn write(&self, url: &str, content: &[u8]) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let dir = open_dir(CWD, &self.dir)?;
        let mut suffix = [0_u8; 8];
        getrandom::fill(&mut suffix).map_err(|_| io::Error::other("系统随机源不可用"))?;
        let temporary = format!(".{}.tmp", hex::encode(suffix));
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mode = Mode::from_raw_mode(0o644);
        let mut file = File::from(openat(&dir, &temporary, flags, mode)?);
        let written = file.write_all(content).and_then(|()| {
            // 目标是符号链接时替换的是链接本身。
            renameat(&dir, &temporary, &dir, cache_name(url)).map_err(io::Error::from)
        });
        if written.is_err() {
            let _ = unlinkat(&dir, &temporary, AtFlags::empty());
        }
        written
    }

    /// 清理缓存目录，见 [`remove_expired_files`]。
    ///
    /// # Errors
    ///
    /// 目录是符号链接或无法读取；目录不存在时没有错误。
    pub fn remove_expired(&self, days: i64) -> io::Result<usize> {
        remove_expired_files(&self.dir, days, &[])
    }
}

/// 删除目录里修改时间早于 `days` 整天之前的文件与空目录（Python `SystemUtils.clear`），返回删除的文件数。
///
/// 与 Python 相同，满 `days + 1` 天才删。不跟随符号链接，也不删除它们；目录本身与其下名字在 `keep` 里的项目保留。
///
/// # Errors
///
/// 目录是符号链接或无法读取；目录不存在时没有错误。
pub fn remove_expired_files(dir: &Path, days: i64, keep: &[&str]) -> io::Result<usize> {
    let dir = match open_dir(CWD, dir) {
        Ok(dir) => dir,
        Err(Errno::NOENT) => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    let now = i64::try_from(now).unwrap_or(i64::MAX);
    let mut removed = 0;
    sweep(&dir, now, days, 0, keep, &mut removed)?;
    Ok(removed)
}

/// 清理一层目录，返回是否已空。
fn sweep(
    dir: &OwnedFd,
    now: i64,
    days: i64,
    depth: usize,
    keep: &[&str],
    removed: &mut usize,
) -> io::Result<bool> {
    let mut empty = true;
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        empty = false;
        if keep.iter().any(|kept| kept.as_bytes() == name.to_bytes()) {
            continue;
        }
        let Ok(stat) = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) else {
            continue;
        };
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile
                if now.saturating_sub(stat.st_mtime).div_euclid(86_400) > days
                    && unlinkat(dir, name, AtFlags::empty()).is_ok() =>
            {
                *removed += 1;
            }
            FileType::Directory if depth < MAX_DEPTH => {
                let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
                if let Ok(child) = openat(dir, name, flags, Mode::empty())
                    && sweep(&child, now, days, depth + 1, &[], removed)?
                {
                    // 期间又写进了文件时删除会失败，留给下次。
                    let _ = unlinkat(dir, name, AtFlags::REMOVEDIR);
                }
            }
            _ => {}
        }
    }
    if empty {
        return Ok(true);
    }
    // 上面删过文件或子目录后，重新确认是否已空。
    let mut left = false;
    for entry in Dir::read_from(dir)? {
        left |= !matches!(entry?.file_name().to_bytes(), b"." | b"..");
    }
    Ok(!left)
}
