//! 读取资源日志（Python `app/startup/composition/system.py` 的 `_FileLogAdapter` 中按订阅读取的部分）。
//!
//! 文件只由类别与数值 ID 确定，调用方传不进路径。目录与文件都以不跟随符号链接的方式打开，打开之后再核对是普通
//! 文件：换成符号链接或管道的日志一律拒绝，检查与读取之间没有可以替换的时机（Python 先检查路径再打开）。
//! 按文件名读取见 [`crate::LogDirectory`]。
//!
//! 全部方法都会阻塞，异步代码应在阻塞线程中调用。

use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;

use mp_core::pystr::splitlines;
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, openat, statat};
use rustix::io::Errno;

use crate::context::ScopeError;

/// 首次读取时最多回看的字节数。
const TAIL_BYTES: u64 = 100 * 1024;
/// 每次最多读取的字节数。
const CHUNK_BYTES: u64 = 1024 * 1024;
/// 归档的文件数上限（Python `_LOG_DOWNLOAD_LIMIT`）。
pub(crate) const COLLECT_LIMIT: usize = 10;

/// 读取失败。
#[derive(Debug)]
pub enum LogReadError {
    /// 日志目录或文件是符号链接，或不是普通文件
    Refused,
    /// 其他读取错误
    Io(io::Error),
}

impl std::fmt::Display for LogReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused => f.write_str("日志不是普通文件"),
            Self::Io(error) => write!(f, "日志读取失败：{error}"),
        }
    }
}

impl std::error::Error for LogReadError {}

impl From<io::Error> for LogReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// 首次读到文件时返回的行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tail {
    /// 末尾若干行
    Last(usize),
    /// 去掉开头若干行
    Skip(usize),
}

/// 跟随日志的进度：文件滚动后由文件号识别并从头读起。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogCursor {
    /// 首次读到文件时返回哪些行；读过一次后为空
    tail: Option<Tail>,
    /// 文件号与已返回到的位置；文件不存在时为空
    position: Option<(u64, u64)>,
}

impl LogCursor {
    /// 从末尾 `length` 行开始。
    #[must_use]
    pub const fn from_tail(length: usize) -> Self {
        Self {
            tail: Some(Tail::Last(length)),
            position: None,
        }
    }

    /// Python 切片 `lines[-length:]`：正数为末尾 `length` 行，负数为去掉开头 `-length` 行；`length` 不为 0。
    #[must_use]
    pub fn from_slice(length: i64) -> Self {
        let count = usize::try_from(length.unsigned_abs()).unwrap_or(usize::MAX);
        Self {
            tail: Some(if length < 0 {
                Tail::Skip(count)
            } else {
                Tail::Last(count)
            }),
            position: None,
        }
    }
}

/// 一个归档文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFile {
    /// 文件名，不含目录
    pub name: String,
    /// 内容
    pub content: Vec<u8>,
}

/// 单个资源的日志文件 `<日志目录>/<类别>/<ID>.log` 及其滚动备份。
#[derive(Debug, Clone)]
pub struct ScopedLogReader {
    root: PathBuf,
    category: &'static str,
    name: String,
}

impl ScopedLogReader {
    /// 指定日志目录、类别与资源。
    ///
    /// # Errors
    ///
    /// 类别不是小写字母，或 ID 不为正。
    pub fn new(
        root: impl Into<PathBuf>,
        category: &'static str,
        resource_id: i64,
    ) -> Result<Self, ScopeError> {
        if category.is_empty()
            || !category.bytes().all(|b| b.is_ascii_lowercase())
            || resource_id <= 0
        {
            return Err(ScopeError);
        }
        Ok(Self {
            root: root.into(),
            category,
            name: format!("{resource_id}.log"),
        })
    }

