//! 将目录变化转成整理提交并处理整理历史去重（Python `app/monitor/dispatcher.py`）。
//!
//! 一个文件事件依次经过：下载临时后缀过滤、蓝光原盘归并到原盘目录（本地存储还要等原盘内没有下载
//! 临时文件）、扩展名候选判定、10 秒 TTL 去重（键含存储）、整理历史查重闸，最后交给整理准入
//! [`TransferIntake`]。历史查询失败、原盘扫描失败、整理提交失败都登记到待重试队列，由健康检查
//! 周期驱动重试；同一条目累计 [`MAX_RETRY_ATTEMPTS`] 次或队列达到 [`MAX_PENDING_RETRIES`] 条后放弃并告警。

use std::ffi::OsStr;
use std::future::Future;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use indexmap::IndexMap;
use mp_meta::identity::MediaType;
use mp_storage::{FileItem, pathutil};
use tracing::{debug, error, info, warn};

use crate::paths;
use crate::settings::SettingsProvider;
use crate::ttl::{MonotonicClock, TtlCache};

/// 历史查询失败待重试队列上限。
pub const MAX_PENDING_RETRIES: usize = 1000;
/// 单个文件的最大重试次数（按健康检查周期计）。
pub const MAX_RETRY_ATTEMPTS: i64 = 60;
/// 去重缓存容量。
pub const DEDUP_MAXSIZE: usize = 1024;
/// 去重缓存存活秒数。
pub const DEDUP_TTL: f64 = 10.0;

/// 装箱的异步结果。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 文件版本（大小、修改时间与存储文件标识，均可缺失）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FileVersion {
    /// 字节数。
    pub size: Option<i64>,
    /// 修改时间（Unix 秒）。
    pub modify_time: Option<f64>,
    /// 存储文件标识。
    pub fileid: Option<String>,
}

/// 整理历史查重闸（Python `_should_skip_by_history`）。
pub trait HistoryGate: Send + Sync {
    /// `Some(true)` 跳过整理，`Some(false)` 放行，`None` 查询失败（登记重试）。
    fn should_skip<'a>(
        &'a self,
        storage: &'a str,
        src_path: &'a str,
        version: &'a FileVersion,
    ) -> BoxFuture<'a, Option<bool>>;
}

/// 交给整理准入的一次提交（Python `TransferChain().do_transfer(fileitem=…, mtype=…)`）。
#[derive(Debug, Clone, PartialEq)]
pub struct TransferSubmission {
    /// 源文件项（蓝光原盘为以 `/` 结尾的目录）。
    pub fileitem: FileItem,
    /// 命中的目录监控配置的媒体类型。
    pub mtype: Option<MediaType>,
}

/// 整理准入（#46 的规划与准入入口）。
pub trait TransferIntake: Send + Sync {
    /// 提交一个文件；`Err` 对应 Python 整理调用抛出的异常文本。
    fn submit(&self, submission: TransferSubmission) -> BoxFuture<'_, Result<(), String>>;
}

/// 文件状态读取失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    /// 文件不存在（错误文本）。
    NotFound(String),
    /// 其他 `OSError`（含代理超时）。
    Other(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(message) | Self::Other(message) => f.write_str(message),
        }
    }
}

/// 文件状态。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FileStat {
    /// 字节数。
    pub size: u64,
    /// 修改时间（秒）。
    pub mtime: f64,
    /// 是否目录。
    pub is_dir: bool,
}

/// 经可强杀子进程访问挂载（Python `fsproxy`）。
pub trait MonitorFiles: Send + Sync {
    /// `fsproxy.stat`。
    fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<FileStat, ProbeError>>;
    /// `fsproxy.has_file_suffix`：目录树内是否有给定后缀的文件。
    fn has_file_suffix<'a>(
        &'a self,
        directory: &'a Path,
        extensions: &'a [String],
    ) -> BoxFuture<'a, Result<bool, String>>;
    /// `fsproxy.count_entries`：(文件数, 目录数)。
    fn count_entries<'a>(
        &'a self,
        directory: &'a Path,
        max_check: i64,
    ) -> BoxFuture<'a, Result<(i64, i64), String>>;
}

impl MonitorFiles for mp_fsworker::FsProxy {
    fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<FileStat, ProbeError>> {
        Box::pin(async move {
            match mp_fsworker::FsProxy::stat(self, path).await {
                Ok(info) => Ok(FileStat {
                    size: info.size,
                    mtime: info.mtime,
                    is_dir: info.is_dir,
                }),
                Err(e) if e.is_not_found() => Err(ProbeError::NotFound(e.to_string())),
                Err(e) => Err(ProbeError::Other(e.to_string())),
            }
        })
    }

