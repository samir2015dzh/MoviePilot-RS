//! 监听本地目录变化并等待文件写入稳定（Python `app/monitor/watcher.py`）。
//!
//! - [`WatchCore`]：一个监控线程的事件处理状态：整体移入目录的展开与延迟重扫、文件稳定性队列
//!   （连续 [`FILE_STABILITY_CHECKS`] 次采样大小与纳秒修改时间不变才派发）、长时间不稳定告警。
//!   时钟可注入，契约回放在真实临时目录上逐步驱动。
//! - [`run_loop`]：监控循环的退避重启：快速模式失败先降级为轮询，轮询模式失败按 [`RESTART_BACKOFF`]
//!   退避，单轮存活超过 [`HEALTHY_UPTIME`] 秒重置退避。
//! - [`LocalDirectoryWatcher`]：监控线程本体，底层用 `notify`（Python `watchfiles` 的底层同为 notify）：
//!   快速模式为 inotify，兼容模式为按 `poll_delay_ms` 扫描的轮询；事件按 watchfiles 的方式攒批
//!   （每 50 毫秒检查一次，没有新事件或超过 1600 毫秒即交付，1 秒无事件交付空批用于推进重扫与稳定性检查）。

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use mp_storage::pathutil;
use notify::event::{ModifyKind, RenameMode};
use notify::{EventKind, RecursiveMode, Watcher as _};
use tracing::{debug, error, info, warn};

use crate::dispatcher::{BoxFuture, MonitorFiles, ProbeError};
use crate::filter::default_filter;
use crate::paths;
use crate::settings::SettingsProvider;
use crate::snapshot::WallClock;
use crate::ttl::MonotonicClock;

/// 监控循环异常退出后的重启退避秒数。
pub const RESTART_BACKOFF: [u64; 6] = [5, 15, 30, 60, 120, 300];
/// 单次监控循环存活超过该秒数视为已恢复，重置退避。
pub const HEALTHY_UPTIME: f64 = 60.0;
/// 监控循环超过该秒数没有任何活动，判定为静默失效。
pub const STALL_TIMEOUT: f64 = 600.0;
/// 本地磁盘轮询扫描间隔（毫秒）。
pub const POLL_DELAY_LOCAL_MS: u64 = 300;
/// 网络/FUSE 挂载轮询扫描间隔（毫秒）。
pub const POLL_DELAY_NETWORK_MS: u64 = 5000;
/// 新增目录延迟重扫的默认轮次（秒）。
pub const DEFAULT_RESCAN_DELAYS: [i64; 4] = [30, 120, 600, 1800];
/// 待重扫目录队列上限。
pub const MAX_PENDING_RESCANS: usize = 100;
/// 单个重扫条目允许的连续整体扫描失败次数。
pub const MAX_RESCAN_FAILURES: i64 = 5;
/// 文件稳定性采样间隔（秒）。
pub const FILE_STABILITY_DELAY: f64 = 1.0;
/// 派发前需要连续稳定的采样次数。
pub const FILE_STABILITY_CHECKS: i64 = 2;
/// 文件持续不稳定多久后告警（秒）。
pub const FILE_STABILITY_WARNING_SECONDS: f64 = 30.0 * 60.0;

/// 底层观察到的变化类型（Python `watchfiles.Change`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Change {
    /// 新增。
    Added = 1,
    /// 修改。
    Modified = 2,
    /// 删除。
    Deleted = 3,
}

/// 一批变化：按路径（再按类型）排序、去重。
pub type ChangeSet = BTreeSet<(PathBuf, Change)>;

/// 目录文件变化事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryChangeEvent {
    /// 变化类型。
    pub change_type: Change,
    /// 变化路径（`as_posix()`）。
    pub src_path: PathBuf,
    /// 是否目录。
    pub is_directory: bool,
}

/// 目录变化回调（Python 监控门面上的 `event_handler`/`event_unreadable`/`event_unstable`/`event_stable`）。
pub trait WatchCallback: Send + Sync {
    /// 一个已稳定的文件事件；`text` 为「新增」或「修改」。
    fn event_handler(
        &self,
        event: &DirectoryChangeEvent,
        text: &str,
        event_path: &Path,
        file_size: u64,
    );
    /// 事件路径读取失败（挂载抖动与文件消失此刻无法区分，登记重试）。
    fn event_unreadable(&self, event_path: &Path);
    /// 文件长时间仍在变化。
    fn event_unstable(&self, event_path: &Path);
    /// 此前告警过的文件重新稳定。
    fn event_stable(&self, event_path: &Path);
}

/// 心跳：最近一次监控循环活动的单调时间与墙钟时间（0 为从未活动）。
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Activity {
    /// 单调时钟秒。
    pub monotonic: f64,
    /// Unix 秒。
    pub wall: f64,
}

