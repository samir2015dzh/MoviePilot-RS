//! 备份目录内的文件操作（Python `app/adapters/system/backup/files.py`）。
//!
//! 所有操作都基于已打开的目录描述符和通过命名规则的单级文件名，不会离开备份目录，也不会碰目录里的其他文件。

use std::fs::{DirBuilder, File};
use std::io;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use jiff::civil::DateTime;
use mp_config::py_strip;
use regex::Regex;
use rustix::fs::{AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, RenameFlags};
use rustix::io::Errno;

use super::BackupError;

/// 主程序的备份目标名；没有目标的旧文件名也归它。
const DEFAULT_TARGET: &str = "moviepilot";
/// 本程序临时文件的前缀。Python 版用 `.database-` 加随机字符（不含 `-`），两者互不混淆。
const TEMPORARY_PREFIX: &str = ".database-rs-";
const TEMPORARY_SUFFIX: &str = ".partial";

const ERR_NAME: &str = "数据库备份文件名无效";
const ERR_NAMING: &str = "数据库备份目标或版本号无法用于文件命名";

static BACKUP_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\A(?:(?P<target>[0-9A-Za-z][0-9A-Za-z_-]*)",
        r"(?:_(?P<version>v[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?))?_)?",
        r"(?P<db_type>sqlite|postgresql)_",
        r"(?P<timestamp>[0-9]{8}_[0-9]{6})",
        r"(?:_(?P<sequence>[0-9]+))?",
        r"(?P<suffix>\.db|\.dump)\z",
    ))
    .expect("固定正则")
});
static RELEASE_VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\Av[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?\z").expect("固定正则")
});
static TARGET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[0-9A-Za-z][0-9A-Za-z_-]*\z").expect("固定正则"));
static OWN_TEMPORARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A\.database-rs-[0-9a-f]{16}\.dump\.partial\z").expect("固定正则")
});

/// 通过命名规则的备份文件名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupName {
    /// 文件名（单级）。
    pub name: String,
    /// 备份所属目标，旧格式为 `moviepilot`。
    pub target: String,
    /// 数据库类型：`postgresql`，早期版本可能为 `sqlite`。
    pub db_type: String,
    timestamp: String,
}

impl BackupName {
    /// 按命名规则解析。
    ///
    /// # Errors
    ///
    /// 不符合规则时为 [`BackupError::Invalid`]。
    pub fn parse(name: &str) -> Result<Self, BackupError> {
        let matched = BACKUP_NAME
            .captures(name)
            .ok_or_else(|| BackupError::invalid(ERR_NAME))?;
        Ok(Self {
            name: name.to_owned(),
            target: matched
                .name("target")
                .map_or(DEFAULT_TARGET, |m| m.as_str())
                .to_owned(),
            db_type: matched["db_type"].to_owned(),
            timestamp: matched["timestamp"].to_owned(),
        })
    }

    /// 文件名记录的本地创建时间。
    ///
    /// # Errors
    ///
    /// 数字不构成有效日期时为 [`BackupError::Invalid`]。
    pub fn created_at(&self) -> Result<DateTime, BackupError> {
        let number = |range: std::ops::Range<usize>| self.timestamp[range].parse::<i8>();
        let parse = || -> Option<DateTime> {
            let year = self.timestamp[0..4]
                .parse::<i16>()
                .ok()
                .filter(|y| *y > 0)?;
            DateTime::new(
                year,
                number(4..6).ok()?,
                number(6..8).ok()?,
                number(9..11).ok()?,
                number(11..13).ok()?,
                number(13..15).ok()?,
                0,
            )
            .ok()
        };
        parse().ok_or_else(|| {
            BackupError::invalid(format!("数据库备份文件名中的时间无效：{}", self.name))
        })
    }
}

/// 尚未发布的临时备份；离开作用域时删除。
#[derive(Debug)]
pub struct TemporaryBackup {
    dir: Arc<OwnedFd>,
    path: PathBuf,
    name: String,
    file: File,
    published: bool,
}