    fn has_file_suffix<'a>(
        &'a self,
        directory: &'a Path,
        extensions: &'a [String],
    ) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            let refs: Vec<&str> = extensions.iter().map(String::as_str).collect();
            mp_fsworker::FsProxy::has_file_suffix(self, directory, &refs)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn count_entries<'a>(
        &'a self,
        directory: &'a Path,
        max_check: i64,
    ) -> BoxFuture<'a, Result<(i64, i64), String>> {
        Box::pin(async move {
            mp_fsworker::FsProxy::count_entries(self, directory, max_check)
                .await
                .map(|c| (c.file_count, c.dir_count))
                .map_err(|e| e.to_string())
        })
    }
}

/// 事件路径命中的目录监控媒体类型（Python `_get_monitor_media_type`）。
pub trait MediaTypeSource: Send + Sync {
    /// 嵌套配置取最具体的根目录；未配置、无匹配或类型未知时为 `None`。
    fn monitor_media_type(&self, storage: &str, event_path: &Path) -> Option<MediaType>;

    /// 事件路径是否属于不处理的目录（官方版的音乐目录）。
    fn ignored(&self, _storage: &str, _event_path: &Path) -> bool {
        false
    }
}

/// 自动重试放弃时的告警回调：(存储, 原始事件路径, 原因)。
pub type RetryAbandonedCallback = Arc<dyn Fn(&str, &Path, &str) + Send + Sync>;

/// 一个待重试条目。
#[derive(Debug, Clone, PartialEq)]
pub struct PendingRetry {
    /// 存储。
    pub storage: String,
    /// 原始事件路径（蓝光原盘重试时重新解析）。
    pub event_path: PathBuf,
    /// 文件版本；大小为空时本地文件重试前重新读取。
    pub version: FileVersion,
    /// 已消耗的重试次数。
    pub attempts: i64,
}

/// 分发器依赖。
#[derive(Clone)]
pub struct DispatcherDeps {
    /// 运行配置（扩展名与下载临时后缀）。
    pub settings: SettingsProvider,
    /// 历史查重闸。
    pub history: Arc<dyn HistoryGate>,
    /// 整理准入。
    pub admission: Arc<dyn TransferIntake>,
    /// 挂载访问。
    pub files: Arc<dyn MonitorFiles>,
    /// 目录媒体类型。
    pub media_types: Arc<dyn MediaTypeSource>,
    /// 去重缓存的单调时钟。
    pub clock: MonotonicClock,
}

/// 将监控事件分发到整理准入（Python `TransferDispatcher`）。
pub struct TransferDispatcher {
    deps: DispatcherDeps,
    all_exts_override: Mutex<Option<Vec<String>>>,
    cache: Mutex<TtlCache>,
    pending: Mutex<IndexMap<String, PendingRetry>>,
    retry_abandoned: Option<RetryAbandonedCallback>,
}

impl std::fmt::Debug for TransferDispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferDispatcher").finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 整理记录使用的源路径：蓝光原盘目录以 `/` 结尾。
#[must_use]
pub fn build_transfer_src_path(event_path: &Path, is_bluray_folder: bool) -> String {
    let posix = paths::posix(event_path);
    if is_bluray_folder {
        format!("{posix}/")
    } else {
        posix
    }
}

/// 待重试键；同一蓝光原盘的事件共享一个目录级条目。
#[must_use]
pub fn pending_key(storage: &str, event_path: &Path) -> String {
    if paths::is_bluray_sub(event_path)
        && let Some(dir) = paths::bluray_dir(event_path)
    {
        return format!("{storage}:{}/", paths::posix(&dir));
    }
    format!("{storage}:{}", paths::posix(event_path))
}

impl TransferDispatcher {
    /// 新建；`retry_abandoned` 为自动重试最终放弃时的告警回调。
    #[must_use]
    pub fn new(deps: DispatcherDeps, retry_abandoned: Option<RetryAbandonedCallback>) -> Self {
        let cache = TtlCache::new(DEDUP_MAXSIZE, DEDUP_TTL, deps.clock.clone());
        Self {
            deps,
            all_exts_override: Mutex::new(None),
            cache: Mutex::new(cache),
            pending: Mutex::new(IndexMap::new()),
            retry_abandoned,
        }
    }

    /// 固定监控扩展名（测试与兼容调用方用）；`None` 恢复为按使用时读取配置。
    pub fn set_all_exts(&self, value: Option<Vec<String>>) {
        *lock(&self.all_exts_override) = value;
    }

