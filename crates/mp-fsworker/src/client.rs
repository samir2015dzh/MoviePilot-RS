//! 父进程端（Python `app/adapters/system/fsproxy.py` 的 `FileSystemProxy`）。
//!
//! 常驻子进程（`moviepilot fsworker`）执行文件系统调用；请求-响应严格串行。读取响应超时即
//! 强杀子进程并返回 [`FsError::Timeout`]（`ETIMEDOUT`），下一次请求自动重启子进程。复制按
//! “两次进度之间的间隔”判定挂死。代理关闭（`FS_PROXY_ENABLED=false`）时在进程内直接执行。

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use crate::json::{self, PyInt, PyValue, dict};
use crate::pystr::PyStr;
use crate::worker;

/// 单次快操作的默认超时（秒）。
pub const DEFAULT_TIMEOUT: f64 = 30.0;
/// 复制两次进度之间的默认最长间隔（秒）。
pub const DEFAULT_STALL_TIMEOUT: f64 = 120.0;
/// 强杀子进程后等待其退出的宽限。
pub const KILL_GRACE: Duration = Duration::from_secs(5);
/// 超时的错误号（`ETIMEDOUT`）。
pub const ETIMEDOUT: i32 = 110;

/// 代理错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FsError {
    /// 操作超时，判定挂载无响应（Python `FileSystemTimeout`，`errno=ETIMEDOUT`）。
    #[error("[Errno 110] {message}")]
    Timeout {
        /// 错误文本：`文件系统操作超过 {秒} 秒无响应，挂载可能已无响应`。
        message: String,
    },
    /// 子进程报告的 `OSError`（或进程内直接执行的错误）。
    #[error("[Errno {errno}] {message}")]
    Os {
        /// 错误号；非 `OSError` 异常为 0。
        errno: i32,
        /// `strerror` 或异常文本。
        message: String,
    },
    /// 通信失败（管道断开、响应损坏、子进程退出）。
    #[error("{0}")]
    Protocol(String),
}

impl FsError {
    /// 错误号。
    #[must_use]
    pub const fn errno(&self) -> i32 {
        match self {
            Self::Timeout { .. } => ETIMEDOUT,
            Self::Os { errno, .. } => *errno,
            Self::Protocol(_) => 0,
        }
    }

    /// 是否为“不存在”（`ENOENT`）。
    #[must_use]
    pub const fn is_not_found(&self) -> bool {
        matches!(self, Self::Os { errno: 2, .. })
    }
}

/// 代理设置；每次调用实时读取（前端修改后立即生效）。
#[derive(Debug, Clone, PartialEq)]
pub struct FsProxySettings {
    /// 是否经子进程执行（`FS_PROXY_ENABLED`）。
    pub enabled: bool,
    /// 快操作超时秒数（`FS_PROXY_TIMEOUT`）。
    pub timeout: f64,
    /// 复制进度最长间隔秒数（`FS_PROXY_STALL_TIMEOUT`）。
    pub stall_timeout: f64,
}

impl Default for FsProxySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            timeout: DEFAULT_TIMEOUT,
            stall_timeout: DEFAULT_STALL_TIMEOUT,
        }
    }
}

impl FsProxySettings {
    /// 从配置读取。
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            enabled: settings.fs_proxy_enabled,
            timeout: settings.fs_proxy_timeout as f64,
            stall_timeout: settings.fs_proxy_stall_timeout as f64,
        }
    }
}

/// 设置来源。
pub type SettingsProvider = Arc<dyn Fn() -> FsProxySettings + Send + Sync>;

/// 路径属性（`stat`/`lstat` 的结果）。
#[derive(Debug, Clone, PartialEq)]
pub struct StatInfo {
    /// 字节数。
    pub size: u64,
    /// 修改时间（秒，浮点）。
    pub mtime: f64,
    /// 修改时间（纳秒）；直接模式的 `stat` 没有此项（与 Python 相同）。
    pub mtime_ns: Option<i128>,
    /// 状态变化时间（纳秒）；直接模式的 `stat` 没有此项。
    pub ctime_ns: Option<i128>,
    /// 设备号。
    pub dev: u64,
    /// inode。
    pub ino: u64,
    /// 是否目录。
    pub is_dir: bool,
    /// 是否普通文件。
    pub is_file: bool,
    /// 是否符号链接（仅 `lstat`）。
    pub is_symlink: Option<bool>,
}

