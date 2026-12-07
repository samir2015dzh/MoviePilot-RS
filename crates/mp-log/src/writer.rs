//! 文件日志后台写线程（Python `NonBlockingFileHandler`）。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use jiff::ZonedDateTime;
use regex::Regex;

use crate::format::{LogFormat, Record, file_times};
use crate::rotate::RotatingFile;

/// 订阅资源日志单文件上限（Python `_SCOPED_LOG_MAX_BYTES`）。
pub const SCOPED_LOG_MAX_BYTES: i64 = 1024 * 1024;
/// 订阅资源日志备份数（`_SCOPED_LOG_BACKUPS`）。
pub const SCOPED_LOG_BACKUPS: i64 = 2;
/// 同时打开的订阅日志句柄上限（`_SCOPED_LOG_MAX_HANDLERS`）。
pub const SCOPED_LOG_MAX_HANDLERS: usize = 32;
/// 订阅日志句柄空闲回收时间（`_SCOPED_LOG_IDLE_SECONDS`）。
pub const SCOPED_LOG_IDLE: Duration = Duration::from_mins(1);
/// 订阅日志目录总容量上限（`_SCOPED_LOG_TOTAL_BYTES`）。
pub const SCOPED_LOG_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// 订阅日志目录清理的最小间隔。
const SCOPED_CLEANUP_INTERVAL: Duration = Duration::from_secs(30);
/// 关闭写线程的等待上限（`_LOG_STOP_TIMEOUT_SECONDS`）。
pub const LOG_STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// 资源日志所在的目录名：这里的文件按订阅策略滚动并限制总容量。
const SCOPED_DIR: &str = "subscriptions";

/// 一条等待落盘的文件日志。
#[derive(Debug, Clone)]
pub(crate) struct FileEntry {
    pub level: u8,
    pub message: String,
    /// 相对日志目录的路径，如 `moviepilot.log`、`plugins/X.log`、`subscriptions/7.log`
    pub rel_path: PathBuf,
    pub timestamp: ZonedDateTime,
    pub correlation_id: String,
}

/// 写线程读取的当前文件策略。
#[derive(Debug, Clone)]
pub(crate) struct WriterSettings {
    pub log_path: PathBuf,
    pub max_bytes: i64,
    pub backup_count: i64,
    pub format: LogFormat,
}

enum Command {
    Entry(Box<FileEntry>),
    Flush(SyncSender<()>),
    Stop,
}

/// 后台写线程的句柄。
pub(crate) struct FileWriter {
    tx: SyncSender<Command>,
    done: Receiver<()>,
    thread: Option<JoinHandle<()>>,
    pub settings: Arc<RwLock<WriterSettings>>,
}

impl FileWriter {
    pub(crate) fn start(settings: WriterSettings, queue_size: usize) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(queue_size.max(1));
        let (done_tx, done) = mpsc::sync_channel(1);
        let settings = Arc::new(RwLock::new(settings));
        let shared = settings.clone();
        let thread = std::thread::Builder::new()
            .name("LogBatchWriter".into())
            .spawn(move || {
                let mut sink = Sink::new(shared);
                for command in rx {
                    match command {
                        Command::Entry(entry) => sink.write(&entry),
                        Command::Flush(ack) => {
                            let _ = ack.send(());
                        }
                        Command::Stop => break,
                    }
                }
                drop(sink);
                let _ = done_tx.send(());
            })?;
        Ok(Self {
            tx,
            done,
            thread: Some(thread),
            settings,
        })
    }

    /// 非阻塞入队；队列满或写线程已退出时丢弃并返回 `false`（与 Python 协程环境一致）。
    pub(crate) fn try_send(&self, entry: FileEntry) -> bool {
        match self.tx.try_send(Command::Entry(Box::new(entry))) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
        }
    }

    /// 阻塞入队（用于补写启动前暂存的日志）。
    pub(crate) fn send(&self, entry: FileEntry) {
        let _ = self.tx.send(Command::Entry(Box::new(entry)));
    }

    pub(crate) fn flush(&self, timeout: Duration) -> bool {
        let (ack_tx, ack) = mpsc::sync_channel(1);
        if self.tx.send(Command::Flush(ack_tx)).is_err() {
            return false;
        }
        ack.recv_timeout(timeout).is_ok()
    }

    /// 排空队列后停止写线程；超时返回 `false`（线程留给进程退出回收）。
    pub(crate) fn stop(mut self, timeout: Duration) -> bool {
        let _ = self.tx.send(Command::Stop);
        if self.done.recv_timeout(timeout).is_err() {
            return false;
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        true
    }
}