    /// 当前监控扩展名（媒体 + 字幕 + 音轨，或固定值）。
    #[must_use]
    pub fn all_exts(&self) -> Vec<String> {
        if let Some(fixed) = lock(&self.all_exts_override).clone() {
            return fixed;
        }
        (self.deps.settings)().all_extensions()
    }

    fn tmp_exts(&self) -> Vec<String> {
        (self.deps.settings)().download_tmpext
    }

    /// 事件路径是否需要进入整理（不是下载临时文件且扩展名受监控）。
    #[must_use]
    pub fn is_transfer_candidate_path(&self, path: &Path) -> bool {
        if paths::has_suffix_in(path, &self.tmp_exts()) {
            return false;
        }
        paths::has_suffix_in(path, &self.all_exts())
    }

    /// 当前待重试条目（按登记顺序）。
    #[must_use]
    pub fn pending(&self) -> Vec<(String, PendingRetry)> {
        lock(&self.pending)
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// 登记暂时性故障的文件待重试；重复失败累计次数，超限后放弃。
    fn register_pending(
        &self,
        storage: &str,
        event_path: &Path,
        version: FileVersion,
        reason: &str,
        count_attempt: bool,
    ) {
        let key = pending_key(storage, event_path);
        let mut abandoned: Option<String> = None;
        let existed;
        {
            let mut pending = lock(&self.pending);
            existed = pending.contains_key(&key);
            if let Some(entry) = pending.get_mut(&key) {
                if count_attempt {
                    entry.attempts += 1;
                }
                if entry.attempts >= MAX_RETRY_ATTEMPTS {
                    pending.shift_remove(&key);
                    error!("{reason}持续失败，已放弃重试: {key}");
                    abandoned = Some(format!("{reason}连续失败 {MAX_RETRY_ATTEMPTS} 次"));
                }
            } else if pending.len() >= MAX_PENDING_RETRIES {
                error!("整理重试队列已满，丢弃: {key}");
                abandoned = Some(format!("整理重试队列已达到 {MAX_PENDING_RETRIES} 条上限"));
            } else {
                pending.insert(
                    key.clone(),
                    PendingRetry {
                        storage: storage.to_owned(),
                        event_path: event_path.to_path_buf(),
                        version,
                        attempts: i64::from(count_attempt),
                    },
                );
            }
        }
        if let Some(reason) = abandoned {
            self.notify_retry_abandoned(storage, event_path, &reason);
            return;
        }
        if existed {
            return;
        }
        warn!("{reason}，已登记待重试: {key}");
    }

    fn notify_retry_abandoned(&self, storage: &str, event_path: &Path, reason: &str) {
        if let Some(callback) = &self.retry_abandoned {
            callback(storage, event_path, reason);
        }
    }

    /// 登记读取失败的监控事件待重试（挂载抖动时 `stat` 会瞬时失败，直接丢弃就是永久漏件）。
    pub fn register_unreadable(&self, storage: &str, event_path: &Path) {
        self.register_pending(
            storage,
            event_path,
            FileVersion::default(),
            "读取监控事件文件失败",
            true,
        );
    }

    fn discard_pending(&self, storage: &str, event_path: &Path) {
        lock(&self.pending).shift_remove(&pending_key(storage, event_path));
    }

    /// 清空待重试队列（监控停止或配置重载时调用）。
    pub fn clear_pending(&self) {
        let mut pending = lock(&self.pending);
        if pending.is_empty() {
            return;
        }
        debug!("清理整理重试队列，丢弃 {} 个待重试条目", pending.len());
        pending.clear();
    }

    /// 重新读取本地文件状态：`Ok(Some)` 读到、`Ok(None)` 仍读取失败、`Err(())` 文件已不存在。
    async fn resolve_file_state(&self, event_path: &Path) -> Result<Option<(i64, f64)>, ()> {
        match self.deps.files.stat(event_path).await {
            Ok(stat) => Ok(Some((
                i64::try_from(stat.size).unwrap_or(i64::MAX),
                stat.mtime,
            ))),
            Err(ProbeError::NotFound(_)) => Err(()),
            Err(ProbeError::Other(message)) => {
                debug!("重试读取文件大小失败: {} - {message}", event_path.display());
                Ok(None)
            }
        }
    }

    /// 重试待重试队列中的文件（由健康检查周期驱动；得到确定结果的条目在 [`Self::handle_file`] 中移除）。
    pub async fn retry_pending(&self) {
        let items: Vec<PendingRetry> = lock(&self.pending).values().cloned().collect();
        for item in items {
            let mut version = item.version.clone();
            if version.size.is_none() && item.storage == "local" {
                match self.resolve_file_state(&item.event_path).await {
                    Err(()) => {
                        debug!(
                            "待重试文件已不存在，放弃: {}:{}",
                            item.storage,
                            item.event_path.display()
                        );
                        self.discard_pending(&item.storage, &item.event_path);
                        continue;
                    }
                    Ok(None) => {
                        self.register_pending(
                            &item.storage,
                            &item.event_path,
                            FileVersion::default(),
                            "读取监控事件文件失败",
                            true,
                        );
                        continue;
                    }
                    Ok(Some((size, mtime))) => {
                        version.size = Some(size);
                        version.modify_time = Some(mtime);
                    }
                }
            }
            info!(
                "重试整理: {}:{}",
                item.storage,
                paths::posix(&item.event_path)
            );
            self.handle_file(&item.storage, &item.event_path, version)
                .await;
        }
    }

    /// 整理一个文件，返回是否进入了整理准入。
    #[allow(clippy::too_many_lines)]
    pub async fn handle_file(
        &self,
        storage: &str,
        event_path: &Path,
        version: FileVersion,
    ) -> bool {
        let origin_path = event_path;
        let mut event_path = pathutil::py_path(event_path);
        let mut is_bluray_folder = false;
        let tmp_exts = self.tmp_exts();
        if paths::has_suffix_in(&event_path, &tmp_exts) {
            return false;
        }
        if paths::is_bluray_sub(&event_path) {
            let Some(bluray) = paths::bluray_dir(&event_path) else {
                return false;
            };
            event_path = bluray;
            is_bluray_folder = true;
            if storage == "local" {
                match self
                    .deps
                    .files
                    .has_file_suffix(&event_path, &tmp_exts)
                    .await
                {
                    Err(e) => {
                        warn!(
                            "扫描蓝光原盘临时文件失败，延后整理: {} - {e}",
                            event_path.display()
                        );
                        self.register_pending(
                            storage,
                            origin_path,
                            version,
                            "扫描蓝光原盘临时文件失败",
                            true,
                        );
                        return false;
                    }
                    Ok(true) => {
                        self.register_pending(
                            storage,
                            origin_path,
                            version,
                            "蓝光原盘仍有下载临时文件",
                            false,
                        );
                        return false;
                    }
                    Ok(false) => {}
                }
            }
        } else if !self.is_transfer_candidate_path(&event_path) {
            return false;
        }

        // 去重键含存储，避免不同存储的同路径文件互相抑制；锁只保护「查缓存 + 写缓存」。
        let cache_key = format!("{storage}:{}", paths::posix(&event_path));
        {
            let mut cache = lock(&self.cache);
            if cache.contains(&cache_key) {
                return false;
            }
            cache.insert(&cache_key);
        }

        if self.deps.media_types.ignored(storage, &event_path) {
            debug!("音乐目录中的文件不处理：{}", event_path.display());
            self.discard_pending(storage, origin_path);
            return false;
        }

        let src_path = build_transfer_src_path(&event_path, is_bluray_folder);
        match self
            .deps
            .history
            .should_skip(storage, &src_path, &version)
            .await
        {
            None => {
                self.register_pending(storage, origin_path, version, "整理历史查询失败", true);
                return false;
            }
            Some(true) => {
                self.discard_pending(storage, origin_path);
                return false;
            }
            Some(false) => {}
        }

        if is_bluray_folder {
            info!("开始整理蓝光原盘: {}", event_path.display());
        } else {
            info!("开始整理文件: {}", event_path.display());
        }
        let name = pathutil::name(&event_path);
        let suffix = pathutil::suffix(&name);
        let extension =
            OsStr::from_bytes(suffix.as_bytes().get(1..).unwrap_or_default()).to_owned();
        let fileitem = FileItem {
            storage: Some(storage.to_owned()),
            path: Some(src_path.clone().into()),
            kind: Some(if is_bluray_folder { "dir" } else { "file" }.to_owned()),
            basename: Some(pathutil::stem(&name)),
            name: Some(name),
            extension: Some(extension),
            size: version.size,
            modify_time: version.modify_time,
            fileid: version.fileid.clone(),
            ..FileItem::default()
        };
        let mtype = self
            .deps
            .media_types
            .monitor_media_type(storage, &event_path);
        match self
            .deps
            .admission
            .submit(TransferSubmission { fileitem, mtype })
            .await
        {
            Ok(()) => {
                self.discard_pending(storage, origin_path);
                true
            }
            Err(e) => {
                error!("目录监控整理文件发生错误：{e}");
                // 去重缓存在入口已写入，整理失败必须失效，否则 TTL 窗口内的后续事件会被静默吞掉。
                lock(&self.cache).remove(&cache_key);
                self.register_pending(storage, origin_path, version, "整理执行异常", true);
                false
            }
        }
    }
}