/// 目录规模。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryCounts {
    /// 文件数。
    pub file_count: i64,
    /// 子目录数。
    pub dir_count: i64,
}

/// 复制结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyOutcome {
    /// 经代理完成：已复制与总字节数。
    Copied {
        /// 已复制字节数。
        copied: u64,
        /// 总字节数。
        total: u64,
    },
    /// 直接模式完成（Python 返回 `True`）。
    Direct,
    /// 被取消或通信失败（Python 返回 `False`）。
    Aborted,
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

/// 文件系统代理。
pub struct FsProxy {
    program: PathBuf,
    args: Vec<OsString>,
    settings: SettingsProvider,
    worker: Mutex<Option<Worker>>,
}

impl std::fmt::Debug for FsProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FsProxy")
            .field("program", &self.program)
            .field("args", &self.args)
            .finish_non_exhaustive()
    }
}

fn path_value(path: &Path) -> PyValue {
    PyValue::Str(PyStr::from_fs_bytes(path.as_os_str().as_bytes()))
}

fn path_from(value: &PyValue) -> Result<PathBuf, FsError> {
    match value {
        PyValue::Str(s) => {
            let bytes = s.to_fs_bytes().map_err(FsError::Protocol)?;
            Ok(PathBuf::from(OsStr::from_bytes(&bytes)))
        }
        _ => Err(FsError::Protocol("响应结果不是路径".into())),
    }
}

fn int_of(value: Option<&PyValue>) -> Option<i128> {
    match value? {
        PyValue::Int(PyInt::Small(v)) => Some(i128::from(*v)),
        PyValue::Int(PyInt::Big(text)) => text.parse().ok(),
        PyValue::Bool(b) => Some(i128::from(*b)),
        _ => None,
    }
}

fn u64_of(value: Option<&PyValue>) -> u64 {
    int_of(value)
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(0)
}

fn bool_of(value: Option<&PyValue>) -> bool {
    value.is_some_and(PyValue::truthy)
}

#[allow(clippy::cast_precision_loss)]
fn stat_info(value: &PyValue) -> StatInfo {
    StatInfo {
        size: u64_of(value.get("size")),
        mtime: match value.get("mtime") {
            Some(PyValue::Float(f)) => *f,
            other => int_of(other).map_or(0.0, |v| v as f64),
        },
        mtime_ns: int_of(value.get("mtime_ns")),
        ctime_ns: int_of(value.get("ctime_ns")),
        dev: u64_of(value.get("dev")),
        ino: u64_of(value.get("ino")),
        is_dir: bool_of(value.get("is_dir")),
        is_file: bool_of(value.get("is_file")),
        is_symlink: value.get("is_symlink").map(PyValue::truthy),
    }
}

/// Python 打印浮点秒数（`30.0`）。
fn seconds_text(value: f64) -> String {
    json::py_float_str(value)
}

/// 会被 Python 映射为 `ConnectionError`/`BrokenPipeError` 而触发重试的错误号。
fn is_connection_errno(errno: i32) -> bool {
    matches!(errno, 32 | 103 | 104 | 111)
}

impl FsProxy {
    /// 以当前可执行文件的 `fsworker` 子命令为子进程。
    ///
    /// # Errors
    ///
    /// 无法确定当前可执行文件路径。
    pub fn current_exe(settings: SettingsProvider) -> std::io::Result<Self> {
        Ok(Self::new(
            std::env::current_exe()?,
            vec!["fsworker".into()],
            settings,
        ))
    }

    /// 指定子进程程序与参数。
    #[must_use]
    pub fn new(program: PathBuf, args: Vec<OsString>, settings: SettingsProvider) -> Self {
        Self {
            program,
            args,
            settings,
            worker: Mutex::new(None),
        }
    }

    fn settings(&self) -> FsProxySettings {
        (self.settings)()
    }

    /// 读取路径属性（跟随符号链接）。
    pub async fn stat(&self, path: &Path) -> Result<StatInfo, FsError> {
        let result = self.call("stat", vec![("path", path_value(path))]).await?;
        Ok(stat_info(&result))
    }

    /// 读取目录项属性（不跟随最终符号链接）。
    pub async fn lstat(&self, path: &Path) -> Result<StatInfo, FsError> {
        let result = self.call("lstat", vec![("path", path_value(path))]).await?;
        Ok(stat_info(&result))
    }