#[derive(Debug, Clone)]
struct PendingStability {
    change_type: Change,
    path: PathBuf,
    file_size: u64,
    mtime_ns: i128,
    stable_checks: i64,
    due: f64,
    first_seen: f64,
    warning_sent: bool,
}

#[derive(Debug, Clone)]
struct PendingRescan {
    path: PathBuf,
    seen: HashSet<PathBuf>,
    round: usize,
    due: f64,
    failures: i64,
}

/// 解析 `MONITOR_RESCAN_DELAYS`（`"30,120,600,1800"`）；为空、格式错误或含非正数时回退默认值。
#[must_use]
pub fn parse_rescan_delays(raw: Option<&str>) -> Vec<i64> {
    let Some(raw) = raw.filter(|r| !py_strip(r).is_empty()) else {
        return DEFAULT_RESCAN_DELAYS.to_vec();
    };
    let parsed: Result<Vec<i64>, String> = raw
        .split(',')
        .map(py_strip)
        .filter(|p| !p.is_empty())
        .map(|p| py_int(p).ok_or_else(|| format!("invalid literal for int() with base 10: '{p}'")))
        .collect();
    match parsed {
        Ok(delays) if !delays.is_empty() && delays.iter().all(|d| *d > 0) => delays,
        Ok(_) => {
            warn!(
                "MONITOR_RESCAN_DELAYS 配置无效（{raw:?}），回退默认值 {DEFAULT_RESCAN_DELAYS:?}: 重扫延迟必须是正整数: {raw}"
            );
            DEFAULT_RESCAN_DELAYS.to_vec()
        }
        Err(e) => {
            warn!(
                "MONITOR_RESCAN_DELAYS 配置无效（{raw:?}），回退默认值 {DEFAULT_RESCAN_DELAYS:?}: {e}"
            );
            DEFAULT_RESCAN_DELAYS.to_vec()
        }
    }
}

/// Unicode 十进制数字（`Nd`）各组 0 的码位（Unicode 16.0，与 Python 3.14 的 `unicodedata` 一致）；
/// 每组为连续的 0–9。
const DECIMAL_ZEROS: [u32; 76] = [
    0x0030, 0x0660, 0x06F0, 0x07C0, 0x0966, 0x09E6, 0x0A66, 0x0AE6, 0x0B66, 0x0BE6, 0x0C66, 0x0CE6,
    0x0D66, 0x0DE6, 0x0E50, 0x0ED0, 0x0F20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80,
    0x1A90, 0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0,
    0xFF10, 0x104A0, 0x10D30, 0x10D40, 0x11066, 0x110F0, 0x11136, 0x111D0, 0x112F0, 0x11450,
    0x114D0, 0x11650, 0x116C0, 0x116D0, 0x116DA, 0x11730, 0x118E0, 0x11950, 0x11BF0, 0x11C50,
    0x11D50, 0x11DA0, 0x11F50, 0x16130, 0x16A60, 0x16AC0, 0x16B50, 0x16D70, 0x1CCF0, 0x1D7CE,
    0x1D7D8, 0x1D7E2, 0x1D7EC, 0x1D7F6, 0x1E140, 0x1E2F0, 0x1E4F0, 0x1E5F1, 0x1E950, 0x1FBF0,
];

/// Python `int` 接受的十进制数字值（任何 `Nd` 字符）。
fn decimal_value(c: char) -> Option<u32> {
    let code = u32::from(c);
    let index = DECIMAL_ZEROS.partition_point(|zero| *zero <= code);
    let zero = DECIMAL_ZEROS[index.checked_sub(1)?];
    (code - zero < 10).then_some(code - zero)
}

/// Python `str.strip()` 去掉的空白（`str.isspace`：Unicode 空白再加 `\x1c`–`\x1f`）。
fn py_strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
}

/// Python `int(text)`（十进制、可带符号、数字间允许单个下划线，接受任何 Unicode 十进制数字）。
fn py_int(text: &str) -> Option<i64> {
    let text = py_strip(text);
    let (negative, digits) = match text.chars().next() {
        Some('-') => (true, &text[1..]),
        Some('+') => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
    {
        return None;
    }
    let mut value: i64 = 0;
    for c in digits.chars().filter(|c| *c != '_') {
        let digit = decimal_value(c)?;
        value = value.checked_mul(10)?.checked_add(i64::from(digit))?;
    }
    Some(if negative { -value } else { value })
}

fn mtime_ns(meta: &fs::Metadata) -> i128 {
    i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec())
}

/// `os.path.isdir`（出错为否）。
fn is_dir(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_dir())
}

/// `os.path.exists`（出错为否，跟随符号链接）。
fn exists(path: &Path) -> bool {
    fs::metadata(path).is_ok()
}

/// `os.path.isfile`。
fn is_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

/// `directory.rglob("*")`：子孙条目（不跟随目录符号链接递归）；顶层目录读取失败时为 `Err`，
/// 更深层目录的读取错误忽略。
fn rglob(directory: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut pending = vec![(directory.to_path_buf(), true)];
    while let Some((dir, top)) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if top => return Err(e),
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                pending.push((path.clone(), false));
            }
            out.push(path);
        }
    }
    Ok(out)
}

