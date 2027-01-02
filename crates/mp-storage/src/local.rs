//! 本地存储（Python `app/modules/filemanager/storages/local.py` 的 `LocalStorage`）。
//!
//! 文件状态经 [`FsProxy`] 读取（挂载挂死时超时报错而不是永久阻塞）；复制先写同目录隐藏中间文件
//! `.{目标名}.{随机标识}.mp-partial`，完成后原子替换目标，目标已有内容在替换前保留。
//!
//! 随机标识、时钟、文件名上限、写时复制克隆与 `os.replace` 都可通过 [`LocalHooks`] 替换，契约测试用它
//! 复现 Python 版在固定标识与时钟下的结果。

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use mp_fsworker::pystr::PyStr;
use mp_fsworker::{CopyOutcome, FsError, FsProxy, StatInfo};
use mp_runtime::progress::ProgressStore;
use tracing::{debug, error, info, warn};

use crate::base::{StorageBase, StorageError, StorageResult};
use crate::fileitem::{FileItem, LOCAL, StorageUsage};
use crate::pathutil;
use crate::progress::{Percent, TransferProgress, TransferStops, transfer_process};
use crate::system::{self, ReflinkFn};

/// 本地存储支持的整理方式。
pub const TRANSTYPE: &[(&str, &str)] = &[
    ("copy", "复制"),
    ("move", "移动"),
    ("link", "硬链接"),
    ("softlink", "软链接"),
    ("reflink", "引用链接"),
];
/// 中间文件后缀。
pub const PARTIAL_SUFFIX: &str = ".mp-partial";
/// 悬空软链接修复使用的暂存后缀。
pub const STAGED_LINK_SUFFIX: &str = ".mp";
/// 文件系统未报告文件名上限时的默认字节预算。
pub const DEFAULT_NAME_MAX: u64 = 255;
/// 中间文件过期阈值（秒）。
pub const PARTIAL_STALE_SECONDS: f64 = 86_400.0;
/// 中间文件这么久（秒）没有变化、又没有进程占着时，是被打断的复制留下的。
pub const PARTIAL_ORPHAN_SECONDS: f64 = 60.0;
/// 复制块大小（10 MiB）。
pub const CHUNK_SIZE: u64 = 10 * 1024 * 1024;
/// `ENAMETOOLONG`。
const ENAMETOOLONG: i32 = 36;
/// `ENOTDIR`。
const ENOTDIR: i32 = 20;

/// 运行期设置（每次调用实时读取）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalSettings {
    /// 复制时是否优先尝试写时复制（`TRANSFER_COPY_TRY_REFLINK`）。
    pub transfer_copy_try_reflink: bool,
}

impl LocalSettings {
    /// 从系统设置读取。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            transfer_copy_try_reflink: settings.transfer_copy_try_reflink,
        }
    }
}

impl Default for LocalSettings {
    fn default() -> Self {
        Self {
            transfer_copy_try_reflink: true,
        }
    }
}

/// `os.replace` 的实现。
pub type ReplaceFn = Arc<dyn Fn(&Path, &Path) -> io::Result<()> + Send + Sync>;

/// 把文件与所在目录的改名落到磁盘的实现。
pub type SyncFn = Arc<dyn Fn(&Path) -> io::Result<()> + Send + Sync>;

/// 可替换的外部依赖。
#[derive(Clone)]
pub struct LocalHooks {
    /// 随机标识（32 位小写十六进制，Python `uuid.uuid4().hex`）。
    pub token: Arc<dyn Fn() -> String + Send + Sync>,
    /// 当前 Unix 秒（Python `time.time()`）。
    pub clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// 固定的文件名上限；为空时查询文件系统。
    pub name_max: Option<u64>,
    /// 写时复制克隆。
    pub reflink: ReflinkFn,
    /// `os.replace`。
    pub replace: ReplaceFn,
    /// 把写好的文件落到磁盘。
    pub sync: SyncFn,
}

impl std::fmt::Debug for LocalHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalHooks")
            .field("name_max", &self.name_max)
            .finish_non_exhaustive()
    }
}

/// `uuid.uuid4().hex`。
#[must_use]
pub fn random_token() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        bytes = nanos.to_le_bytes();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

impl Default for LocalHooks {
    fn default() -> Self {
        Self {
            token: Arc::new(random_token),
            clock: Arc::new(now_seconds),
            name_max: None,
            reflink: system::default_reflink(),
            replace: Arc::new(|src, dst| fs::rename(src, dst)),
            sync: Arc::new(sync_file),
        }
    }
}

/// 本地存储。
#[derive(Clone)]
pub struct LocalStorage {
    fs: Arc<FsProxy>,
    settings: Arc<dyn Fn() -> LocalSettings + Send + Sync>,
    progress: ProgressStore,
    stops: TransferStops,
    hooks: LocalHooks,
}