    /// 路径是否存在：只有 `ENOENT` 算不存在，其余错误（含超时）原样返回。
    pub async fn exists(&self, path: &Path) -> Result<bool, FsError> {
        match self.call("exists", vec![("path", path_value(path))]).await {
            Ok(_) => Ok(true),
            Err(err) if err.is_not_found() => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// 解析符号链接（末段可以不存在）。
    pub async fn realpath(&self, path: &Path) -> Result<PathBuf, FsError> {
        path_from(
            &self
                .call("realpath", vec![("path", path_value(path))])
                .await?,
        )
    }

    /// 目录条目名（排序）。
    pub async fn listdir(&self, path: &Path) -> Result<Vec<PathBuf>, FsError> {
        match self
            .call("listdir", vec![("path", path_value(path))])
            .await?
        {
            PyValue::List(items) => items.iter().map(path_from).collect(),
            _ => Err(FsError::Protocol("listdir 响应不是列表".into())),
        }
    }

    /// 统计目录规模，文件数超过 `max_check` 时提前结束。
    pub async fn count_entries(&self, path: &Path, max_check: i64) -> Result<EntryCounts, FsError> {
        let result = self
            .call(
                "count_entries",
                vec![
                    ("path", path_value(path)),
                    ("max_check", PyValue::Int(PyInt::Small(max_check))),
                ],
            )
            .await?;
        Ok(EntryCounts {
            file_count: int_of(result.get("file_count"))
                .and_then(|v| i64::try_from(v).ok())
                .unwrap_or(0),
            dir_count: int_of(result.get("dir_count"))
                .and_then(|v| i64::try_from(v).ok())
                .unwrap_or(0),
        })
    }

    /// 目录树中是否有指定后缀（忽略大小写）的文件。
    pub async fn has_file_suffix(&self, path: &Path, extensions: &[&str]) -> Result<bool, FsError> {
        let list = PyValue::List(
            extensions
                .iter()
                .map(|e| PyValue::Str(PyStr::from_text(e)))
                .collect(),
        );
        let result = self
            .call(
                "has_file_suffix",
                vec![("path", path_value(path)), ("extensions", list)],
            )
            .await?;
        Ok(result.truthy())
    }

    /// 同存储重命名；跨设备返回 `EXDEV`。
    pub async fn rename(&self, src: &Path, dst: &Path) -> Result<bool, FsError> {
        let result = self
            .call(
                "rename",
                vec![("src", path_value(src)), ("dst", path_value(dst))],
            )
            .await?;
        Ok(result.truthy())
    }

    /// 删除单个文件。
    pub async fn unlink(&self, path: &Path) -> Result<bool, FsError> {
        Ok(self
            .call("unlink", vec![("path", path_value(path))])
            .await?
            .truthy())
    }

    /// 递归删除目录（容忍部分失败）。
    pub async fn rmtree(&self, path: &Path) -> Result<bool, FsError> {
        Ok(self
            .call("rmtree", vec![("path", path_value(path))])
            .await?
            .truthy())
    }

    /// 探活。
    pub async fn ping(&self) -> Result<bool, FsError> {
        Ok(self.call("ping", Vec::new()).await?.truthy())
    }

    /// 挂载类型是否为 FUSE（`fuse`、`fuseblk`、`zfuse`，含子类型）：按解析后路径所属的最深挂载点判断。
    pub async fn is_fuse_path(&self, path: &Path) -> Result<bool, FsError> {
        let resolved = self.realpath(path).await?;
        let mounts = tokio::fs::read("/proc/self/mounts")
            .await
            .map_err(|e| FsError::Os {
                errno: e.raw_os_error().unwrap_or(0),
                message: worker::strerror(e.raw_os_error().unwrap_or(0)),
            })?;
        Ok(is_fuse_mount(&resolved, &mounts))
    }

    /// 复制文件内容并保留时间戳；`progress` 收到百分比，`cancel` 返回 `true` 时中止。
    pub async fn copy(
        &self,
        src: &Path,
        dst: &Path,
        mut progress: Option<&mut (dyn FnMut(f64) + Send)>,
        cancel: Option<&(dyn Fn() -> bool + Send + Sync)>,
        chunk_size: Option<u64>,
    ) -> Result<CopyOutcome, FsError> {
        let mut payload = vec![("src", path_value(src)), ("dst", path_value(dst))];
        if let Some(size) = chunk_size.filter(|s| *s > 0) {
            payload.push((
                "chunk_size",
                PyValue::Int(PyInt::Small(i64::try_from(size).unwrap_or(i64::MAX))),
            ));
        }
        let settings = self.settings();
        if !settings.enabled {
            return direct_copy(src, dst, progress, cancel, chunk_size).await;
        }
        let mut guard = self.worker.lock().await;
        let request = request_line("copy", payload);
        let outcome = async {
            self.send(&mut guard, &request).await?;
            loop {
                let response = self
                    .read_response(&mut guard, settings.stall_timeout)
                    .await?;
                if let Some(p) = response.get("progress") {
                    if cancel.is_some_and(|c| c()) {
                        info!("复制已取消: {}", src.display());
                        shutdown(&mut guard).await;
                        return Ok(CopyOutcome::Aborted);
                    }
                    if let Some(cb) = progress.as_mut() {
                        let total = u64_of(p.get("total"));
                        let copied = u64_of(p.get("copied"));
                        #[allow(clippy::cast_precision_loss)]
                        cb(if total > 0 {
                            copied as f64 / total as f64 * 100.0
                        } else {
                            0.0
                        });
                    }
                    continue;
                }
                return finish(&response).map(|result| CopyOutcome::Copied {
                    copied: u64_of(result.get("copied")),
                    total: u64_of(result.get("total")),
                });
            }
        }
        .await;
        match outcome {
            Err(FsError::Protocol(message)) => {
                error!(
                    "文件系统代理复制通信异常: {} -> {} - {message}",
                    src.display(),
                    dst.display()
                );
                shutdown(&mut guard).await;
                Ok(CopyOutcome::Aborted)
            }
            Err(FsError::Os { errno, message }) if is_connection_errno(errno) => {
                error!(
                    "文件系统代理复制通信异常: {} -> {} - [Errno {errno}] {message}",
                    src.display(),
                    dst.display()
                );
                shutdown(&mut guard).await;
                Ok(CopyOutcome::Aborted)
            }
            other => other,
        }
    }

    /// 关闭子进程。
    pub async fn close(&self) {
        shutdown(&mut *self.worker.lock().await).await;
    }

    async fn call(&self, op: &str, payload: Vec<(&str, PyValue)>) -> Result<PyValue, FsError> {
        let settings = self.settings();
        if !settings.enabled {
            return direct(op, payload).await;
        }
        let request = request_line(op, payload);
        let mut guard = self.worker.lock().await;
        match self.request(&mut guard, &request, settings.timeout).await {
            Err(FsError::Protocol(message)) => {
                debug!("文件系统代理通信异常，重启后重试: {op} - {message}");
                shutdown(&mut guard).await;
                self.request(&mut guard, &request, settings.timeout).await
            }
            Err(FsError::Os { errno, message }) if is_connection_errno(errno) => {
                debug!("文件系统代理通信异常，重启后重试: {op} - [Errno {errno}] {message}");
                shutdown(&mut guard).await;
                self.request(&mut guard, &request, settings.timeout).await
            }
            other => other,
        }
    }

    async fn request(
        &self,
        guard: &mut Option<Worker>,
        request: &str,
        timeout: f64,
    ) -> Result<PyValue, FsError> {
        self.send(guard, request).await?;
        finish(&self.read_response(guard, timeout).await?)
    }

    async fn ensure_worker(&self, guard: &mut Option<Worker>) -> Result<(), FsError> {
        if let Some(worker) = guard.as_mut()
            && matches!(worker.child.try_wait(), Ok(None))
        {
            return Ok(());
        }
        shutdown(guard).await;
        let mut child = Command::new(&self.program)
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            // 单独成组：终端 Ctrl+C 或发给整组的停止信号不能打断正在移动的文件，由主进程收尾时关闭。
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| FsError::Protocol(format!("文件系统代理进程启动失败：{e}")))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.start_kill();
            return Err(FsError::Protocol("文件系统代理进程管道创建失败".into()));
        };
        debug!("文件系统代理进程已启动: pid={:?}", child.id());
        *guard = Some(Worker {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        });
        Ok(())
    }