/// 一个监控线程的事件处理状态（Python `LocalDirectoryWatcher` 中与线程无关的部分）。
pub struct WatchCore {
    watch_path: PathBuf,
    callback: Arc<dyn WatchCallback>,
    settings: SettingsProvider,
    monotonic: MonotonicClock,
    wall: WallClock,
    activity: Arc<Mutex<Activity>>,
    pending_rescans: Vec<PendingRescan>,
    pending_stability: IndexMap<PathBuf, PendingStability>,
    defer_unstable: bool,
}

impl std::fmt::Debug for WatchCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchCore")
            .field("watch_path", &self.watch_path)
            .finish_non_exhaustive()
    }
}

impl WatchCore {
    /// 新建；`defer_unstable` 为真时文件事件先进入稳定性队列（监控线程内），否则直接派发
    /// （Python 直接调用 `_handle_changes` 的兼容入口）。
    #[must_use]
    pub fn new(
        watch_path: PathBuf,
        callback: Arc<dyn WatchCallback>,
        settings: SettingsProvider,
        monotonic: MonotonicClock,
        wall: WallClock,
        defer_unstable: bool,
    ) -> Self {
        Self {
            watch_path,
            callback,
            settings,
            monotonic,
            wall,
            activity: Arc::new(Mutex::new(Activity::default())),
            pending_rescans: Vec::new(),
            pending_stability: IndexMap::new(),
            defer_unstable,
        }
    }

    /// 共享心跳。
    #[must_use]
    pub fn activity(&self) -> Arc<Mutex<Activity>> {
        self.activity.clone()
    }

    fn with_activity(mut self, activity: Arc<Mutex<Activity>>) -> Self {
        self.activity = activity;
        self
    }

    /// 记录一次监控循环活动。
    pub fn mark_activity(&self) {
        let now = Activity {
            monotonic: (self.monotonic)(),
            wall: (self.wall)(),
        };
        *self.activity.lock().unwrap_or_else(PoisonError::into_inner) = now;
    }

    /// 当前生效的重扫轮次（每次读取配置）。
    #[must_use]
    pub fn rescan_delays(&self) -> Vec<i64> {
        parse_rescan_delays(Some(&(self.settings)().rescan_delays))
    }

    /// 待重扫目录（按队列顺序）及其轮次、到期时刻、连续失败次数与已见文件数。
    #[must_use]
    pub fn pending_rescans(&self) -> Vec<(PathBuf, usize, f64, i64, usize)> {
        self.pending_rescans
            .iter()
            .map(|r| (r.path.clone(), r.round, r.due, r.failures, r.seen.len()))
            .collect()
    }

    /// 稳定性队列（按队列顺序）：路径、类型、已稳定次数、到期时刻、是否已告警。
    #[must_use]
    pub fn pending_stability(&self) -> Vec<(PathBuf, Change, i64, f64, bool)> {
        self.pending_stability
            .values()
            .map(|p| {
                (
                    p.path.clone(),
                    p.change_type,
                    p.stable_checks,
                    p.due,
                    p.warning_sent,
                )
            })
            .collect()
    }

    fn is_download_temporary_file(&self, path: &Path) -> bool {
        paths::has_suffix_in(path, &(self.settings)().download_tmpext)
    }

    /// 处理一批原始变化：展开整体移入的目录后派发。
    pub fn handle_changes(&mut self, changes: &ChangeSet) {
        let expanded = self.expand_added_directories(changes);
        self.dispatch_changes(&expanded, None);
    }

    /// 逐个派发变化；`defer` 为 `None` 时按构造参数决定是否先进入稳定性队列。
    pub fn dispatch_changes(&mut self, changes: &ChangeSet, defer: Option<bool>) {
        let defer = defer.unwrap_or(self.defer_unstable);
        // Python 按路径字符串排序（码点序即 UTF-8 字节序），与 `PathBuf` 的按组件排序不同。
        let mut ordered: Vec<&(PathBuf, Change)> = changes.iter().collect();
        ordered.sort_by(|a, b| a.0.as_os_str().as_bytes().cmp(b.0.as_os_str().as_bytes()));
        for (path, change) in ordered {
            self.mark_activity();
            if !matches!(change, Change::Added | Change::Modified) {
                continue;
            }
            if self.is_download_temporary_file(path) {
                continue;
            }
            let Some(event) = build_event(*change, path) else {
                self.callback.event_unreadable(path);
                continue;
            };
            if event.is_directory {
                continue;
            }
            let Ok(meta) = fs::metadata(path) else {
                debug!("读取目录监控文件大小失败: {}", path.display());
                self.callback.event_unreadable(path);
                continue;
            };
            if defer {
                self.queue_stability_event(*change, path, meta.len());
                continue;
            }
            let text = if *change == Change::Modified {
                "修改"
            } else {
                "新增"
            };
            self.callback.event_handler(&event, text, path, meta.len());
        }
    }