impl TemporaryBackup {
    /// 供子进程写入的路径。写完后由 [`Self::reader`] 确认没有被换成别的文件。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 从头读取的新句柄。
    ///
    /// # Errors
    ///
    /// 临时文件被换掉或无法打开。
    pub fn reader(&self) -> Result<File, BackupError> {
        let action = "打开临时备份";
        let file = open_regular(&self.dir, &self.name).map_err(|e| BackupError::io(action, e))?;
        let (own, opened) = (
            rustix::fs::fstat(&self.file).map_err(|e| BackupError::io(action, e))?,
            rustix::fs::fstat(&file).map_err(|e| BackupError::io(action, e))?,
        );
        if (own.st_dev, own.st_ino) != (opened.st_dev, opened.st_ino) {
            return Err(BackupError::failed("临时备份文件已被替换"));
        }
        Ok(file)
    }
}

impl Drop for TemporaryBackup {
    fn drop(&mut self) {
        if !self.published
            && let Err(error) = rustix::fs::unlinkat(&*self.dir, &self.name, AtFlags::empty())
            && error != Errno::NOENT
        {
            tracing::warn!("清理数据库备份临时文件失败：{error}");
        }
    }
}

/// 备份目录的锁。显式解锁而不只靠关闭描述符：别处刚 `fork`、还没 `exec` 的子进程也带着这个描述符，
/// 会让锁多留片刻，紧接着的备份误报“正在执行”。
pub struct DirectoryLock(OwnedFd);

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.0, FlockOperation::Unlock);
    }
}

/// 限定在一个私有根目录内的备份文件。
#[derive(Debug, Clone)]
pub struct BackupFiles {
    root: PathBuf,
}