    /// 打开类别目录；不存在时为 `None`。
    fn directory(&self) -> Result<Option<OwnedFd>, LogReadError> {
        let root = match File::open(&self.root) {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        open(&root, self.category, OFlags::DIRECTORY)
    }

    /// 打开当前日志；尚未产生时为 `None`。
    fn current(&self) -> Result<Option<File>, LogReadError> {
        match self.directory()? {
            Some(directory) => open_file(&directory, &self.name),
            None => Ok(None),
        }
    }

    /// 当前日志的全文，行尾统一为换行符；尚未产生时为 `None`。
    ///
    /// # Errors
    ///
    /// 见 [`LogReadError`]。
    pub fn read(&self) -> Result<Option<String>, LogReadError> {
        let Some(mut file) = self.current()? else {
            return Ok(None);
        };
        let mut content = Vec::new();
        file.read_to_end(&mut content)?;
        let text = String::from_utf8_lossy(&content);
        Ok(Some(text.replace("\r\n", "\n").replace('\r', "\n")))
    }

    /// 读取尚未返回过的完整行，并推进 `cursor`；没有写完的行留到下次。
    ///
    /// 首次读到文件时只返回末尾若干行，最多回看 100 KiB。日志尚未产生时没有结果。文件滚动后从新文件开头继续；
    /// 滚动前最后一次读取之后写入旧文件的行不再返回，与 Python 一致。
    ///
    /// # Errors
    ///
    /// 见 [`LogReadError`]。
    pub fn follow(&self, cursor: &mut LogCursor) -> Result<Vec<String>, LogReadError> {
        follow(self.current()?, cursor)
    }

    /// 当前日志与滚动备份，备份按修改时间从新到旧，最多十个；都没有时为空。
    ///
    /// 其中任何一个是符号链接时整体拒绝。
    ///
    /// # Errors
    ///
    /// 见 [`LogReadError`]。
    pub fn collect(&self) -> Result<Vec<LogFile>, LogReadError> {
        let Some(directory) = self.directory()? else {
            return Ok(Vec::new());
        };
        let mut names = vec![self.name.clone()];
        names.extend(backups(&directory, &self.name)?);
        let mut files = Vec::with_capacity(names.len().min(COLLECT_LIMIT));
        for name in names {
            if files.len() == COLLECT_LIMIT {
                break;
            }
            // 列出之后又被滚动或清理掉的文件直接跳过。
            if let Some(mut file) = open_file(&directory, &name)? {
                let mut content = Vec::new();
                file.read_to_end(&mut content)?;
                files.push(LogFile { name, content });
            }
        }
        Ok(files)
    }
}

/// 从已打开的日志读取 `cursor` 之后的完整行，见 [`ScopedLogReader::follow`]。
pub(crate) fn follow(
    file: Option<File>,
    cursor: &mut LogCursor,
) -> Result<Vec<String>, LogReadError> {
    let Some(mut file) = file else {
        cursor.position = None;
        return Ok(Vec::new());
    };
    let metadata = file.metadata()?;
    let (inode, size) = (metadata.ino(), metadata.len());
    let start = if cursor.tail.is_some() {
        size.saturating_sub(TAIL_BYTES)
    } else {
        cursor
            .position
            .filter(|(known, position)| *known == inode && *position <= size)
            .map_or(0, |(_, position)| position)
    };
    file.seek(SeekFrom::Start(start))?;
    let mut content = Vec::new();
    file.take(CHUNK_BYTES).read_to_end(&mut content)?;
    let end = content
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |i| i + 1);
    content.truncate(end);
    cursor.position = Some((inode, start + end as u64));
    let tail = cursor.tail.take();
    let mut complete = content.as_slice();
    if tail.is_some() && start > 0 {
        // 从中间开始读，第一行多半不完整。
        let first = complete.iter().position(|b| *b == b'\n');
        complete = first.map_or(&[][..], |i| &complete[i + 1..]);
    }
    let text = String::from_utf8_lossy(complete);
    let lines = splitlines(&text);
    let skipped = match tail {
        Some(Tail::Last(length)) => lines.len().saturating_sub(length),
        Some(Tail::Skip(count)) => count.min(lines.len()),
        None => 0,
    };
    Ok(lines[skipped..].iter().map(ToString::to_string).collect())
}