    fn queue_stability_event(&mut self, change: Change, path: &Path, file_size: u64) {
        let now = (self.monotonic)();
        let mtime = match fs::metadata(path) {
            Ok(meta) => mtime_ns(&meta),
            Err(e) => {
                debug!("登记文件稳定性时读取文件失败: {} - {e}", path.display());
                self.callback.event_unreadable(path);
                return;
            }
        };
        if let Some(existing) = self.pending_stability.get_mut(path) {
            // 先收到 added、后收到 modified 时保留 added。
            if existing.change_type != Change::Added {
                existing.change_type = change;
            }
            if existing.file_size != file_size || existing.mtime_ns != mtime {
                existing.stable_checks = 0;
            }
            existing.file_size = file_size;
            existing.mtime_ns = mtime;
            existing.due = now + FILE_STABILITY_DELAY;
            return;
        }
        self.pending_stability.insert(
            path.to_path_buf(),
            PendingStability {
                change_type: change,
                path: path.to_path_buf(),
                file_size,
                mtime_ns: mtime,
                stable_checks: 0,
                due: now + FILE_STABILITY_DELAY,
                first_seen: now,
                warning_sent: false,
            },
        );
    }

    /// 处理到期的稳定性检查，连续稳定后派发。
    pub fn process_pending_stability(&mut self) {
        if self.pending_stability.is_empty() {
            return;
        }
        let now = (self.monotonic)();
        let due: Vec<PathBuf> = self
            .pending_stability
            .iter()
            .filter(|(_, item)| item.due <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in due {
            let Some(mut item) = self.pending_stability.shift_remove(&key) else {
                continue;
            };
            let path = item.path.clone();
            if self.is_download_temporary_file(&path) {
                continue;
            }
            if !item.warning_sent && now - item.first_seen >= FILE_STABILITY_WARNING_SECONDS {
                self.callback.event_unstable(&path);
                item.warning_sent = true;
            }
            if !exists(&path) || is_dir(&path) {
                self.callback.event_unreadable(&path);
                continue;
            }
            let meta = match fs::metadata(&path) {
                Ok(meta) => meta,
                Err(e) => {
                    debug!("文件稳定性检查读取失败: {} - {e}", path.display());
                    self.callback.event_unreadable(&path);
                    continue;
                }
            };
            let (size, mtime) = (meta.len(), mtime_ns(&meta));
            if size != item.file_size || mtime != item.mtime_ns {
                item.file_size = size;
                item.mtime_ns = mtime;
                item.stable_checks = 0;
            } else {
                item.stable_checks += 1;
            }
            if item.stable_checks < FILE_STABILITY_CHECKS {
                item.due = now + FILE_STABILITY_DELAY;
                self.pending_stability.insert(key, item);
                continue;
            }
            if item.warning_sent {
                self.callback.event_stable(&path);
            }
            let mut single = ChangeSet::new();
            single.insert((key, item.change_type));
            self.dispatch_changes(&single, Some(false));
        }
    }

    /// 将整体移入的新增目录展开为内部文件事件，并为顶层新增目录安排延迟重扫。
    pub fn expand_added_directories(&mut self, changes: &ChangeSet) -> ChangeSet {
        let mut expanded = changes.clone();
        let added_dirs: Vec<PathBuf> = changes
            .iter()
            .filter(|(_, c)| *c == Change::Added)
            .map(|(p, _)| p.clone())
            .collect();
        for (path, change) in changes {
            if *change != Change::Added || !is_dir(path) {
                continue;
            }
            let (nested, _, _) = self.collect_directory_files(path, &HashSet::new());
            for nested_path in &nested {
                expanded.insert((nested_path.clone(), Change::Added));
            }
            if paths::is_descendant_of_any(path, &added_dirs) {
                continue;
            }
            self.schedule_rescan(path, nested);
        }
        expanded
    }

    /// 收集目录内需要处理的文件：(文件集合, 目录已不存在, 整体扫描失败)。
    #[must_use]
    pub fn collect_directory_files(
        &self,
        directory: &Path,
        exclude: &HashSet<PathBuf>,
    ) -> (HashSet<PathBuf>, bool, bool) {
        let mut collected = HashSet::new();
        if !is_dir(directory) {
            return (collected, true, false);
        }
        let entries = match rglob(directory) {
            Ok(entries) => entries,
            Err(e) => {
                debug!("扫描新增目录失败: {} - {e}", directory.display());
                return (collected, false, true);
            }
        };
        for nested in entries {
            if !is_file(&nested) {
                continue;
            }
            let nested = pathutil::py_path(&nested);
            if exclude.contains(&nested) {
                continue;
            }
            if default_filter(&nested.to_string_lossy()) {
                collected.insert(nested);
            }
        }
        (collected, false, false)
    }

    fn schedule_rescan(&mut self, directory: &Path, seen: HashSet<PathBuf>) {
        let delays = self.rescan_delays();
        let Some(first) = delays.first() else {
            return;
        };
        if self.pending_rescans.iter().any(|r| r.path == directory) {
            debug!(
                "目录已在待重扫队列中，跳过重复登记: {}",
                directory.display()
            );
            return;
        }
        let pending: Vec<PathBuf> = self
            .pending_rescans
            .iter()
            .map(|r| r.path.clone())
            .collect();
        if paths::is_descendant_of_any(directory, &pending) {
            debug!(
                "目录的祖先已在待重扫队列中，跳过重复登记: {}",
                directory.display()
            );
            return;
        }
        if self.pending_rescans.len() >= MAX_PENDING_RESCANS {
            warn!(
                "新增目录重扫队列已满（上限 {MAX_PENDING_RESCANS}），跳过登记: {}",
                directory.display()
            );
            return;
        }
        #[allow(clippy::cast_precision_loss)]
        let due = (self.monotonic)() + *first as f64;
        self.pending_rescans.push(PendingRescan {
            path: directory.to_path_buf(),
            seen,
            round: 0,
            due,
            failures: 0,
        });
    }

    /// 对到期的新增目录做延迟重扫，补回首次展开时尚不可见的文件。
    pub fn process_pending_rescans(&mut self) {
        if self.pending_rescans.is_empty() {
            return;
        }
        let now = (self.monotonic)();
        if !self.pending_rescans.iter().any(|r| r.due <= now) {
            return;
        }
        let (due, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending_rescans)
            .into_iter()
            .partition(|r| r.due <= now);
        self.pending_rescans = rest;
        for mut item in due {
            let (new_paths, missing, failed) = self.collect_directory_files(&item.path, &item.seen);
            if missing {
                debug!("待重扫目录已不存在，结束重扫: {}", item.path.display());
                continue;
            }
            if failed {
                item.failures += 1;
                if item.failures >= MAX_RESCAN_FAILURES {
                    warn!(
                        "目录延迟重扫连续失败 {} 次，放弃重扫: {}",
                        item.failures,
                        item.path.display()
                    );
                    continue;
                }
                debug!(
                    "目录延迟重扫本轮扫描失败（第 {} 次），不消耗轮次，稍后重试: {}",
                    item.failures,
                    item.path.display()
                );
                self.pending_rescans.push(item);
                continue;
            }
            item.failures = 0;
            if !new_paths.is_empty() {
                info!(
                    "新增目录延迟重扫发现 {} 个此前不可见的文件: {}",
                    new_paths.len(),
                    item.path.display()
                );
                let changes: ChangeSet = new_paths
                    .iter()
                    .map(|p| (p.clone(), Change::Added))
                    .collect();
                self.dispatch_changes(&changes, None);
                item.seen.extend(new_paths);
            }
            let delays = self.rescan_delays();
            let next = item.round + 1;
            if next < delays.len() {
                item.round = next;
                #[allow(clippy::cast_precision_loss)]
                {
                    item.due = now + delays[next] as f64;
                }
                self.pending_rescans.push(item);
            }
        }
    }
}

/// 构建事件：路径已不存在时为 `None`。
fn build_event(change: Change, path: &Path) -> Option<DirectoryChangeEvent> {
    let directory = is_dir(path);
    if !exists(path) {
        return None;
    }
    Some(DirectoryChangeEvent {
        change_type: change,
        src_path: pathutil::py_path(path),
        is_directory: directory,
    })
}

/// 停止信号（Python `threading.Event`）。
#[derive(Debug, Default)]
pub struct StopSignal {
    flag: Mutex<bool>,
    condvar: Condvar,
}

/// 可等待的停止信号（[`run_loop`] 的退避等待；契约回放注入替身）。
pub trait StopWait {
    /// 是否已请求停止。
    fn is_set(&self) -> bool;
    /// 最多等待 `seconds` 秒，期间收到停止请求时返回真。
    fn wait(&self, seconds: u64) -> bool;
}

impl StopSignal {
    /// 请求停止。
    pub fn set(&self) {
        *self.flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.condvar.notify_all();
    }