    async fn send(&self, guard: &mut Option<Worker>, request: &str) -> Result<(), FsError> {
        self.ensure_worker(guard).await?;
        let worker = guard
            .as_mut()
            .ok_or_else(|| FsError::Protocol("文件系统代理进程未启动".into()))?;
        worker
            .stdin
            .write_all(request.as_bytes())
            .await
            .map_err(|e| FsError::Protocol(format!("写入请求失败：{e}")))?;
        worker
            .stdin
            .flush()
            .await
            .map_err(|e| FsError::Protocol(format!("写入请求失败：{e}")))
    }

    async fn read_response(
        &self,
        guard: &mut Option<Worker>,
        timeout: f64,
    ) -> Result<PyValue, FsError> {
        let worker = guard
            .as_mut()
            .ok_or_else(|| FsError::Protocol("文件系统代理进程未启动".into()))?;
        let mut line = Vec::new();
        let wait = Duration::try_from_secs_f64(timeout.max(0.0)).unwrap_or(Duration::MAX);
        let read = tokio::time::timeout(wait, worker.stdout.read_until(b'\n', &mut line)).await;
        match read {
            Err(_) => {
                let seconds = seconds_text(timeout);
                error!("文件系统操作 {seconds} 秒无响应，判定挂载挂死，正在回收代理进程");
                shutdown(guard).await;
                Err(FsError::Timeout {
                    message: format!("文件系统操作超过 {seconds} 秒无响应，挂载可能已无响应"),
                })
            }
            Ok(Err(e)) => Err(FsError::Protocol(format!("读取响应失败：{e}"))),
            Ok(Ok(0)) => Err(FsError::Protocol("文件系统代理进程已退出".into())),
            Ok(Ok(_)) => {
                let text = PyStr::from_fs_bytes(&line);
                json::loads(&text.0).map_err(|e| FsError::Protocol(e.0))
            }
        }
    }
}

