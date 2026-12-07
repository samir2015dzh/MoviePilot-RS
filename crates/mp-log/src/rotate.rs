//! 按大小滚动的日志文件（Python `logging.handlers.RotatingFileHandler`）。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// 与 `RotatingFileHandler(maxBytes, backupCount, encoding="utf-8")` 相同的滚动规则：
///
/// - 写入前若「当前文件位置（字节）+ 本行字符数 + 1」≥ `max_bytes` 则先滚动；注意 Python 用的是
///   **字符数**而不是 UTF-8 字节数，这里照搬，所以含中文的文件会略超上限；
/// - 空文件、`max_bytes <= 0`、目标存在但不是普通文件时不滚动；
/// - 滚动时 `name.N` 依次改名为 `name.N+1`（超过 `backup_count` 的被覆盖），当前文件改名为 `name.1`；
///   `backup_count <= 0` 时不改名，只重新打开同一文件继续追加（Python 的实际行为）。
#[derive(Debug)]
pub struct RotatingFile {
    path: PathBuf,
    max_bytes: i64,
    backup_count: i64,
    file: Option<File>,
    position: u64,
}

impl RotatingFile {
    /// 创建（不立即打开文件）。
    #[must_use]
    pub fn new(path: impl Into<PathBuf>, max_bytes: i64, backup_count: i64) -> Self {
        Self {
            path: path.into(),
            max_bytes,
            backup_count,
            file: None,
            position: 0,
        }
    }

    /// 文件路径。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 修改滚动阈值，下次写入生效。
    pub fn set_limits(&mut self, max_bytes: i64, backup_count: i64) {
        self.max_bytes = max_bytes;
        self.backup_count = backup_count;
    }

    /// 写入一条已格式化的记录（自动追加 `\n`），需要时先滚动。
    pub fn write_record(&mut self, record: &str) -> io::Result<()> {
        self.ensure_open()?;
        if self.should_rollover(record) {
            self.rollover()?;
        }
        let mut line = String::with_capacity(record.len() + 1);
        line.push_str(record);
        line.push('\n');
        let file = self.ensure_open()?;
        file.write_all(line.as_bytes())?;
        self.position += line.len() as u64;
        Ok(())
    }

    /// 关闭文件句柄（下次写入时重新打开）。
    pub fn close(&mut self) {
        self.file = None;
    }

    fn ensure_open(&mut self) -> io::Result<&mut File> {
        if self.file.is_none() {
            if let Some(parent) = self.path.parent() {
                fs::create_dir_all(parent)?;
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            self.position = file.metadata()?.len();
            self.file = Some(file);
        }
        Ok(self.file.as_mut().unwrap_or_else(|| unreachable!()))
    }

    fn should_rollover(&self, record: &str) -> bool {
        let Ok(max_bytes) = u64::try_from(self.max_bytes) else {
            return false;
        };
        if max_bytes == 0 || self.position == 0 {
            return false;
        }
        if self.position + record.chars().count() as u64 + 1 < max_bytes {
            return false;
        }
        !self.path.exists() || self.path.is_file()
    }

    fn rollover(&mut self) -> io::Result<()> {
        self.file = None;
        if self.backup_count > 0 {
            for index in self.existing_backups()? {
                let source = numbered(&self.path, index);
                let target = numbered(&self.path, index + 1);
                if target.exists() {
                    fs::remove_file(&target)?;
                }
                fs::rename(&source, &target)?;
            }
            let first = numbered(&self.path, 1);
            if first.exists() {
                fs::remove_file(&first)?;
            }
            if self.path.exists() {
                fs::rename(&self.path, &first)?;
            }
        }
        self.ensure_open()?;
        Ok(())
    }

    /// 现存的 `name.N`（`1 <= N < backup_count`），按 N 从大到小。等价于 Python 从
    /// `backup_count - 1` 倒数到 1 的逐个检查，但不会因为很大的 `backup_count` 空转。
    fn existing_backups(&self) -> io::Result<Vec<i64>> {
        let (Some(dir), Some(name)) = (self.path.parent(), self.path.file_name()) else {
            return Ok(Vec::new());
        };
        let prefix = format!("{}.", name.to_string_lossy());
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        let mut found = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(suffix) = file_name.to_str().and_then(|n| n.strip_prefix(&prefix)) else {
                continue;
            };
            if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(index) = suffix.parse::<i64>() else {
                continue;
            };
            // 只认 Python 会生成的写法（"%d"），排除 "01" 之类。
            if index >= 1 && index < self.backup_count && index.to_string() == suffix {
                found.push(index);
            }
        }
        found.sort_unstable_by(|a, b| b.cmp(a));
        // Python 用 os.path.exists 判断（跟随符号链接），这里保持一致。
        found.retain(|index| numbered(&self.path, *index).exists());
        Ok(found)
    }
}

fn numbered(path: &Path, index: i64) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}