    /// 清除停止请求。
    pub fn clear(&self) {
        *self.flag.lock().unwrap_or_else(PoisonError::into_inner) = false;
    }
}

impl StopWait for StopSignal {
    fn is_set(&self) -> bool {
        *self.flag.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait(&self, seconds: u64) -> bool {
        let guard = self.flag.lock().unwrap_or_else(PoisonError::into_inner);
        let (guard, _) = self
            .condvar
            .wait_timeout_while(guard, Duration::from_secs(seconds), |set| !*set)
            .unwrap_or_else(PoisonError::into_inner);
        *guard
    }
}

/// 监控循环的退避重启（Python `_run`）。
///
/// `run_watch(force_polling)` 执行一次监控循环：正常返回表示收到停止信号，`Err` 为循环异常。
pub fn run_loop(
    watch_path: &Path,
    initial_force_polling: Option<bool>,
    stop: &dyn StopWait,
    monotonic: &MonotonicClock,
    restart_count: &AtomicU64,
    mark_activity: &dyn Fn(),
    run_watch: &mut dyn FnMut(Option<bool>) -> Result<(), String>,
) {
    let mut force_polling = initial_force_polling;
    let mut attempt = 0_usize;
    while !stop.is_set() {
        let started = monotonic();
        mark_activity();
        let Err(err) = run_watch(force_polling) else {
            return;
        };
        if stop.is_set() {
            return;
        }
        error!("本地目录监控异常: {} - {err}", watch_path.display());
        if force_polling != Some(true) {
            warn!(
                "快速模式监控 {} 失败，将自动切换到兼容模式: {err}",
                watch_path.display()
            );
            force_polling = Some(true);
            continue;
        }
        if monotonic() - started >= HEALTHY_UPTIME {
            attempt = 0;
        }
        let delay = RESTART_BACKOFF[attempt.min(RESTART_BACKOFF.len() - 1)];
        attempt += 1;
        let count = restart_count.fetch_add(1, Ordering::SeqCst) + 1;
        error!(
            "本地目录监控发生错误，{delay} 秒后自动重启（累计第 {count} 次）: {} - {err}",
            watch_path.display()
        );
        if stop.wait(delay) {
            return;
        }
    }
}

/// 把 notify 事件转成变化（与 watchfiles 相同：重命名的源端为删除、目标端为新增，访问事件忽略）。
#[must_use]
pub fn changes_from_event(event: &notify::Event) -> Vec<(PathBuf, Change)> {
    let mut out = Vec::new();
    let mut push = |path: &PathBuf, change: Change| {
        out.push((pathutil::py_path(path), change));
    };
    match event.kind {
        EventKind::Create(_) => event.paths.iter().for_each(|p| push(p, Change::Added)),
        EventKind::Remove(_) => event.paths.iter().for_each(|p| push(p, Change::Deleted)),
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
            event.paths.iter().for_each(|p| push(p, Change::Deleted));
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
            event.paths.iter().for_each(|p| push(p, Change::Added));
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
            if let Some(from) = event.paths.first() {
                push(from, Change::Deleted);
            }
            if let Some(to) = event.paths.get(1) {
                push(to, Change::Added);
            }
        }
        EventKind::Modify(ModifyKind::Name(_)) => {
            for path in &event.paths {
                let change = if path.exists() {
                    Change::Added
                } else {
                    Change::Deleted
                };
                push(path, change);
            }
        }
        EventKind::Modify(_) => event.paths.iter().for_each(|p| push(p, Change::Modified)),
        EventKind::Access(_) | EventKind::Any | EventKind::Other => {}
    }
    out
}

/// 一次攒批的结果。
enum Batch {
    Changes(ChangeSet),
    Stop,
}

const STEP: Duration = Duration::from_millis(50);
const DEBOUNCE: Duration = Duration::from_millis(1600);
const RUST_TIMEOUT: Duration = Duration::from_secs(1);

fn collect_batch(
    rx: &Receiver<notify::Result<notify::Event>>,
    stop: &StopSignal,
    overflowed: &AtomicBool,
) -> Result<Batch, String> {
    let start = Instant::now();
    let mut changes = ChangeSet::new();
    let mut last_len = 0;
    loop {
        let mut receive = |event: notify::Result<notify::Event>| -> Result<(), String> {
            let event = event.map_err(|e| format!("error in underlying watcher: {e}"))?;
            if event.need_rescan() {
                warn!("目录监控事件队列溢出，部分变化没有收到，稍后补扫");
                overflowed.store(true, Ordering::SeqCst);
            }
            for (path, change) in changes_from_event(&event) {
                if default_filter(&path.to_string_lossy()) {
                    changes.insert((path, change));
                }
            }
            Ok(())
        };
        match rx.recv_timeout(STEP) {
            Ok(event) => {
                receive(event)?;
                while let Ok(event) = rx.try_recv() {
                    receive(event)?;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err("监控事件通道已关闭".to_owned()),
        }
        if stop.is_set() {
            return Ok(Batch::Stop);
        }
        if changes.is_empty() {
            if start.elapsed() > RUST_TIMEOUT {
                return Ok(Batch::Changes(changes));
            }
        } else {
            if changes.len() == last_len || start.elapsed() > DEBOUNCE {
                return Ok(Batch::Changes(changes));
            }
            last_len = changes.len();
        }
    }
}

/// 执行一次 notify 监控循环（Python `_run_watch`）。
fn run_watch(
    core: &mut WatchCore,
    stop: &StopSignal,
    force_polling: Option<bool>,
    poll_delay_ms: u64,
    overflowed: &AtomicBool,
) -> Result<(), String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let mut watcher: Box<dyn notify::Watcher> = if force_polling == Some(true) {
        let config = notify::Config::default()
            .with_poll_interval(Duration::from_millis(poll_delay_ms))
            .with_compare_contents(false);
        Box::new(notify::PollWatcher::new(tx, config).map_err(|e| e.to_string())?)
    } else {
        Box::new(
            notify::RecommendedWatcher::new(tx, notify::Config::default())
                .map_err(|e| e.to_string())?,
        )
    };
    watcher
        .watch(&core.watch_path, RecursiveMode::Recursive)
        .map_err(|e| e.to_string())?;
    loop {
        let batch = collect_batch(&rx, stop, overflowed)?;
        core.mark_activity();
        let Batch::Changes(changes) = batch else {
            return Ok(());
        };
        if stop.is_set() {
            return Ok(());
        }
        // 空转周期也要推进延迟重扫与稳定性检查。
        core.process_pending_rescans();
        core.process_pending_stability();
        if changes.is_empty() {
            continue;
        }
        core.handle_changes(&changes);
        core.mark_activity();
    }
}

/// 启动失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    /// 路径不存在（Python `FileNotFoundError`）。
    NotFound(String),
    /// 路径不是目录（Python `NotADirectoryError`）。
    NotADirectory(String),
    /// 其他错误。
    Other(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(m) | Self::NotADirectory(m) | Self::Other(m) => f.write_str(m),
        }
    }
}