fn request_line(op: &str, payload: Vec<(&str, PyValue)>) -> String {
    let mut items = vec![("op", PyValue::Str(PyStr::from_text(op)))];
    items.extend(payload);
    let mut line = json::dumps(&dict(items));
    line.push('\n');
    line
}

fn finish(response: &PyValue) -> Result<PyValue, FsError> {
    if response.get("ok").is_some_and(PyValue::truthy) {
        return Ok(response.get("result").cloned().unwrap_or(PyValue::None));
    }
    let errno = int_of(response.get("errno"))
        .and_then(|v| i32::try_from(v).ok())
        .unwrap_or(0);
    let message = match response.get("error") {
        Some(v) if v.truthy() => v.py_str().to_string_lossy(),
        _ => "unknown error".to_owned(),
    };
    Err(FsError::Os { errno, message })
}

async fn shutdown(guard: &mut Option<Worker>) {
    let Some(mut worker) = guard.take() else {
        return;
    };
    drop(worker.stdin);
    if matches!(worker.child.try_wait(), Ok(Some(_))) {
        return;
    }
    let _ = worker.child.start_kill();
    if tokio::time::timeout(KILL_GRACE, worker.child.wait())
        .await
        .is_err()
    {
        warn!(
            "文件系统代理进程未能及时退出，交由系统回收: pid={:?}",
            worker.child.id()
        );
    }
}

/// 代理关闭时在进程内执行（阻塞线程池）。`stat` 只返回 Python 直接模式的字段。
async fn direct(op: &str, payload: Vec<(&str, PyValue)>) -> Result<PyValue, FsError> {
    let mut items = vec![("op", PyValue::Str(PyStr::from_text(op)))];
    items.extend(payload);
    let request = json::dumps(&dict(items));
    let op_name = op.to_owned();
    let response = tokio::task::spawn_blocking(move || {
        worker::handle_line(&PyStr::from_text(&request).0, &mut |_| {})
    })
    .await
    .map_err(|e| FsError::Protocol(format!("直接执行失败：{e}")))?;
    let mut result = finish(&response)?;
    if op_name == "stat"
        && let PyValue::Dict(items) = &mut result
    {
        items.retain(|(k, _)| !(k.eq_str("mtime_ns") || k.eq_str("ctime_ns")));
    }
    Ok(result)
}