/// 订阅日志的容量策略，测试可以缩小。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScopedLimits {
    pub max_handlers: usize,
    pub idle: Duration,
    pub total_bytes: u64,
}

impl Default for ScopedLimits {
    fn default() -> Self {
        Self {
            max_handlers: SCOPED_LOG_MAX_HANDLERS,
            idle: SCOPED_LOG_IDLE,
            total_bytes: SCOPED_LOG_TOTAL_BYTES,
        }
    }
}

/// 写线程内部状态：按路径复用滚动文件，维护订阅日志句柄与目录容量。
pub(crate) struct Sink {
    settings: Arc<RwLock<WriterSettings>>,
    handlers: HashMap<PathBuf, RotatingFile>,
    scoped_times: HashMap<PathBuf, Instant>,
    scoped_cleanup_at: Option<Instant>,
    limits: ScopedLimits,
    scoped_name: Regex,
}

impl Sink {
    pub(crate) fn new(settings: Arc<RwLock<WriterSettings>>) -> Self {
        Self::with_limits(settings, ScopedLimits::default())
    }

    pub(crate) fn with_limits(settings: Arc<RwLock<WriterSettings>>, limits: ScopedLimits) -> Self {
        Self {
            settings,
            handlers: HashMap::new(),
            scoped_times: HashMap::new(),
            scoped_cleanup_at: None,
            limits,
            scoped_name: Regex::new(r"^[1-9][0-9]*\.log(?:\.[12])?$")
                .unwrap_or_else(|_| unreachable!()),
        }
    }

    pub(crate) fn write(&mut self, entry: &FileEntry) {
        let settings = self
            .settings
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let path = settings.log_path.join(&entry.rel_path);
        let scoped = is_scoped(&path);
        if scoped {
            self.maintain_scoped(&path);
        }
        let (max_bytes, backups) = if scoped {
            (SCOPED_LOG_MAX_BYTES, SCOPED_LOG_BACKUPS)
        } else {
            (settings.max_bytes, settings.backup_count)
        };
        let (created, msecs, asctime) = file_times(&entry.timestamp);
        let line = settings.format.render(&Record {
            name: "",
            level: entry.level,
            created,
            msecs,
            asctime: &asctime,
            message: &entry.message,
            correlation_id: &entry.correlation_id,
            leveltext: None,
            process: std::process::id(),
        });
        let handler = self
            .handlers
            .entry(path.clone())
            .or_insert_with(|| RotatingFile::new(&path, max_bytes, backups));
        handler.set_limits(max_bytes, backups);
        if let Err(err) = handler.write_record(&line) {
            eprintln!("日志写入失败 {}: {err}", path.display());
            eprintln!("{line}");
        }
    }

    fn close_scoped(&mut self, path: &Path) {
        self.handlers.remove(path);
        self.scoped_times.remove(path);
    }

    /// 按空闲时间和数量回收订阅日志句柄，每 30 秒清理一次目录里最旧的归档。
    fn maintain_scoped(&mut self, active: &Path) {
        let now = Instant::now();
        let idle: Vec<PathBuf> = self
            .scoped_times
            .iter()
            .filter(|(_, last)| now.duration_since(**last) >= self.limits.idle)
            .map(|(path, _)| path.clone())
            .collect();
        for path in idle {
            self.close_scoped(&path);
        }
        self.scoped_times.insert(active.to_path_buf(), now);
        while self.scoped_times.len() > self.limits.max_handlers {
            let Some(oldest) = self
                .scoped_times
                .iter()
                .min_by_key(|(_, last)| **last)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            self.close_scoped(&oldest);
        }
        if self.scoped_cleanup_at.is_some_and(|at| now < at) {
            return;
        }
        self.scoped_cleanup_at = Some(now + SCOPED_CLEANUP_INTERVAL);
        self.trim_scoped_directory(active);
    }