/// 一个本地目录监控（[`LocalDirectoryWatcher`] 或测试替身）。
pub trait WatcherHandle: Send + Sync {
    /// 监控目录。
    fn watch_path(&self) -> &Path;
    /// 监控模式（`Some(true)` 为强制轮询）。
    fn force_polling(&self) -> Option<bool>;
    /// 轮询扫描间隔（毫秒）。
    fn poll_delay_ms(&self) -> u64;
    /// 累计自动重启次数。
    fn restart_count(&self) -> u64;
    /// 最近一次活动的墙钟时间（从未活动为 0）。
    fn last_activity_time(&self) -> f64;
    /// 上次询问之后系统是否丢过变化通知。
    fn take_overflow(&self) -> bool {
        false
    }
    /// 监控线程是否存活。
    fn is_alive(&self) -> bool;
    /// 是否静默失效（存活但长时间无任何活动）。
    fn is_stalled(&self) -> bool;
    /// 请求停止。
    fn stop(&self);
    /// 最多等待 `timeout` 让线程退出。
    fn join(&self, timeout: Duration) -> BoxFuture<'_, ()>;
}

/// 创建并启动本地目录监控（Python `LocalDirectoryWatcher(...).start()`）。
pub trait WatcherFactory: Send + Sync {
    /// 启动一个监控。
    fn start(
        &self,
        mon_path: PathBuf,
        callback: Arc<dyn WatchCallback>,
        force_polling: Option<bool>,
        poll_delay_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Arc<dyn WatcherHandle>, StartError>>;
}

/// 基于 notify 的本地目录监控线程（Python `LocalDirectoryWatcher`）。
pub struct LocalDirectoryWatcher {
    watch_path: PathBuf,
    callback: Arc<dyn WatchCallback>,
    force_polling: Option<bool>,
    poll_delay_ms: u64,
    settings: SettingsProvider,
    monotonic: MonotonicClock,
    wall: WallClock,
    stop: Arc<StopSignal>,
    thread: Mutex<Option<JoinHandle<()>>>,
    activity: Arc<Mutex<Activity>>,
    restart_count: Arc<AtomicU64>,
    overflowed: Arc<AtomicBool>,
}

impl std::fmt::Debug for LocalDirectoryWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalDirectoryWatcher")
            .field("watch_path", &self.watch_path)
            .field("force_polling", &self.force_polling)
            .finish_non_exhaustive()
    }
}