impl std::fmt::Debug for LocalStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalStorage")
            .field("fs", &self.fs)
            .field("hooks", &self.hooks)
            .finish_non_exhaustive()
    }
}

fn is_missing(error: &FsError) -> bool {
    matches!(error.errno(), 2 | ENOTDIR)
}

fn os_path(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes))
}

/// `stat` 的 `st_mtime`（秒 + 纳秒 * 1e-9）。
#[allow(clippy::cast_precision_loss)]
fn st_mtime(meta: &fs::Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    meta.mtime() as f64 + meta.mtime_nsec() as f64 * 1e-9
}

/// `stat` 的 `st_ctime`：内容、时间戳或名字最近一次变化的时刻，复制时把 `mtime` 设成源文件的也不影响它。
#[allow(clippy::cast_precision_loss)]
fn st_ctime(meta: &fs::Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    meta.ctime() as f64 + meta.ctime_nsec() as f64 * 1e-9
}

/// 没有进程在写这个文件；打不开或文件系统不支持锁时按还在写算。
fn unlocked(path: &Path) -> bool {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .is_ok_and(|file| file.try_lock().is_ok())
}

/// 在阻塞线程池执行（文件系统调用可能在网络挂载上阻塞）。
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(f).await {
        Ok(value) => value,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

impl LocalStorage {
    /// 构造；`settings` 每次调用实时读取。
    #[must_use]
    pub fn new(
        fs: Arc<FsProxy>,
        settings: Arc<dyn Fn() -> LocalSettings + Send + Sync>,
        progress: ProgressStore,
        stops: TransferStops,
    ) -> Self {
        Self {
            fs,
            settings,
            progress,
            stops,
            hooks: LocalHooks::default(),
        }
    }

    /// 替换外部依赖。
    #[must_use]
    pub fn with_hooks(mut self, hooks: LocalHooks) -> Self {
        self.hooks = hooks;
        self
    }

    /// 文件系统代理。
    #[must_use]
    pub fn fs(&self) -> &Arc<FsProxy> {
        &self.fs
    }

    /// 整理停止请求。
    #[must_use]
    pub fn stops(&self) -> &TransferStops {
        &self.stops
    }

    /// 存储可用（固定为真）。
    #[must_use]
    pub fn check(&self) -> bool {
        true
    }

    /// 支持的整理方式。
    #[must_use]
    pub fn support_transtype(&self) -> &'static [(&'static str, &'static str)] {
        TRANSTYPE
    }

    fn token(&self) -> String {
        (self.hooks.token)()
    }

    fn file_item(path: &Path, info: &StatInfo) -> FileItem {
        let name = pathutil::name(path.as_os_str());
        let suffix = pathutil::suffix(&name);
        FileItem {
            storage: Some(LOCAL.to_owned()),
            kind: Some("file".to_owned()),
            path: Some(path.as_os_str().to_owned()),
            basename: Some(pathutil::stem(&name)),
            extension: Some(
                OsStr::from_bytes(suffix.as_bytes().get(1..).unwrap_or_default()).to_owned(),
            ),
            name: Some(name),
            size: Some(i64::try_from(info.size).unwrap_or(i64::MAX)),
            modify_time: Some(info.mtime),
            modify_time_ns: info.mtime_ns.and_then(|v| i64::try_from(v).ok()),
            change_time_ns: info.ctime_ns.and_then(|v| i64::try_from(v).ok()),
            fileid: (info.ino != 0).then(|| format!("{}:{}", info.dev, info.ino)),
            ..FileItem::default()
        }
    }

    async fn get_fileitem(&self, path: &Path) -> Result<FileItem, FsError> {
        let info = self.fs.stat(path).await?;
        Ok(Self::file_item(path, &info))
    }

    async fn get_diritem(&self, path: &Path) -> Result<FileItem, FsError> {
        let info = self.fs.stat(path).await?;
        let name = pathutil::name(path.as_os_str());
        let mut full = path.as_os_str().as_bytes().to_vec();
        full.push(b'/');
        Ok(FileItem {
            storage: Some(LOCAL.to_owned()),
            kind: Some("dir".to_owned()),
            path: Some(OsString::from_vec(full)),
            basename: Some(pathutil::stem(&name)),
            name: Some(name),
            modify_time: Some(info.mtime),
            ..FileItem::default()
        })
    }

    async fn stat_subitem(&self, path: &Path, is_file: bool) -> StorageResult<Option<FileItem>> {
        let result = if is_file {
            self.get_fileitem(path).await
        } else {
            self.get_diritem(path).await
        };
        match result {
            Ok(item) => Ok(Some(item)),
            Err(e) if is_missing(&e) => {
                debug!("【本地】列举期间子项已不存在，跳过：{}", path.display());
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// 列举直接子目录和文件（目录在前），文件路径则返回该文件自身；路径不存在时为空。
    pub async fn list(&self, item: &FileItem) -> StorageResult<Vec<FileItem>> {
        let raw = item.path_os().as_bytes();
        let path = if raw.is_empty() || raw == b"/" {
            b"/".to_vec()
        } else if raw.starts_with(b"/") {
            raw.to_vec()
        } else {
            let mut p = b"/".to_vec();
            p.extend_from_slice(raw);
            p
        };
        let path = pathutil::py_path(OsStr::from_bytes(&path));
        let info = match self.fs.stat(&path).await {
            Ok(info) => info,
            Err(e) if is_missing(&e) => {
                warn!("【本地】目录不存在：{}", os_path(raw.to_vec()).display());
                return Ok(Vec::new());
            }
            Err(e) => return Err(e.into()),
        };
        if info.is_file {
            return Ok(vec![Self::file_item(&path, &info)]);
        }
        let mut out = Vec::new();
        let dir = path.clone();
        let dirs = blocking(move || system::list_sub_directory(&dir))
            .await
            .map_err(|e| StorageError::io(&e))?;
        for sub in dirs {
            if let Some(sub_item) = self
                .stat_subitem(&pathutil::py_path(sub.as_os_str()), false)
                .await?
            {
                out.push(sub_item);
            }
        }
        let dir = path.clone();
        let files = blocking(move || system::list_sub_file(&dir))
            .await
            .map_err(|e| StorageError::io(&e))?;
        for sub in files {
            if let Some(sub_item) = self
                .stat_subitem(&pathutil::py_path(sub.as_os_str()), true)
                .await?
            {
                out.push(sub_item);
            }
        }
        Ok(out)
    }

    /// 在父路径下创建目录（含中间目录）；父路径为空时为 `None`。
    pub async fn create_folder(
        &self,
        item: &FileItem,
        name: &OsStr,
    ) -> StorageResult<Option<FileItem>> {
        if !item.has_path() {
            return Ok(None);
        }
        let path = pathutil::join(item.path_os(), name);
        self.get_folder(&path).await.map(Some)
    }

    /// 取得目录项，不存在时创建全部中间目录。
    pub async fn get_folder(&self, path: &Path) -> StorageResult<FileItem> {
        let path = pathutil::py_path(path.as_os_str());
        let target = path.clone();
        blocking(move || {
            if system::exists(&target) {
                Ok(())
            } else {
                fs::create_dir_all(&target)
            }
        })
        .await
        .map_err(|e| StorageError::io(&e))?;
        Ok(self.get_diritem(&path).await?)
    }

    /// 查询文件或目录；确认不存在时为 `None`，其他错误原样返回。
    pub async fn get_item(&self, path: &Path) -> StorageResult<Option<FileItem>> {
        let path = pathutil::py_path(path.as_os_str());
        let info = match self.fs.stat(&path).await {
            Ok(info) => info,
            Err(e) if is_missing(&e) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if info.is_file {
            return Ok(Some(self.get_fileitem(&path).await?));
        }
        Ok(Some(self.get_diritem(&path).await?))
    }

    /// 严格查询：确认不存在为 `None`；无法确认状态时为 [`StorageError::Query`]。
    pub async fn get_item_strict(&self, path: &Path) -> StorageResult<Option<FileItem>> {
        let path = pathutil::py_path(path.as_os_str());
        match self.fs.stat(&path).await {
            Ok(_) => {}
            Err(e) if is_missing(&e) => return Ok(None),
            Err(e) => {
                return Err(StorageError::Query(format!(
                    "【本地】读取文件状态失败: {} - {e}",
                    path.display()
                )));
            }
        }
        self.get_item(&path).await.map_err(|e| {
            StorageError::Query(format!(
                "【本地】读取文件信息失败: {} - {e}",
                path.display()
            ))
        })
    }

    /// 重新读取文件元数据；路径为空或不存在时为 `None`。
    pub async fn detail(&self, item: &FileItem) -> StorageResult<Option<FileItem>> {
        if !item.has_path() {
            return Ok(None);
        }
        let path = pathutil::py_path(item.path_os());
        let probe = path.clone();
        if !blocking(move || system::exists(&probe)).await {
            return Ok(None);
        }
        Ok(Some(self.get_fileitem(&path).await?))
    }

    /// 删除文件或递归删除目录；已不存在为真，查询或删除失败为假。
    pub async fn delete(&self, item: &FileItem) -> bool {
        if !item.has_path() {
            return false;
        }
        let path = pathutil::py_path(item.path_os());
        let info = match self.fs.stat(&path).await {
            Ok(info) => info,
            Err(e) if is_missing(&e) => return true,
            Err(e) => {
                error!("【本地】读取待删除文件状态失败：{e}");
                return false;
            }
        };
        let result = if info.is_file {
            self.fs.unlink(&path).await
        } else {
            self.fs.rmtree(&path).await
        };
        if let Err(e) = result {
            error!("【本地】删除文件失败：{e}");
            return false;
        }
        true
    }

    /// 在原父目录中改名。
    pub async fn rename(&self, item: &FileItem, name: &OsStr) -> bool {
        if !item.has_path() {
            return false;
        }
        let path = pathutil::py_path(item.path_os());
        let target = pathutil::join(pathutil::parent(path.as_os_str()), name);
        match self.fs.rename(&path, &target).await {
            Ok(_) => true,
            Err(e) if is_missing(&e) => false,
            Err(e) => {
                error!("【本地】重命名文件失败：{e}");
                false
            }
        }
    }

    /// 本地源路径（不复制、不检查是否存在）。
    pub fn download(&self, item: &FileItem) -> StorageResult<PathBuf> {
        if !item.has_path() {
            return Err(StorageError::Value("本地文件项缺少路径".to_owned()));
        }
        Ok(pathutil::py_path(item.path_os()))
    }

    /// 原子复制上传文件到目标目录并删除源文件；返回目标文件项。
    pub async fn upload(
        &self,
        item: &FileItem,
        path: &Path,
        new_name: Option<&OsStr>,
    ) -> Option<FileItem> {
        if !item.has_path() {
            return None;
        }
        let source = pathutil::py_path(path.as_os_str());
        let name = new_name
            .filter(|n| !n.is_empty())
            .map_or_else(|| pathutil::name(source.as_os_str()), OsStr::to_owned);
        let target = pathutil::join(item.path_os(), name);
        if !self.write_atomically(&source, &target, None).await {
            return None;
        }
        let remove = source.clone();
        if let Err(e) = blocking(move || fs::remove_file(remove)).await {
            error!(
                "【本地】上传文件失败：{}",
                system::os_error_text(&e, Some(&source))
            );
            return None;
        }
        match self.get_item(&target).await {
            Ok(item) => item,
            Err(e) => {
                error!("【本地】上传文件失败：{e}");
                None
            }
        }
    }

    /// 查询目标目录的文件名上限（可由钩子固定）。
    fn resolve_name_max(&self, directory: &Path) -> u64 {
        self.hooks
            .name_max
            .unwrap_or_else(|| system::name_max(directory))
    }

    /// 紧凑临时名 `.{标识前缀}{后缀}`（Python `_compact_temp_path`）。
    #[must_use]
    pub fn compact_temp_path(
        &self,
        directory: &Path,
        suffix: &str,
        name_max: Option<u64>,
    ) -> PathBuf {
        let limit = name_max.unwrap_or_else(|| self.resolve_name_max(directory));
        let token = self.token();
        let keep = usize::try_from(limit.saturating_sub(1).saturating_sub(suffix.len() as u64))
            .unwrap_or(usize::MAX)
            .min(token.len());
        let name = format!(".{}{suffix}", &token[..keep]);
        pathutil::join(directory, name)
    }

    /// 按文件名上限构造同目录隐藏临时名 `.{目标名}.{标识}{后缀}`（超长时按完整字符截断目标名）。
    #[must_use]
    pub fn scoped_temp_path(&self, dest: &Path, suffix: &str) -> PathBuf {
        let directory = pathutil::parent(dest.as_os_str());
        let name_max = self.resolve_name_max(&directory);
        let token = self.token();
        let budget = i128::from(name_max) - (2 + token.len() as i128 + suffix.len() as i128);
        if budget <= 0 {
            return self.compact_temp_path(&directory, suffix, Some(name_max));
        }
        let budget = usize::try_from(budget).unwrap_or(usize::MAX);
        let mut name = pathutil::name(dest.as_os_str()).into_vec();
        if name.len() > budget {
            name = truncate_name(&name, budget);
        }
        if name.is_empty() {
            return self.compact_temp_path(&directory, suffix, Some(name_max));
        }
        let mut file = b".".to_vec();
        file.extend_from_slice(&name);
        file.push(b'.');
        file.extend_from_slice(token.as_bytes());
        file.extend_from_slice(suffix.as_bytes());
        pathutil::join(&directory, OsString::from_vec(file))
    }

    /// 清理目录下的 `*.mp-partial` 残留（尽力而为）：超过 24 小时的，以及已经没有进程在写的。
    ///
    /// Python 版只清理超过 24 小时的。复制到一半被断电或强行停止时，恢复后会马上重新复制一遍，这个目录以后多半不再有
    /// 复制，和视频一样大的残留就一直留着。复制时占着文件锁，拿得到锁而且一分钟没有变化的就是残留；文件系统不支持锁时
    /// 分不清，仍等 24 小时。
    pub async fn cleanup_stale_partials(&self, directory: &Path) {
        let now = (self.hooks.clock)();
        let threshold = now - PARTIAL_STALE_SECONDS;
        let directory = directory.to_path_buf();
        blocking(move || {
            let entries = match fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(e) => {
                    if e.kind() != io::ErrorKind::NotFound && e.raw_os_error() != Some(ENOTDIR) {
                        debug!("【本地】清理临时文件失败：{} - {e}", directory.display());
                    }
                    return;
                }
            };
            for entry in entries.flatten() {
                if !entry
                    .file_name()
                    .as_bytes()
                    .ends_with(PARTIAL_SUFFIX.as_bytes())
                {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = fs::metadata(&path) else {
                    continue;
                };
                let orphan = || st_ctime(&meta) < now - PARTIAL_ORPHAN_SECONDS && unlocked(&path);
                if (st_mtime(&meta) < threshold || orphan()) && fs::remove_file(&path).is_ok() {
                    info!("【本地】已清理中断残留的临时文件：{}", path.display());
                }
            }
        })
        .await;
    }

    async fn should_show_progress(src: &Path, dest: &Path) -> bool {
        let (src, dest) = (src.to_path_buf(), dest.to_path_buf());
        blocking(move || {
            system::is_network_filesystem(&src)
                && system::is_network_filesystem(&dest)
                && system::is_same_disk(&src, &dest)
        })
        .await
    }

    /// 同盘时尝试写时复制克隆并同步时间戳与目标目录的默认权限（Python `_try_reflink_copy`）。
    async fn try_reflink_copy(&self, src: &Path, dest: &Path) -> bool {
        // `dest` 是还没创建的临时文件，由所在目录判断是不是同一个文件系统。
        let (source, directory) = (
            src.to_path_buf(),
            PathBuf::from(pathutil::parent(dest.as_os_str())),
        );
        if !blocking(move || system::is_same_disk(&source, &directory)).await {
            return false;
        }
        let tokens = self.hooks.token.clone();
        let clone = self.hooks.reflink.clone();
        let (src, dest) = (src.to_path_buf(), dest.to_path_buf());
        blocking(move || {
            let token = tokens();
            let cleanup = |dest: &Path| {
                if system::exists(dest) {
                    let _ = fs::remove_file(dest);
                }
            };
            if let Err(message) = system::reflink(&src, &dest, &token, &clone) {
                debug!("【本地】尝试写时复制克隆返回非零状态码，回退常规复制：{message}");
                cleanup(&dest);
                return false;
            }
            let result = (|| -> io::Result<()> {
                let meta = fs::metadata(&src)?;
                let file = fs::File::open(&dest)?;
                file.set_times(
                    fs::FileTimes::new()
                        .set_accessed(meta.accessed()?)
                        .set_modified(meta.modified()?),
                )?;
                let sentinel = pathutil::join(
                    pathutil::parent(dest.as_os_str()),
                    format!(".mode-probe-{}", tokens()),
                );
                let probe = (|| -> io::Result<u32> {
                    fs::write(&sentinel, b"")?;
                    Ok(fs::metadata(&sentinel)?.permissions().mode() & 0o777)
                })();
                let _ = fs::remove_file(&sentinel);
                fs::set_permissions(&dest, fs::Permissions::from_mode(probe?))
            })();
            if let Err(e) = result {
                debug!("【本地】尝试写时复制克隆失败，回退常规复制：{e}");
                cleanup(&dest);
                return false;
            }
            true
        })
        .await
    }

    async fn sync_written(&self, path: &Path) -> io::Result<()> {
        let sync = self.hooks.sync.clone();
        let path = path.to_path_buf();
        blocking(move || sync(&path)).await
    }

    /// 确认写好的文件已经落到磁盘，之后才能删除它的另一份。文件系统不支持同步时无从确认，只记日志。
    pub async fn ensure_written(&self, path: &Path) -> io::Result<()> {
        match self.sync_written(path).await {
            Err(e)
                if e.kind() == io::ErrorKind::Unsupported
                    || e.raw_os_error() == Some(rustix::io::Errno::INVAL.raw_os_error()) =>
            {
                warn!(
                    "【本地】文件系统不支持同步，无法确认已写入磁盘：{}",
                    path.display()
                );
                Ok(())
            }
            other => other,
        }
    }

    async fn replace(&self, src: &Path, dest: &Path) -> io::Result<()> {
        let replace = self.hooks.replace.clone();
        let (src, dest) = (src.to_path_buf(), dest.to_path_buf());
        blocking(move || replace(&src, &dest)).await
    }

    /// 把写好的文件放到目标位置；`keep_existing` 时目标已存在就报 `AlreadyExists`，不覆盖。
    async fn publish(&self, src: &Path, dest: &Path, keep_existing: bool) -> io::Result<()> {
        if !keep_existing {
            return self.replace(src, dest).await;
        }
        let replace = self.hooks.replace.clone();
        let (src, dest) = (src.to_path_buf(), dest.to_path_buf());
        blocking(move || {
            use rustix::fs::{CWD, RenameFlags, renameat_with};
            use rustix::io::Errno;
            match renameat_with(CWD, &src, CWD, &dest, RenameFlags::NOREPLACE) {
                Ok(()) => Ok(()),
                // 悬空链接不算已有文件。
                Err(Errno::EXIST) if fs::metadata(&dest).is_ok() => Err(Errno::EXIST.into()),
                Err(Errno::EXIST) => replace(&src, &dest),
                // 文件系统或内核不支持“不覆盖改名”：退回先查再改名。
                Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
                    if fs::metadata(&dest).is_ok() {
                        return Err(Errno::EXIST.into());
                    }
                    replace(&src, &dest)
                }
                Err(error) => Err(error.into()),
            }
        })
        .await
    }

    async fn proxy_copy(
        &self,
        src: &Path,
        partial: &Path,
        progress: Option<&TransferProgress>,
    ) -> Result<CopyOutcome, FsError> {
        let stops = self.stops.clone();
        let key = src.as_os_str().to_owned();
        let cancel = move || stops.consume(&key);
        let mut report = |p: f64| {
            if let Some(progress) = progress {
                progress.update(Percent::Float(p));
            }
        };
        let report_ref: Option<&mut (dyn FnMut(f64) + Send)> = if progress.is_some() {
            Some(&mut report)
        } else {
            None
        };
        self.fs
            .copy(src, partial, report_ref, Some(&cancel), Some(CHUNK_SIZE))
            .await
    }

    /// 先复制到同目录中间文件，完成后原子替换目标（Python `_write_atomically`）。
    ///
    /// 取消或失败为假；结束时尽力删除中间文件。
    pub async fn write_atomically(
        &self,
        src: &Path,
        dest: &Path,
        try_reflink: Option<bool>,
    ) -> bool {
        self.write_with(src, dest, try_reflink, false).await
    }

    async fn write_with(
        &self,
        src: &Path,
        dest: &Path,
        try_reflink: Option<bool>,
        keep_existing: bool,
    ) -> bool {
        let src = pathutil::py_path(src.as_os_str());
        let dest = pathutil::py_path(dest.as_os_str());
        let directory = pathutil::parent(dest.as_os_str());
        self.cleanup_stale_partials(&directory).await;
        let mut partial = self.scoped_temp_path(&dest, PARTIAL_SUFFIX);
        if self.stops.consume(src.as_os_str()) {
            info!("【本地】{} 复制已取消", src.display());
            return false;
        }
        let should_try = try_reflink.unwrap_or_else(|| (self.settings)().transfer_copy_try_reflink);
        if should_try && self.try_reflink_copy(&src, &partial).await {
            return match self.publish(&partial, &dest, keep_existing).await {
                Ok(()) => true,
                Err(e) => {
                    let _ = blocking(move || fs::remove_file(partial)).await;
                    error!("【本地】复制文件失败：{}", system::os_error_text(&e, None));
                    false
                }
            };
        }
        let progress = if Self::should_show_progress(&src, &dest).await {
            Some(transfer_process(&self.progress, src.as_os_str()))
        } else {
            None
        };
        let result: Result<bool, String> = async {
            let outcome = match self.proxy_copy(&src, &partial, progress.as_ref()).await {
                Ok(outcome) => outcome,
                Err(err) => {
                    let compact = self.compact_temp_path(&directory, PARTIAL_SUFFIX, None);
                    let partial_len = pathutil::name(partial.as_os_str()).len();
                    let compact_len = pathutil::name(compact.as_os_str()).len();
                    if err.errno() != ENAMETOOLONG || partial_len <= compact_len {
                        return Err(err.to_string());
                    }
                    let stale = partial.clone();
                    if let Err(e) = blocking(move || fs::remove_file(&stale)).await
                        && e.kind() != io::ErrorKind::NotFound
                    {
                        return Err(system::os_error_text(&e, Some(&partial)));
                    }
                    partial = compact;
                    self.proxy_copy(&src, &partial, progress.as_ref())
                        .await
                        .map_err(|e| e.to_string())?
                }
            };
            if matches!(outcome, CopyOutcome::Aborted) {
                info!("【本地】{} 复制未完成", src.display());
                return Ok(false);
            }
            same_size(&src, &partial).await?;
            self.publish(&partial, &dest, keep_existing)
                .await
                .map_err(|e| system::os_error_text(&e, None))?;
            Ok(true)
        }
        .await;
        if let Some(progress) = &progress {
            progress.update(Percent::Int(100));
        }
        let leftover = partial.clone();
        blocking(move || {
            if system::exists(&leftover) {
                let _ = fs::remove_file(&leftover);
            }
        })
        .await;
        match result {
            Ok(copied) => copied,
            Err(message) => {
                error!("【本地】复制文件失败：{message}");
                false
            }
        }
    }

    /// 复制到 `path/new_name`（经中间文件原子替换）。
    pub async fn copy(
        &self,
        item: &FileItem,
        path: &Path,
        new_name: &OsStr,
        try_reflink: Option<bool>,
    ) -> bool {
        if !item.has_path() {
            return false;
        }
        let dest = pathutil::join(path.as_os_str(), new_name);
        self.write_atomically(item.as_path(), &dest, try_reflink)
            .await
    }

    /// 同 [`copy`](Self::copy)，但目标已存在时失败，不覆盖。
    pub async fn copy_new(&self, item: &FileItem, path: &Path, new_name: &OsStr) -> bool {
        if !item.has_path() {
            return false;
        }
        let dest = pathutil::join(path.as_os_str(), new_name);
        self.write_with(item.as_path(), &dest, None, true).await
    }

    /// 同 [`move`](Self::move)，但目标已存在时失败，不覆盖。
    pub async fn move_new(&self, item: &FileItem, path: &Path, new_name: &OsStr) -> bool {
        self.move_with(item, path, new_name, true).await
    }

    /// 移动：先尝试原子改名，只有跨文件系统（`EXDEV`）时才复制完成再删除源（删除失败只记录警告，仍为真）。
    ///
    /// 挂载掉线、权限不足等其他错误直接失败并保留源文件，避免网络挂载瞬断时误降级为整份复制。
    pub async fn r#move(&self, item: &FileItem, path: &Path, new_name: &OsStr) -> bool {
        self.move_with(item, path, new_name, false).await
    }

    async fn move_with(
        &self,
        item: &FileItem,
        path: &Path,
        new_name: &OsStr,
        keep_existing: bool,
    ) -> bool {
        if !item.has_path() {
            return false;
        }
        let src = pathutil::py_path(item.path_os());
        let dest = pathutil::join(path.as_os_str(), new_name);
        if src == dest {
            return true;
        }
        match self.publish(&src, &dest, keep_existing).await {
            Ok(()) => return true,
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => warn!(
                "【本地】源与目标跨文件系统，移动降级为复制再删除源文件：{} -> {} - {}",
                src.display(),
                dest.display(),
                system::os_error_text(&e, None)
            ),
            Err(e) => {
                error!(
                    "【本地】直接移动文件失败，不降级为复制：{} -> {} - {}",
                    src.display(),
                    dest.display(),
                    system::os_error_text(&e, None)
                );
                return false;
            }
        }
        if !self.write_with(&src, &dest, None, keep_existing).await {
            return false;
        }
        // 源文件是唯一的另一份：目标真正写到磁盘之后才能删，否则此时断电两份都没了。
        if let Err(e) = self.sync_written(&dest).await {
            warn!(
                "【本地】无法确认目标文件已写入磁盘，保留源文件：{} - {}",
                src.display(),
                system::os_error_text(&e, Some(&dest))
            );
            return true;
        }
        let remove = src.clone();
        if let Err(e) = blocking(move || fs::remove_file(remove)).await {
            warn!(
                "【本地】移动已完成但删除源文件失败：{} - {}",
                src.display(),
                system::os_error_text(&e, Some(&src))
            );
        }
        true
    }

    /// 硬链接。
    pub async fn link(&self, item: &FileItem, target_file: &Path) -> bool {
        if !item.has_path() {
            return false;
        }
        let src = pathutil::py_path(item.path_os());
        let dest = pathutil::py_path(target_file.as_os_str());
        match blocking(move || system::link(&src, &dest)).await {
            Ok(()) => true,
            Err(message) => {
                error!("【本地】硬链接文件失败：{message}");
                false
            }
        }
    }

    /// 符号链接；目标是悬空链接时先建私有暂存链接再原子替换。
    pub async fn softlink(&self, item: &FileItem, target_file: &Path) -> bool {
        if !item.has_path() {
            return false;
        }
        let src = pathutil::py_path(item.path_os());
        let target = pathutil::py_path(target_file.as_os_str());
        let mut link_file = target.clone();
        if self.is_link(&target).await {
            match self.get_item_strict(&target).await {
                Ok(None) => link_file = self.scoped_temp_path(&target, STAGED_LINK_SUFFIX),
                Ok(Some(_)) => {}
                Err(e) => {
                    error!("【本地】无法确认软链接目标状态：{e}");
                    return false;
                }
            }
        }
        let (link_src, link_dest) = (src.clone(), link_file.clone());
        if let Err(message) = blocking(move || system::softlink(&link_src, &link_dest)).await {
            error!("【本地】软链接文件失败：{message}");
            return false;
        }
        if link_file == target {
            return true;
        }
        let result: StorageResult<bool> = async {
            if !self.is_link(&target).await {
                return Ok(false);
            }
            if self.get_item_strict(&target).await?.is_some() {
                return Ok(false);
            }
            self.replace(&link_file, &target)
                .await
                .map_err(|e| StorageError::io(&e))?;
            Ok(true)
        }
        .await;
        let staged = link_file.clone();
        if let Err(e) = blocking(move || fs::remove_file(&staged)).await
            && e.kind() != io::ErrorKind::NotFound
        {
            warn!(
                "【本地】清理暂存软链接失败：{} - {}",
                link_file.display(),
                system::os_error_text(&e, None)
            );
        }
        match result {
            Ok(true) => {
                info!(
                    "【本地】已修复悬空软链接：{} -> {}",
                    target.display(),
                    src.display()
                );
                true
            }
            Ok(false) => {
                error!(
                    "【本地】原悬空软链接状态已变化，保留当前目标：{}",
                    target.display()
                );
                false
            }
            Err(e) => {
                error!("【本地】替换悬空软链接失败：{e}");
                false
            }
        }
    }

    async fn is_link(&self, target: &Path) -> bool {
        let probe = target.to_path_buf();
        blocking(move || system::is_symlink(&probe)).await
    }

    /// 引用链接（写时复制克隆）。
    pub async fn reflink(&self, item: &FileItem, target_file: &Path) -> bool {
        if !item.has_path() {
            error!("【本地】引用链接文件失败：源文件路径为空");
            return false;
        }
        let src = pathutil::py_path(item.path_os());
        let dest = pathutil::py_path(target_file.as_os_str());
        let token = self.token();
        let clone = self.hooks.reflink.clone();
        match blocking(move || system::reflink(&src, &dest, &token, &clone)).await {
            Ok(()) => true,
            Err(message) => {
                error!("【本地】引用链接文件失败：{message}");
                false
            }
        }
    }

    /// 已配置的本地下载目录与媒体库目录所在文件系统的容量（按设备号去重）。
    #[must_use]
    pub fn usage(paths: &[PathBuf]) -> StorageUsage {
        let (total, available) = system::space_usage(paths);
        StorageUsage { total, available }
    }
}

/// 复制出来的文件与源文件大小不同时报错：网络挂载读到一半就报文件结束，或源文件还在写入，都会得到不完整的副本。
async fn same_size(src: &Path, copied: &Path) -> Result<(), String> {
    let (source, partial) = (src.to_path_buf(), copied.to_path_buf());
    let sizes = blocking(move || -> io::Result<(fs::Metadata, u64)> {
        Ok((fs::metadata(source)?, fs::metadata(partial)?.len()))
    });
    let (source, actual) = sizes
        .await
        .map_err(|e| system::os_error_text(&e, Some(src)))?;
    let expected = source.len();
    // 管道一类的文件没有大小可比。
    if expected == actual || !source.is_file() {
        return Ok(());
    }
    Err(format!(
        "{} 有 {expected} 字节，只复制出 {actual} 字节，已放弃这次复制",
        src.display()
    ))
}

/// 把文件内容与所在目录的改名都落到磁盘。
fn sync_file(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()?;
    match path.parent() {
        // 有的网络文件系统不支持同步目录，文件本身已经落盘就够了。
        Some(parent) => fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .or(Ok(())),
        None => Ok(()),
    }
}

/// 按完整字符截断文件名到字节预算内（非 UTF-8 字节各算一个字符）。
fn truncate_name(name: &[u8], budget: usize) -> Vec<u8> {
    let code_points = PyStr::from_fs_bytes(name).0;
    let mut kept = Vec::new();
    let mut used = 0;
    for cp in code_points {
        let width = if (0xDC80..=0xDCFF).contains(&cp) {
            1
        } else {
            char::from_u32(cp).map_or(1, char::len_utf8)
        };
        if used + width > budget {
            break;
        }
        used += width;
        kept.push(cp);
    }
    PyStr(kept).to_fs_bytes().unwrap_or_default()
}

impl StorageBase for LocalStorage {
    fn schema(&self) -> &'static str {
        LOCAL
    }

    fn transtype(&self) -> &'static [(&'static str, &'static str)] {
        TRANSTYPE
    }

    async fn list(&self, item: &FileItem) -> StorageResult<Option<Vec<FileItem>>> {
        Self::list(self, item).await.map(Some)
    }

    async fn get_item(&self, path: &Path) -> StorageResult<Option<FileItem>> {
        Self::get_item(self, path).await
    }

    async fn get_item_strict(&self, path: &Path) -> StorageResult<Option<FileItem>> {
        Self::get_item_strict(self, path).await
    }
}