/// 目录下 `name` 的滚动备份 `<name>.*`，按修改时间从新到旧；符号链接也列出，由打开时拒绝。
pub(crate) fn backups(directory: &OwnedFd, name: &str) -> Result<Vec<String>, LogReadError> {
    let prefix = format!("{name}.");
    let mut backups = Vec::new();
    for entry in Dir::read_from(directory).map_err(io::Error::from)? {
        let entry = entry.map_err(io::Error::from)?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        let Ok(stat) = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) else {
            continue;
        };
        let kind = FileType::from_raw_mode(stat.st_mode);
        if matches!(kind, FileType::RegularFile | FileType::Symlink) {
            backups.push(((stat.st_mtime, stat.st_mtime_nsec), name.to_owned()));
        }
    }
    // 修改时间相同时按名称，`.1` 比 `.2` 新。
    backups.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(backups.into_iter().map(|(_, name)| name).collect())
}

/// 在目录下打开一项而不跟随符号链接；不存在时为 `None`。
pub(crate) fn open(
    directory: impl std::os::fd::AsFd,
    name: &str,
    flags: OFlags,
) -> Result<Option<OwnedFd>, LogReadError> {
    // 非阻塞：遇到管道时立即返回，再由类型检查拒绝。
    let flags = flags | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    match openat(directory, name, flags, Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP | Errno::NOTDIR | Errno::NXIO | Errno::NAMETOOLONG) => {
            Err(LogReadError::Refused)
        }
        Err(error) => Err(LogReadError::Io(error.into())),
    }
}