impl BackupFiles {
    /// 以备份根目录创建；目录在第一次备份时才建立。
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// 备份根目录。
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 建立根目录并收紧为仅本用户可访问，返回目录描述符。
    ///
    /// # Errors
    ///
    /// 目录无法建立或改权限。
    pub fn prepare(&self) -> Result<Arc<OwnedFd>, BackupError> {
        let action = "准备数据库备份目录";
        if let Some(parent) = self.root.parent() {
            std::fs::create_dir_all(parent).map_err(|e| BackupError::io(action, e))?;
        }
        match DirBuilder::new().mode(0o700).create(&self.root) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(BackupError::io(action, e)),
        }
        let dir = open_dir(&self.root).map_err(|e| BackupError::io(action, e))?;
        rustix::fs::fchmod(&dir, Mode::RWXU).map_err(|e| BackupError::io(action, e))?;
        Ok(Arc::new(dir))
    }

    /// 对备份目录加建议锁，防止另一个进程（如命令行）同时备份；`None` 表示文件系统不支持加锁。
    /// 锁随返回值释放。
    ///
    /// # Errors
    ///
    /// 其他进程持有时为 [`BackupError::InProgress`]。
    pub fn lock(&self) -> Result<Option<DirectoryLock>, BackupError> {
        let dir = open_dir(&self.root).map_err(|e| BackupError::io("打开数据库备份目录", e))?;
        match rustix::fs::flock(&dir, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(DirectoryLock(dir))),
            Err(Errno::WOULDBLOCK) => Err(BackupError::InProgress),
            Err(error) => {
                tracing::warn!("数据库备份目录不支持加锁，只在本进程内互斥：{error}");
                Ok(None)
            }
        }
    }

    /// 删除本程序上次异常退出留下的临时文件；须持有 [`Self::lock`]。Python 版的临时文件与其他文件都不动。
    pub fn remove_stale(&self, _lock: &DirectoryLock) {
        let Ok(dir) = open_dir(&self.root) else {
            return;
        };
        for name in file_names(&dir).unwrap_or_default() {
            if OWN_TEMPORARY.is_match(&name) && regular_size(&dir, &name).is_ok() {
                match rustix::fs::unlinkat(&dir, &name, AtFlags::empty()) {
                    Ok(()) => tracing::info!("已清理中断的数据库备份临时文件：{name}"),
                    Err(error) => tracing::warn!("清理中断的数据库备份临时文件失败：{error}"),
                }
            }
        }
    }

    /// 在备份目录内建立仅本用户可读写的临时文件。
    ///
    /// # Errors
    ///
    /// 目录不可写。
    pub fn create_temporary(
        &self,
        dir: &Arc<OwnedFd>,
        suffix: &str,
    ) -> Result<TemporaryBackup, BackupError> {
        let action = "创建数据库备份临时文件";
        let mut random = [0_u8; 8];
        getrandom::fill(&mut random)
            .map_err(|e| BackupError::failed(format!("{action}失败：{e}")))?;
        let name = format!(
            "{TEMPORARY_PREFIX}{}{suffix}{TEMPORARY_SUFFIX}",
            hex::encode(random)
        );
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mode = Mode::RUSR | Mode::WUSR;
        let file = rustix::fs::openat(&**dir, &name, flags, mode)
            .map_err(|e| BackupError::io(action, e))?;
        let temporary = TemporaryBackup {
            dir: Arc::clone(dir),
            path: self.root.join(&name),
            name,
            file: File::from(file),
            published: false,
        };
        rustix::fs::fchmod(&temporary.file, mode).map_err(|e| BackupError::io(action, e))?;
        Ok(temporary)
    }

    /// 把校验过的临时文件落盘并原子改名为正式备份；`false` 表示名称已被占用，临时文件仍在。
    ///
    /// # Errors
    ///
    /// 名称不合法、落盘或改名失败。
    pub fn publish(
        &self,
        temporary: &mut TemporaryBackup,
        name: &str,
    ) -> Result<bool, BackupError> {
        BackupName::parse(name)?;
        let action = "发布数据库备份";
        rustix::fs::fchmod(&temporary.file, Mode::RUSR | Mode::WUSR)
            .and_then(|()| rustix::fs::fsync(&temporary.file))
            .map_err(|e| BackupError::io(action, e))?;
        let dir = temporary.dir.as_fd();
        match rustix::fs::renameat_with(dir, &temporary.name, dir, name, RenameFlags::NOREPLACE) {
            Ok(()) => {}
            Err(Errno::EXIST) => return Ok(false),
            // 不支持「不覆盖改名」的文件系统：先查再改，备份锁保证没有别的备份在同时发布。
            Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {
                if rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
                    return Ok(false);
                }
                rustix::fs::renameat(dir, &temporary.name, dir, name)
                    .map_err(|e| BackupError::io(action, e))?;
            }
            Err(error) => return Err(BackupError::io(action, error)),
        }
        temporary.published = true;
        // 目录项落盘；部分文件系统不支持同步目录，备份本身已完整。
        if let Err(error) = rustix::fs::fsync(dir) {
            tracing::warn!("同步数据库备份目录失败：{error}");
        }
        Ok(true)
    }

    /// 当前目录内名称合法的备份与大小，按创建时间、名称倒序。
    ///
    /// # Errors
    ///
    /// 目录无法读取，或有文件名中的时间无效（与 Python 相同，整个列表失败）。
    pub fn list(&self) -> Result<Vec<(BackupName, DateTime, u64)>, BackupError> {
        let action = "读取数据库备份目录";
        let dir = match open_dir(&self.root) {
            Ok(dir) => dir,
            Err(Errno::NOENT | Errno::NOTDIR) => return Ok(Vec::new()),
            Err(error) => return Err(BackupError::io(action, error)),
        };
        let mut found = Vec::new();
        for name in file_names(&dir).map_err(|e| BackupError::io(action, e))? {
            let Ok(name) = BackupName::parse(&name) else {
                continue;
            };
            let size = match regular_size(&dir, &name.name) {
                Ok(size) => size,
                // 不是普通文件，或刚被删除。
                Err(Errno::LOOP | Errno::NOENT) => continue,
                Err(error) => return Err(BackupError::io(action, error)),
            };
            let created_at = name.created_at()?;
            found.push((name, created_at, size));
        }
        found.sort_by(|a, b| (b.1, &b.0.name).cmp(&(a.1, &a.0.name)));
        Ok(found)
    }

    /// 打开一个已有备份；名称首尾空白忽略。
    ///
    /// # Errors
    ///
    /// 名称不合法为 [`BackupError::Invalid`]，不存在或不是普通文件为 [`BackupError::NotFound`]。
    pub fn open(&self, name: &str) -> Result<(BackupName, File), BackupError> {
        let name = BackupName::parse(py_strip(name))?;
        let file = open_dir(&self.root)
            .and_then(|dir| open_regular(&dir, &name.name))
            .map_err(|error| missing(&name.name, "打开数据库备份", error))?;
        Ok((name, file))
    }

    /// 删除一个已有备份。
    ///
    /// # Errors
    ///
    /// 同 [`Self::open`]。
    pub fn delete(&self, name: &str) -> Result<(), BackupError> {
        let name = BackupName::parse(py_strip(name))?;
        open_dir(&self.root)
            .and_then(|dir| {
                regular_size(&dir, &name.name)?;
                rustix::fs::unlinkat(&dir, &name.name, AtFlags::empty())
            })
            .map_err(|error| missing(&name.name, "删除数据库备份", error))
    }

    /// 生成包含目标、版本、数据库类型和时间的可用文件名，重名时加序号。`version` 为空时文件名不带版本。
    ///
    /// # Errors
    ///
    /// 目标或版本不能用于命名。
    pub fn available_name(
        &self,
        db_type: &str,
        created_at: DateTime,
        suffix: &str,
        target: &str,
        version: Option<&str>,
    ) -> Result<String, BackupError> {
        if !TARGET.is_match(target) {
            return Err(BackupError::invalid(ERR_NAMING));
        }
        let mut base = target.to_owned();
        if let Some(version) = version.map(py_strip).filter(|v| !v.is_empty()) {
            let version = if version.starts_with('v') {
                version.to_owned()
            } else {
                format!("v{version}")
            };
            if !RELEASE_VERSION.is_match(&version) {
                return Err(BackupError::invalid(ERR_NAMING));
            }
            base = format!("{base}_{version}");
        }
        base = format!("{base}_{db_type}_{}", created_at.strftime("%Y%m%d_%H%M%S"));
        let mut candidate = format!("{base}{suffix}");
        BackupName::parse(&candidate)?;
        let mut sequence = 1_u32;
        while self.occupied(&candidate)? {
            candidate = format!("{base}_{sequence}{suffix}");
            sequence += 1;
        }
        Ok(candidate)
    }

    fn occupied(&self, name: &str) -> Result<bool, BackupError> {
        let result = open_dir(&self.root)
            .and_then(|dir| rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW));
        match result {
            Ok(_) => Ok(true),
            Err(Errno::NOENT | Errno::NOTDIR) => Ok(false),
            Err(error) => Err(BackupError::io("检查数据库备份文件名", error)),
        }
    }
}

fn missing(name: &str, action: &str, error: Errno) -> BackupError {
    match error {
        Errno::NOENT | Errno::NOTDIR | Errno::LOOP => BackupError::NotFound(name.to_owned()),
        error => BackupError::io(action, error),
    }
}

/// 打开目录本身；根目录由部署配置指定，允许是符号链接。
fn open_dir(path: &Path) -> Result<OwnedFd, Errno> {
    rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// 目录内全部 UTF-8 文件名。
fn file_names(dir: &OwnedFd) -> Result<Vec<String>, Errno> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        if let Ok(name) = entry?.file_name().to_str() {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// 普通文件的大小；符号链接、目录等按 `ELOOP` 处理。
fn regular_size(dir: &OwnedFd, name: &str) -> Result<u64, Errno> {
    let stat = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(Errno::LOOP);
    }
    Ok(u64::try_from(stat.st_size).unwrap_or(0))
}

/// 只读打开普通文件，不跟随符号链接，也不会卡在管道上。
fn open_regular(dir: &OwnedFd, name: &str) -> Result<File, Errno> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = rustix::fs::openat(dir, name, flags, Mode::empty())?;
    let stat = rustix::fs::fstat(&file)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(Errno::LOOP);
    }
    Ok(File::from(file))
}