async fn direct_copy(
    src: &Path,
    dst: &Path,
    mut progress: Option<&mut (dyn FnMut(f64) + Send)>,
    cancel: Option<&(dyn Fn() -> bool + Send + Sync)>,
    chunk_size: Option<u64>,
) -> Result<CopyOutcome, FsError> {
    use std::os::unix::fs::MetadataExt;
    use tokio::io::AsyncReadExt;

    let to_err = |e: std::io::Error| FsError::Os {
        errno: e.raw_os_error().unwrap_or(0),
        message: e
            .raw_os_error()
            .map_or_else(|| e.to_string(), worker::strerror),
    };
    let info = tokio::fs::metadata(src).await.map_err(to_err)?;
    let total = info.size();
    let mut reader = tokio::fs::File::open(src).await.map_err(to_err)?;
    let file = tokio::fs::File::create(dst).await.map_err(to_err)?;
    // 与辅助进程里的复制一样占着锁，见 `worker`
    let file = file.into_std().await;
    let _ = file.try_lock();
    let mut writer = tokio::fs::File::from_std(file);
    let chunk =
        usize::try_from(chunk_size.filter(|c| *c > 0).unwrap_or(1024 * 1024)).unwrap_or(1 << 20);
    let mut buffer = vec![0u8; chunk.min(64 * 1024 * 1024)];
    let mut copied: u64 = 0;
    loop {
        if cancel.is_some_and(|c| c()) {
            return Ok(CopyOutcome::Aborted);
        }
        let n = reader.read(&mut buffer).await.map_err(to_err)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buffer[..n]).await.map_err(to_err)?;
        copied += n as u64;
        if let Some(cb) = progress.as_mut()
            && total > 0
        {
            #[allow(clippy::cast_precision_loss)]
            cb(copied as f64 / total as f64 * 100.0);
        }
    }
    writer.flush().await.map_err(to_err)?;
    let writer = writer.into_std().await;
    let times = std::fs::FileTimes::new()
        .set_accessed(info.accessed().unwrap_or(std::time::SystemTime::UNIX_EPOCH))
        .set_modified(info.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH));
    writer.set_times(times).map_err(to_err)?;
    Ok(CopyOutcome::Direct)
}

/// 挂载表八进制转义（`\040` 等）解码。
fn unescape_mount(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        if field[i] == b'\\' {
            let digits = &field[i + 1..(i + 4).min(field.len())];
            if digits.len() == 3 && digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
                let value = digits
                    .iter()
                    .fold(0u32, |acc, d| acc * 8 + u32::from(d - b'0'));
                out.push(u8::try_from(value).unwrap_or(b'?'));
                i += 4;
                continue;
            }
        }
        out.push(field[i]);
        i += 1;
    }
    out
}

/// 按挂载表判断路径所属最深挂载点是否为 FUSE。
#[must_use]
pub fn is_fuse_mount(resolved: &Path, mounts: &[u8]) -> bool {
    let mut best: Option<(usize, Vec<u8>)> = None;
    for line in mounts.split(|b| *b == b'\n') {
        let fields: Vec<&[u8]> = line.split(|b| *b == b' ').collect();
        if fields.len() < 3 {
            continue;
        }
        let mountpoint = PathBuf::from(OsStr::from_bytes(&unescape_mount(fields[1])));
        if !resolved.starts_with(&mountpoint) {
            continue;
        }
        let depth = mountpoint.components().count();
        if best.as_ref().is_none_or(|(d, _)| depth > *d) {
            best = Some((depth, unescape_mount(fields[2])));
        }
    }
    best.is_some_and(|(_, fstype)| {
        let base = fstype.split(|b| *b == b'.').next().unwrap_or_default();
        matches!(base, b"fuse" | b"fuseblk" | b"zfuse")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuse_detection_uses_deepest_mount() {
        let mounts = b"/dev/sda1 / ext4 rw 0 0\nclouddrive /mnt/cd2 fuse.clouddrive rw 0 0\n/dev/sdb1 /mnt/cd2/local ext4 rw 0 0\nnas /mnt/my\\040nas zfuse rw 0 0\n";
        assert!(is_fuse_mount(Path::new("/mnt/cd2/movie.mkv"), mounts));
        assert!(!is_fuse_mount(Path::new("/mnt/cd2/local/x"), mounts));
        assert!(!is_fuse_mount(Path::new("/home/x"), mounts));
        assert!(is_fuse_mount(Path::new("/mnt/my nas/x"), mounts));
        assert!(!is_fuse_mount(Path::new("/mnt/cd2x"), mounts));
    }
}