pub(crate) fn open_file(directory: &OwnedFd, name: &str) -> Result<Option<File>, LogReadError> {
    let Some(file) = open(directory, name, OFlags::empty())?.map(File::from) else {
        return Ok(None);
    };
    if file.metadata()?.is_file() {
        Ok(Some(file))
    } else {
        Err(LogReadError::Refused)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use super::*;

    fn root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("mp-log-reader-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn reader(root: &Path) -> ScopedLogReader {
        ScopedLogReader::new(root, "subscriptions", 1).unwrap()
    }

    fn refused<T: std::fmt::Debug>(result: &Result<T, LogReadError>) {
        assert!(matches!(result, Err(LogReadError::Refused)), "{result:?}");
    }

    #[test]
    fn identity_must_be_a_category_and_a_positive_id() {
        for (category, id) in [
            ("", 1),
            ("..", 1),
            ("a/b", 1),
            ("subscriptions", 0),
            ("subscriptions", -1),
        ] {
            assert!(
                ScopedLogReader::new("/nowhere", category, id).is_err(),
                "{category} {id}"
            );
        }
    }

    #[test]
    fn follows_first_write_partial_lines_and_rotation() {
        let root = root("follow");
        let reader = reader(&root);
        let path = root.join("subscriptions/1.log");
        let mut cursor = LogCursor::from_tail(50);
        assert!(reader.follow(&mut cursor).unwrap().is_empty());
        assert_eq!(cursor, LogCursor::from_tail(50));
        assert_eq!(reader.read().unwrap(), None);
        assert!(reader.collect().unwrap().is_empty());
        fs::create_dir(root.join("subscriptions")).unwrap();
        assert!(reader.collect().unwrap().is_empty());
        fs::write(&path, "first\npartial").unwrap();
        assert_eq!(reader.follow(&mut cursor).unwrap(), ["first"]);
        fs::write(&path, "first\npartial done\n").unwrap();
        assert_eq!(reader.follow(&mut cursor).unwrap(), ["partial done"]);
        assert!(reader.follow(&mut cursor).unwrap().is_empty());
        fs::rename(&path, root.join("subscriptions/1.log.1")).unwrap();
        fs::write(&path, "rotated\n").unwrap();
        assert_eq!(reader.follow(&mut cursor).unwrap(), ["rotated"]);
        // 原地截断后从头读起。
        fs::write(&path, "new\n").unwrap();
        assert_eq!(reader.follow(&mut cursor).unwrap(), ["new"]);
        // 滚动的间隙里文件短暂不存在，之后仍返回新文件的全部内容，不当作首次读取。
        fs::remove_file(&path).unwrap();
        assert!(reader.follow(&mut cursor).unwrap().is_empty());
        fs::write(&path, "line\n".repeat(80)).unwrap();
        assert_eq!(reader.follow(&mut cursor).unwrap().len(), 80);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn initial_tail_is_bounded_by_lines_and_bytes() {
        let root = root("tail");
        let reader = reader(&root);
        fs::create_dir(root.join("subscriptions")).unwrap();
        let line = "x".repeat(1023);
        let text = format!("{line}\n").repeat(200);
        fs::write(root.join("subscriptions/1.log"), &text).unwrap();
        let mut cursor = LogCursor::from_tail(3);
        assert_eq!(reader.follow(&mut cursor).unwrap().len(), 3);
        let mut cursor = LogCursor::from_tail(600);
        // 回看 100 KiB 正好落在行首，第一行仍被当作不完整的行去掉。
        assert_eq!(reader.follow(&mut cursor).unwrap().len(), 99);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn symlinks_pipes_and_directories_are_refused() {
        let root = root("links");
        fs::write(root.join("moviepilot.log"), "private\n").unwrap();
        let directory = root.join("subscriptions");
        fs::create_dir(&directory).unwrap();
        let reader = reader(&root);
        symlink(root.join("moviepilot.log"), directory.join("1.log")).unwrap();
        refused(&reader.read());
        refused(&reader.follow(&mut LogCursor::from_tail(10)));
        refused(&reader.collect());
        fs::remove_file(directory.join("1.log")).unwrap();

        // 当前日志正常、备份是符号链接。
        fs::write(directory.join("1.log"), "ok\n").unwrap();
        symlink(root.join("moviepilot.log"), directory.join("1.log.1")).unwrap();
        assert_eq!(reader.read().unwrap().as_deref(), Some("ok\n"));
        refused(&reader.collect());
        fs::remove_file(directory.join("1.log.1")).unwrap();
        fs::remove_file(directory.join("1.log")).unwrap();

        // 管道没有写入方时不能卡住。
        rustix::fs::mknodat(
            rustix::fs::CWD,
            directory.join("1.log"),
            FileType::Fifo,
            Mode::RUSR | Mode::WUSR,
            0,
        )
        .unwrap();
        refused(&reader.read());
        fs::remove_file(directory.join("1.log")).unwrap();
        fs::create_dir(directory.join("1.log")).unwrap();
        refused(&reader.read());

        // 类别目录本身是符号链接。
        fs::remove_dir_all(&directory).unwrap();
        let elsewhere = root.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("1.log"), "private\n").unwrap();
        symlink(&elsewhere, &directory).unwrap();
        refused(&reader.read());
        refused(&reader.follow(&mut LogCursor::from_tail(10)));
        refused(&reader.collect());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn collects_only_this_resource_with_newest_backups_first() {
        let root = root("collect");
        let directory = root.join("subscriptions");
        fs::create_dir(&directory).unwrap();
        for name in ["11.log", "1.log.txt.d", "2.log.1"] {
            fs::write(directory.join(name), "other").unwrap();
        }
        let base = std::time::SystemTime::UNIX_EPOCH;
        for (name, age) in [
            ("1.log", 0),
            ("1.log.1", 5),
            ("1.log.2", 9),
            ("1.log.txt.d", 1),
        ] {
            let file = File::create(directory.join(name)).unwrap();
            file.set_modified(base + std::time::Duration::from_secs(1000 - age))
                .unwrap();
        }
        let names: Vec<String> = reader(&root)
            .collect()
            .unwrap()
            .into_iter()
            .map(|file| file.name)
            .collect();
        assert_eq!(names, ["1.log", "1.log.txt.d", "1.log.1", "1.log.2"]);
        fs::remove_dir_all(&root).unwrap();
    }
}