impl LocalDirectoryWatcher {
    /// 新建（尚未启动）；`poll_delay_ms` 缺省为本地磁盘的 [`POLL_DELAY_LOCAL_MS`]。
    #[must_use]
    pub fn new(
        watch_path: PathBuf,
        callback: Arc<dyn WatchCallback>,
        force_polling: Option<bool>,
        poll_delay_ms: Option<u64>,
        settings: SettingsProvider,
        monotonic: MonotonicClock,
        wall: WallClock,
    ) -> Self {
        Self {
            watch_path,
            callback,
            force_polling,
            poll_delay_ms: poll_delay_ms
                .filter(|d| *d > 0)
                .unwrap_or(POLL_DELAY_LOCAL_MS),
            settings,
            monotonic,
            wall,
            stop: Arc::new(StopSignal::default()),
            thread: Mutex::new(None),
            activity: Arc::new(Mutex::new(Activity::default())),
            restart_count: Arc::new(AtomicU64::new(0)),
            overflowed: Arc::default(),
        }
    }

    /// 启动监控线程；路径经可强杀子进程检查（挂载挂死时超时报错，由上层转入隔离）。
    pub async fn start(&self, files: &dyn MonitorFiles) -> Result<(), StartError> {
        let stat = files.stat(&self.watch_path).await.map_err(|e| match e {
            ProbeError::NotFound(message) => StartError::NotFound(message),
            ProbeError::Other(message) => StartError::Other(message),
        })?;
        if !stat.is_dir {
            return Err(StartError::NotADirectory(format!(
                "监控路径不是目录: {}",
                self.watch_path.display()
            )));
        }
        if WatcherHandle::is_alive(self) {
            info!("本地目录监控已在运行中: {}", self.watch_path.display());
            return Ok(());
        }
        self.stop.clear();
        let core = WatchCore::new(
            self.watch_path.clone(),
            self.callback.clone(),
            self.settings.clone(),
            self.monotonic.clone(),
            self.wall.clone(),
            true,
        )
        .with_activity(self.activity.clone());
        core.mark_activity();
        let stop = self.stop.clone();
        let monotonic = self.monotonic.clone();
        let restart_count = self.restart_count.clone();
        let overflowed = self.overflowed.clone();
        let force_polling = self.force_polling;
        let poll_delay_ms = self.poll_delay_ms;
        let watch_path = self.watch_path.clone();
        let name = format!(
            "MoviePilot-DirectoryWatcher-{}",
            pathutil::name(&self.watch_path).to_string_lossy()
        );
        let handle = std::thread::Builder::new()
            .name(name)
            .spawn(move || {
                let mut core = core;
                let activity = core.activity();
                let mono = monotonic.clone();
                let wall = core.wall.clone();
                let mark = move || {
                    *activity.lock().unwrap_or_else(PoisonError::into_inner) = Activity {
                        monotonic: mono(),
                        wall: wall(),
                    };
                };
                run_loop(
                    &watch_path,
                    force_polling,
                    stop.as_ref(),
                    &monotonic,
                    &restart_count,
                    &mark,
                    &mut |polling| run_watch(&mut core, &stop, polling, poll_delay_ms, &overflowed),
                );
            })
            .map_err(|e| StartError::Other(e.to_string()))?;
        *self.thread.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
        Ok(())
    }
}