    /// 目录总容量超限时按修改时间从旧到新删除数字订阅 ID 的日志及备份；不跟随符号链接，
    /// 不删除当前写入的文件。
    fn trim_scoped_directory(&mut self, active: &Path) {
        let Some(directory) = active.parent() else {
            return;
        };
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        let mut files = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !self.scoped_name.is_match(name) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            files.push((
                entry.path(),
                name.to_owned(),
                meta.len(),
                meta.modified().ok(),
            ));
        }
        let mut total: u64 = files.iter().map(|f| f.2).sum();
        files.sort_by_key(|f| f.3);
        for (path, name, size, _) in files {
            if total <= self.limits.total_bytes {
                break;
            }
            if path == active {
                continue;
            }
            let base = name.split(".log").next().unwrap_or_default();
            self.close_scoped(&directory.join(format!("{base}.log")));
            let _ = fs::remove_file(&path);
            total = total.saturating_sub(size);
        }
    }

    #[cfg(test)]
    pub(crate) fn open_handlers(&self) -> usize {
        self.handlers.len()
    }
}

fn is_scoped(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == SCOPED_DIR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::Target;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mp-log-writer-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry(rel: &str, message: &str) -> FileEntry {
        FileEntry {
            level: crate::level::INFO,
            message: message.to_owned(),
            rel_path: PathBuf::from(rel),
            timestamp: jiff::Timestamp::from_second(1_735_689_600)
                .unwrap()
                .to_zoned_datetime(jiff::tz::TimeZone::UTC),
            correlation_id: "-".into(),
        }
    }

    fn sink(dir: &Path, limits: ScopedLimits) -> Sink {
        let settings = WriterSettings {
            log_path: dir.to_path_buf(),
            max_bytes: 0,
            backup_count: 0,
            format: LogFormat::default_for(Target::File),
        };
        Sink::with_limits(Arc::new(RwLock::new(settings)), limits)
    }

    #[test]
    fn scoped_directory_trimmed_oldest_first() {
        let dir = temp_dir("trim");
        let subs = dir.join("subscriptions");
        fs::create_dir_all(&subs).unwrap();
        for (i, name) in ["1.log", "1.log.1", "2.log", "keep.txt", "01.log"]
            .iter()
            .enumerate()
        {
            fs::write(subs.join(name), vec![b'x'; 100]).unwrap();
            let time = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + i as u64);
            fs::File::options()
                .write(true)
                .open(subs.join(name))
                .unwrap()
                .set_modified(time)
                .unwrap();
        }
        let mut sink = sink(
            &dir,
            ScopedLimits {
                max_handlers: 32,
                idle: SCOPED_LOG_IDLE,
                total_bytes: 150,
            },
        );
        sink.write(&entry("subscriptions/3.log", "new"));
        let mut names: Vec<String> = fs::read_dir(&subs)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        // 1.log、1.log.1 最旧被删；2.log + 3.log 已不超 150 字节；非数字 ID 的文件不动。
        assert_eq!(names, ["01.log", "2.log", "3.log", "keep.txt"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scoped_handlers_bounded() {
        let dir = temp_dir("handlers");
        let mut sink = sink(
            &dir,
            ScopedLimits {
                max_handlers: 2,
                idle: SCOPED_LOG_IDLE,
                total_bytes: SCOPED_LOG_TOTAL_BYTES,
            },
        );
        for id in 1..=4 {
            sink.write(&entry(&format!("subscriptions/{id}.log"), "m"));
        }
        sink.write(&entry("moviepilot.log", "main"));
        assert_eq!(sink.open_handlers(), 3);
        fs::remove_dir_all(dir).unwrap();
    }
}