impl WatcherHandle for LocalDirectoryWatcher {
    fn watch_path(&self) -> &Path {
        &self.watch_path
    }

    fn force_polling(&self) -> Option<bool> {
        self.force_polling
    }

    fn poll_delay_ms(&self) -> u64 {
        self.poll_delay_ms
    }

    fn restart_count(&self) -> u64 {
        self.restart_count.load(Ordering::SeqCst)
    }

    fn last_activity_time(&self) -> f64 {
        self.activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .wall
    }

    fn take_overflow(&self) -> bool {
        self.overflowed.swap(false, Ordering::SeqCst)
    }

    fn is_alive(&self) -> bool {
        self.thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|t| !t.is_finished())
    }

    fn is_stalled(&self) -> bool {
        if self.stop.is_set() || !WatcherHandle::is_alive(self) {
            return false;
        }
        let last = self
            .activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .monotonic;
        if last == 0.0 {
            return false;
        }
        (self.monotonic)() - last > STALL_TIMEOUT
    }

    fn stop(&self) {
        self.stop.set();
    }

    fn join(&self, timeout: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let deadline = tokio::time::Instant::now() + timeout;
            while WatcherHandle::is_alive(self) && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
    }
}

/// 创建 [`LocalDirectoryWatcher`] 的工厂。
pub struct NotifyWatcherFactory {
    files: Arc<dyn MonitorFiles>,
    settings: SettingsProvider,
    monotonic: MonotonicClock,
    wall: WallClock,
}

impl std::fmt::Debug for NotifyWatcherFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotifyWatcherFactory")
            .finish_non_exhaustive()
    }
}

impl NotifyWatcherFactory {
    /// 新建。
    #[must_use]
    pub fn new(
        files: Arc<dyn MonitorFiles>,
        settings: SettingsProvider,
        monotonic: MonotonicClock,
        wall: WallClock,
    ) -> Self {
        Self {
            files,
            settings,
            monotonic,
            wall,
        }
    }
}

impl WatcherFactory for NotifyWatcherFactory {
    fn start(
        &self,
        mon_path: PathBuf,
        callback: Arc<dyn WatchCallback>,
        force_polling: Option<bool>,
        poll_delay_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Arc<dyn WatcherHandle>, StartError>> {
        Box::pin(async move {
            let watcher = LocalDirectoryWatcher::new(
                mon_path,
                callback,
                force_polling,
                poll_delay_ms,
                self.settings.clone(),
                self.monotonic.clone(),
                self.wall.clone(),
            );
            watcher.start(self.files.as_ref()).await?;
            Ok(Arc::new(watcher) as Arc<dyn WatcherHandle>)
        })
    }
}
