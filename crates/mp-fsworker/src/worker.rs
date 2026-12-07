//! 子进程端（Python `app/adapters/system/fsworker.py`）：逐行读取请求，执行白名单操作，逐行输出响应。
//!
//! 协议：
//!
//! - 请求 `{"op": "stat", "path": "/mnt/x.mkv"}`；空行忽略；行按 `\n`、`\r\n`、`\r` 分隔。
//! - 成功 `{"ok": true, "result": ...}`；复制先输出若干进度行 `{"ok": true, "progress": {"copied": n, "total": n}}`。
//! - 失败 `{"ok": false, "errno": 2, "error": "No such file or directory"}`；未知操作与非 `OSError`
//!   异常的 `errno` 为 0。
//!
//! 操作白名单与 Python 相同：`stat`、`lstat`、`realpath`、`exists`、`listdir`、`copy`、`count_entries`、
//! `has_file_suffix`、`rename`（拒绝跨设备）、`unlink`、`rmtree`、`ping`。复制只保留内容与时间戳，
//! 不复制权限。

use std::ffi::OsStr;
use std::fs::{self, File, FileTimes};
use std::io::{self, BufRead, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use crate::json::{self, PyInt, PyValue, dict};
use crate::pystr::{PyStr, casefold};

/// 默认复制块大小。
pub const DEFAULT_CHUNK_SIZE: usize = 1024 * 1024;
/// 默认进度间隔（秒）。
pub const DEFAULT_PROGRESS_INTERVAL: f64 = 1.0;
/// `count_entries` 默认上限。
pub const DEFAULT_MAX_CHECK: i64 = 10_000;
/// 跨设备重命名的错误号（`EXDEV`）。
pub const EXDEV: i32 = 18;
/// 跨设备重命名的错误文本。
pub const CROSS_DEVICE_MESSAGE: &str = "Cross-device rename is not handled by the proxy";

/// 操作失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpError {
    /// `OSError`：错误号与 `strerror`。
    Os(i32, String),
    /// 其他异常：`str(err)`。
    Other(String),
}

impl From<io::Error> for OpError {
    fn from(error: io::Error) -> Self {
        os_error(&error)
    }
}

/// `strerror` 文本（去掉 Rust 追加的 ` (os error N)`）。
#[must_use]
pub fn strerror(code: i32) -> String {
    let text = io::Error::from_raw_os_error(code).to_string();
    let suffix = format!(" (os error {code})");
    text.strip_suffix(&suffix).unwrap_or(&text).to_owned()
}

fn os_error(error: &io::Error) -> OpError {
    match error.raw_os_error() {
        Some(code) => OpError::Os(code, strerror(code)),
        None => OpError::Other(error.to_string()),
    }
}

type OpResult = Result<PyValue, OpError>;

fn key_error(key: &str) -> OpError {
    OpError::Other(format!("'{key}'"))
}

fn require<'a>(payload: &'a PyValue, key: &str) -> Result<&'a PyValue, OpError> {
    payload.get(key).ok_or_else(|| key_error(key))
}

/// 把参数转换为文件系统路径字节（Python `path_converter`）。
///
/// `func` 为 Python 报错时的函数名，`allowed` 为允许类型说明。
fn fs_path(value: &PyValue, func: &str, arg: &str, allowed: &str) -> Result<Vec<u8>, OpError> {
    let PyValue::Str(text) = value else {
        return Err(OpError::Other(format!(
            "{func}: {arg} should be {allowed}, not {}",
            value.type_name()
        )));
    };
    let bytes = text.to_fs_bytes().map_err(OpError::Other)?;
    if bytes.contains(&0) {
        return Err(OpError::Other(format!(
            "{func}: embedded null character in {arg}"
        )));
    }
    Ok(bytes)
}

const STAT_ALLOWED: &str = "string, bytes, os.PathLike or integer";
const LSTAT_ALLOWED: &str = "string, bytes or os.PathLike";
const LISTDIR_ALLOWED: &str = "string, bytes, os.PathLike, integer or None";

fn path_of(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

/// Python `st_mtime`：`sec + nsec * 1e-9`。
#[allow(clippy::cast_precision_loss)]
fn float_time(sec: i64, nsec: i64) -> f64 {
    sec as f64 + nsec as f64 * 1e-9
}

fn ns(sec: i64, nsec: i64) -> PyValue {
    let total = i128::from(sec) * 1_000_000_000 + i128::from(nsec);
    i64::try_from(total).map_or_else(
        |_| PyValue::Int(PyInt::Big(total.to_string())),
        |v| PyValue::Int(PyInt::Small(v)),
    )
}

fn uint(value: u64) -> PyValue {
    i64::try_from(value).map_or_else(
        |_| PyValue::Int(PyInt::Big(value.to_string())),
        |v| PyValue::Int(PyInt::Small(v)),
    )
}

fn stat_fields(meta: &fs::Metadata) -> Vec<(&'static str, PyValue)> {
    vec![
        ("size", uint(meta.size())),
        (
            "mtime",
            PyValue::Float(float_time(meta.mtime(), meta.mtime_nsec())),
        ),
        ("mtime_ns", ns(meta.mtime(), meta.mtime_nsec())),
        ("ctime_ns", ns(meta.ctime(), meta.ctime_nsec())),
        ("dev", uint(meta.dev())),
        ("ino", uint(meta.ino())),
    ]
}

fn op_stat(payload: &PyValue) -> OpResult {
    let path = fs_path(require(payload, "path")?, "stat", "path", STAT_ALLOWED)?;
    let meta = fs::metadata(path_of(&path))?;
    let mut fields = stat_fields(&meta);
    fields.push(("is_dir", PyValue::Bool(meta.is_dir())));
    fields.push(("is_file", PyValue::Bool(meta.is_file())));
    Ok(dict(fields))
}

fn op_lstat(payload: &PyValue) -> OpResult {
    let path = fs_path(require(payload, "path")?, "lstat", "path", LSTAT_ALLOWED)?;
    let meta = fs::symlink_metadata(path_of(&path))?;
    let mut fields = stat_fields(&meta);
    let kind = meta.file_type();
    fields.push(("is_dir", PyValue::Bool(kind.is_dir())));
    fields.push(("is_file", PyValue::Bool(kind.is_file())));
    fields.push(("is_symlink", PyValue::Bool(kind.is_symlink())));
    Ok(dict(fields))
}

fn op_exists(payload: &PyValue) -> OpResult {
    let path = fs_path(require(payload, "path")?, "stat", "path", STAT_ALLOWED)?;
    fs::metadata(path_of(&path))?;
    Ok(PyValue::Bool(true))
}

fn list_names(dir: &[u8]) -> Result<Vec<PyStr>, OpError> {
    let mut names = Vec::new();
    for entry in fs::read_dir(path_of(dir))? {
        names.push(PyStr::from_fs_bytes(entry?.file_name().as_bytes()));
    }
    Ok(names)
}

fn op_listdir(payload: &PyValue) -> OpResult {
    let value = require(payload, "path")?;
    let path = if matches!(value, PyValue::None) {
        b".".to_vec()
    } else {
        fs_path(value, "listdir", "path", LISTDIR_ALLOWED)?
    };
    let mut names = list_names(&path)?;
    names.sort();
    Ok(PyValue::List(names.into_iter().map(PyValue::Str).collect()))
}

// ---------------------------------------------------------------------------
// realpath（posixpath.realpath，strict=False）
// ---------------------------------------------------------------------------

const SEP: u32 = 0x2f;
const DOT: u32 = 0x2e;

/// `pathlib.Path(text)` 的规范化：合并重复斜杠、去掉 `.` 段与末尾斜杠，保留恰好两个前导斜杠。
fn pathlib_normalize(text: &[u32]) -> Vec<u32> {
    let leading = text.iter().take_while(|c| **c == SEP).count();
    let root: Vec<u32> = match leading {
        0 => Vec::new(),
        2 => vec![SEP, SEP],
        _ => vec![SEP],
    };
    let parts: Vec<&[u32]> = text
        .split(|c| *c == SEP)
        .filter(|part| !part.is_empty() && *part != [DOT])
        .collect();
    let mut out = root;
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            out.push(SEP);
        }
        out.extend_from_slice(part);
    }
    if out.is_empty() {
        out.push(DOT);
    }
    out
}

fn lstat_code_points(path: &[u32]) -> Result<Option<fs::Metadata>, OpError> {
    let bytes = fs_path(
        &PyValue::Str(PyStr(path.to_vec())),
        "lstat",
        "path",
        LSTAT_ALLOWED,
    )?;
    Ok(fs::symlink_metadata(path_of(&bytes)).ok())
}

fn cwd() -> Result<Vec<u32>, OpError> {
    let dir = std::env::current_dir()?;
    Ok(PyStr::from_fs_bytes(dir.as_os_str().as_bytes()).0)
}

fn realpath(filename: &[u32]) -> Result<Vec<u32>, OpError> {
    let mut rest: Vec<Option<Vec<u32>>> = filename
        .split(|c| *c == SEP)
        .map(|p| Some(p.to_vec()))
        .rev()
        .collect();
    let mut part_count = rest.len();
    let mut path: Vec<u32> = if filename.first() == Some(&SEP) {
        vec![SEP]
    } else {
        cwd()?
    };
    let mut seen: std::collections::HashMap<Vec<u32>, Option<Vec<u32>>> =
        std::collections::HashMap::new();
    while part_count > 0 {
        let Some(item) = rest.pop() else { break };
        let Some(name) = item else {
            if let Some(Some(link)) = rest.pop() {
                seen.insert(link, Some(path.clone()));
            }
            continue;
        };
        part_count -= 1;
        if name.is_empty() || name == [DOT] {
            continue;
        }
        if name == [DOT, DOT] {
            let cut = path.iter().rposition(|c| *c == SEP).unwrap_or(0);
            path.truncate(cut);
            if path.is_empty() {
                path.push(SEP);
            }
            continue;
        }
        let mut newpath = path.clone();
        if path != [SEP] {
            newpath.push(SEP);
        }
        newpath.extend_from_slice(&name);
        let Some(meta) = lstat_code_points(&newpath)? else {
            path = newpath;
            continue;
        };
        if !meta.file_type().is_symlink() {
            path = newpath;
            continue;
        }
        if let Some(resolved) = seen.get(&newpath) {
            if let Some(resolved) = resolved {
                path.clone_from(resolved);
            } else {
                path = newpath;
            }
            continue;
        }
        let bytes = PyStr(newpath.clone())
            .to_fs_bytes()
            .map_err(OpError::Other)?;
        let Ok(target) = fs::read_link(path_of(&bytes)) else {
            path = newpath;
            continue;
        };
        let target = PyStr::from_fs_bytes(target.as_os_str().as_bytes()).0;
        if target.first() == Some(&SEP) {
            path = vec![SEP];
        }
        seen.insert(newpath.clone(), None);
        rest.push(Some(newpath));
        rest.push(None);
        let parts: Vec<Option<Vec<u32>>> = target
            .split(|c| *c == SEP)
            .map(|p| Some(p.to_vec()))
            .rev()
            .collect();
        part_count += parts.len();
        rest.extend(parts);
    }
    Ok(path)
}

fn op_realpath(payload: &PyValue) -> OpResult {
    let value = require(payload, "path")?;
    let PyValue::Str(text) = value else {
        return Err(OpError::Other(format!(
            "argument should be a str or an os.PathLike object where __fspath__ returns a str, not '{}'",
            value.type_name()
        )));
    };
    let normalized = pathlib_normalize(&text.0);
    let resolved = realpath(&normalized)?;
    Ok(PyValue::Str(PyStr(pathlib_normalize(&resolved))))
}

// ---------------------------------------------------------------------------
// copy
// ---------------------------------------------------------------------------

fn positive_int(value: Option<&PyValue>, default: i64) -> i64 {
    match value {
        Some(v) if v.truthy() => match v {
            PyValue::Int(i) => i.saturating_i64(),
            PyValue::Bool(true) => 1,
            #[allow(clippy::cast_possible_truncation)]
            PyValue::Float(f) => *f as i64,
            _ => default,
        },
        _ => default,
    }
}

fn op_copy(payload: &PyValue, emit: &mut dyn FnMut(&PyValue)) -> OpResult {
    let src_value = require(payload, "src")?;
    let dst_value = require(payload, "dst")?;
    let chunk = positive_int(
        payload.get("chunk_size"),
        i64::try_from(DEFAULT_CHUNK_SIZE).unwrap_or(1 << 20),
    );
    let interval = match payload.get("progress_interval") {
        Some(PyValue::Float(f)) if *f != 0.0 => *f,
        #[allow(clippy::cast_precision_loss)]
        Some(PyValue::Int(i)) if i.saturating_i64() != 0 => i.saturating_i64() as f64,
        _ => DEFAULT_PROGRESS_INTERVAL,
    };
    let src = fs_path(src_value, "stat", "path", STAT_ALLOWED)?;
    let info = fs::metadata(path_of(&src))?;
    let total = info.size();
    let progress = |copied: u64| {
        dict(vec![
            ("ok", PyValue::Bool(true)),
            (
                "progress",
                dict(vec![("copied", uint(copied)), ("total", uint(total))]),
            ),
        ])
    };
    emit(&progress(0));
    let mut last_emit = Instant::now();
    let mut reader = File::open(path_of(&src))?;
    if reader.metadata()?.is_dir() {
        return Err(OpError::Os(21, strerror(21)));
    }
    let dst = match dst_value {
        PyValue::Str(text) => {
            let bytes = text.to_fs_bytes().map_err(OpError::Other)?;
            if bytes.contains(&0) {
                return Err(OpError::Other("embedded null byte".into()));
            }
            bytes
        }
        other => {
            return Err(OpError::Other(format!(
                "expected str, bytes or os.PathLike object, not {}",
                other.type_name()
            )));
        }
    };
    let mut writer = File::create(path_of(&dst))?;
    let chunk = usize::try_from(chunk.max(1)).unwrap_or(DEFAULT_CHUNK_SIZE);
    let mut buffer = vec![0u8; chunk.min(64 * 1024 * 1024)];
    let mut copied: u64 = 0;
    loop {
        let read = read_full(&mut reader, &mut buffer)?;
        if read == 0 {
            break;
        }
        writer.write_all(&buffer[..read])?;
        copied += read as u64;
        if last_emit.elapsed().as_secs_f64() >= interval {
            last_emit = Instant::now();
            emit(&progress(copied));
        }
    }
    let atime = system_time(info.atime(), info.atime_nsec());
    let mtime = system_time(info.mtime(), info.mtime_nsec());
    writer.set_times(FileTimes::new().set_accessed(atime).set_modified(mtime))?;
    drop(writer);
    Ok(dict(vec![("copied", uint(copied)), ("total", uint(total))]))
}

/// 读满缓冲区或到达文件末尾（`BufferedReader.read(n)`）。
fn read_full(reader: &mut File, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn system_time(sec: i64, nsec: i64) -> SystemTime {
    let nanos = u32::try_from(nsec.clamp(0, 999_999_999)).unwrap_or(0);
    if sec >= 0 {
        SystemTime::UNIX_EPOCH + Duration::new(sec.unsigned_abs(), nanos)
    } else {
        SystemTime::UNIX_EPOCH - Duration::new(sec.unsigned_abs(), 0) + Duration::new(0, nanos)
    }
}

// ---------------------------------------------------------------------------
// os.walk
// ---------------------------------------------------------------------------

/// `os.walk(top)` 自顶向下的一层：(目录名列表, 非目录名列表)。
struct WalkLevel {
    top: Vec<u8>,
    dirs: Vec<Vec<u8>>,
    files: Vec<Vec<u8>>,
}

fn join(top: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = top.to_vec();
    if !out.is_empty() && !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

/// 按 Python 3.14 `os.walk(top, topdown=True, followlinks=False)` 的顺序遍历；
/// `visit` 返回 `false` 时停止。`raise_errors` 对应 `onerror` 抛出。
fn walk(
    top: &[u8],
    raise_errors: bool,
    visit: &mut dyn FnMut(&WalkLevel) -> bool,
) -> Result<(), OpError> {
    let mut stack = vec![top.to_vec()];
    while let Some(current) = stack.pop() {
        let entries = match fs::read_dir(path_of(&current)) {
            Ok(entries) => entries,
            Err(err) => {
                if raise_errors {
                    return Err(os_error(&err));
                }
                continue;
            }
        };
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        let mut failed = None;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    failed = Some(err);
                    break;
                }
            };
            let name = entry.file_name().as_bytes().to_vec();
            let is_dir = match entry.file_type() {
                Ok(kind) if kind.is_symlink() => {
                    fs::metadata(entry.path()).is_ok_and(|m| m.is_dir())
                }
                Ok(kind) => kind.is_dir(),
                Err(_) => false,
            };
            if is_dir {
                dirs.push(name);
            } else {
                files.push(name);
            }
        }
        if let Some(err) = failed {
            if raise_errors {
                return Err(os_error(&err));
            }
            continue;
        }
        let level = WalkLevel {
            top: current,
            dirs,
            files,
        };
        if !visit(&level) {
            return Ok(());
        }
        for name in level.dirs.iter().rev() {
            let child = join(&level.top, name);
            let is_link =
                fs::symlink_metadata(path_of(&child)).is_ok_and(|m| m.file_type().is_symlink());
            if !is_link {
                stack.push(child);
            }
        }
    }
    Ok(())
}

fn walk_top(value: &PyValue) -> Result<Vec<u8>, OpError> {
    let PyValue::Str(_) = value else {
        return Err(OpError::Other(format!(
            "expected str, bytes or os.PathLike object, not {}",
            value.type_name()
        )));
    };
    fs_path(value, "scandir", "path", LISTDIR_ALLOWED)
}

fn op_count_entries(payload: &PyValue) -> OpResult {
    let top = walk_top(require(payload, "path")?)?;
    let max_check = positive_int(payload.get("max_check"), DEFAULT_MAX_CHECK);
    let (mut file_count, mut dir_count) = (0_i64, 0_i64);
    walk(&top, false, &mut |level| {
        file_count += i64::try_from(level.files.len()).unwrap_or(i64::MAX);
        dir_count += i64::try_from(level.dirs.len()).unwrap_or(i64::MAX);
        file_count <= max_check
    })?;
    Ok(dict(vec![
        ("file_count", PyValue::Int(PyInt::Small(file_count))),
        ("dir_count", PyValue::Int(PyInt::Small(dir_count))),
    ]))
}

/// `pathlib.PurePath(name).suffix`（3.14）：去掉前导点后取最后一个点起的部分。
fn suffix(name: &[u32]) -> &[u32] {
    let stripped_start = name.iter().take_while(|c| **c == DOT).count();
    let stripped = &name[stripped_start..];
    stripped
        .iter()
        .rposition(|c| *c == DOT)
        .map_or(&[][..], |i| &stripped[i..])
}

fn op_has_file_suffix(payload: &PyValue) -> OpResult {
    // Python 先算 `{ext.casefold() for ext in payload["extensions"]}`，再遍历 `payload["path"]`。
    let extensions = require(payload, "extensions")?;
    let suffixes: Vec<Vec<u32>> = match extensions {
        PyValue::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    PyValue::Str(s) => out.push(casefold(&s.0)),
                    other => {
                        return Err(OpError::Other(format!(
                            "'{}' object has no attribute 'casefold'",
                            other.type_name()
                        )));
                    }
                }
            }
            out
        }
        // 遍历字典得到键，遍历字符串得到单个字符。
        PyValue::Dict(items) => items.iter().map(|(k, _)| casefold(&k.0)).collect(),
        PyValue::Str(s) => s.0.iter().map(|c| casefold(&[*c])).collect(),
        other => {
            return Err(OpError::Other(format!(
                "'{}' object is not iterable",
                other.type_name()
            )));
        }
    };
    Ok(PyValue::Bool(has_suffix_with(payload, &suffixes)?))
}

fn has_suffix_with(payload: &PyValue, suffixes: &[Vec<u32>]) -> Result<bool, OpError> {
    let top = walk_top(require(payload, "path")?)?;
    let mut found = false;
    walk(&top, true, &mut |level| {
        found = level.files.iter().any(|name| {
            let name = PyStr::from_fs_bytes(name);
            let suffix = casefold(suffix(&name.0));
            suffixes.contains(&suffix)
        });
        !found
    })?;
    Ok(found)
}

// ---------------------------------------------------------------------------
// rename / unlink / rmtree
// ---------------------------------------------------------------------------

/// `os.path.dirname`。
fn dirname(path: &[u8]) -> Vec<u8> {
    let cut = path.iter().rposition(|b| *b == b'/').map_or(0, |i| i + 1);
    let head = &path[..cut];
    if !head.is_empty() && head.iter().any(|b| *b != b'/') {
        let end = head.iter().rposition(|b| *b != b'/').map_or(0, |i| i + 1);
        return head[..end].to_vec();
    }
    head.to_vec()
}

fn op_rename(payload: &PyValue) -> OpResult {
    let src_value = require(payload, "src")?;
    let dst_value = require(payload, "dst")?;
    let src = fs_path(src_value, "lstat", "path", LSTAT_ALLOWED)?;
    let src_dev = fs::symlink_metadata(path_of(&src))?.dev();
    let PyValue::Str(dst_text) = dst_value else {
        return Err(OpError::Other(format!(
            "expected str, bytes or os.PathLike object, not {}",
            dst_value.type_name()
        )));
    };
    let dst_raw = dst_text.to_fs_bytes().map_err(OpError::Other)?;
    let mut parent = dirname(&dst_raw);
    if parent.is_empty() {
        parent = b".".to_vec();
    }
    let parent = fs_path(
        &PyValue::Str(PyStr::from_fs_bytes(&parent)),
        "stat",
        "path",
        STAT_ALLOWED,
    )?;
    if fs::metadata(path_of(&parent))?.dev() != src_dev {
        return Err(OpError::Os(EXDEV, CROSS_DEVICE_MESSAGE.into()));
    }
    let dst = fs_path(dst_value, "rename", "dst", "string, bytes or os.PathLike")?;
    fs::rename(path_of(&src), path_of(&dst))?;
    Ok(PyValue::Bool(true))
}

fn op_unlink(payload: &PyValue) -> OpResult {
    let path = fs_path(require(payload, "path")?, "unlink", "path", LSTAT_ALLOWED)?;
    fs::remove_file(path_of(&path))?;
    Ok(PyValue::Bool(true))
}

/// `shutil.rmtree(path, ignore_errors=True)`：符号链接与非目录不删除，其余尽力删除。
fn rmtree(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let child = entry.path();
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            if is_dir {
                rmtree(&child);
            } else {
                let _ = fs::remove_file(&child);
            }
        }
    }
    let _ = fs::remove_dir(path);
}

fn op_rmtree(payload: &PyValue) -> OpResult {
    let value = require(payload, "path")?;
    let PyValue::Str(text) = value else {
        return Ok(PyValue::Bool(true));
    };
    if let Ok(bytes) = text.to_fs_bytes()
        && !bytes.contains(&0)
    {
        rmtree(path_of(&bytes));
    }
    Ok(PyValue::Bool(true))
}

// ---------------------------------------------------------------------------
// 请求循环
// ---------------------------------------------------------------------------

/// 白名单操作名。
pub const OPS: &[&str] = &[
    "stat",
    "lstat",
    "realpath",
    "exists",
    "listdir",
    "copy",
    "count_entries",
    "has_file_suffix",
    "rename",
    "unlink",
    "rmtree",
    "ping",
];

fn dispatch(op: &str, payload: &PyValue, emit: &mut dyn FnMut(&PyValue)) -> OpResult {
    match op {
        "stat" => op_stat(payload),
        "lstat" => op_lstat(payload),
        "realpath" => op_realpath(payload),
        "exists" => op_exists(payload),
        "listdir" => op_listdir(payload),
        "copy" => op_copy(payload, emit),
        "count_entries" => op_count_entries(payload),
        "has_file_suffix" => op_has_file_suffix(payload),
        "rename" => op_rename(payload),
        "unlink" => op_unlink(payload),
        "rmtree" => op_rmtree(payload),
        _ => Ok(PyValue::Bool(true)),
    }
}

fn failure(errno: i64, error: PyStr) -> PyValue {
    dict(vec![
        ("ok", PyValue::Bool(false)),
        ("errno", PyValue::Int(PyInt::Small(errno))),
        ("error", PyValue::Str(error)),
    ])
}

fn other_failure(text: &str) -> PyValue {
    failure(0, PyStr::from_text(text))
}

/// 处理一行请求：先通过 `emit` 输出进度行，返回终态响应。
pub fn handle_line(line: &[u32], emit: &mut dyn FnMut(&PyValue)) -> PyValue {
    let payload = match json::loads(line) {
        Ok(payload) => payload,
        Err(err) => return other_failure(&err.0),
    };
    let PyValue::Dict(_) = payload else {
        return other_failure(&format!(
            "'{}' object has no attribute 'get'",
            payload.type_name()
        ));
    };
    let op_value = payload.get("op");
    let handler = match op_value {
        Some(PyValue::Str(op)) => OPS.iter().copied().find(|name| op.eq_str(name)),
        Some(value @ (PyValue::List(_) | PyValue::Dict(_))) => {
            let kind = value.type_name();
            return other_failure(&format!(
                "cannot use '{kind}' as a dict key (unhashable type: '{kind}')"
            ));
        }
        _ => None,
    };
    let Some(op) = handler else {
        let shown = op_value.map_or_else(|| PyStr::from_text("None"), PyValue::py_str);
        return failure(0, PyStr::from_text("unknown op: ").concat(&shown.0));
    };
    match dispatch(op, &payload, emit) {
        Ok(result) => dict(vec![("ok", PyValue::Bool(true)), ("result", result)]),
        Err(OpError::Os(code, text)) => {
            let text = if text.is_empty() {
                strerror(code)
            } else {
                text
            };
            failure(i64::from(code), PyStr::from_text(&text))
        }
        Err(OpError::Other(text)) => other_failure(&text),
    }
}

/// 把输入按 Python 通用换行（`\n`、`\r\n`、`\r`）切成行。
fn split_universal(buffer: &[u8]) -> (Vec<Vec<u8>>, usize) {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < buffer.len() {
        match buffer[i] {
            b'\n' => {
                lines.push(buffer[start..i].to_vec());
                start = i + 1;
            }
            b'\r' => {
                if i + 1 == buffer.len() {
                    // 末尾的 `\r` 可能是 `\r\n` 的前半，等更多输入。
                    break;
                }
                lines.push(buffer[start..i].to_vec());
                if buffer[i + 1] == b'\n' {
                    i += 1;
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    (lines, start)
}

/// 请求循环：读到输入结束为止，任何错误都不退出（输出管道断开除外）。
///
/// # Errors
///
/// 只在读写管道失败时返回。
pub fn run(input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let mut input = input;
    let mut pending: Vec<u8> = Vec::new();
    let mut eof = false;
    while !eof {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            eof = true;
        } else {
            pending.extend_from_slice(chunk);
            let n = chunk.len();
            input.consume(n);
        }
        let (lines, consumed) = if eof {
            let (mut lines, consumed) = split_universal(&pending);
            if consumed < pending.len() {
                let tail = &pending[consumed..];
                let tail = tail.strip_suffix(b"\r").unwrap_or(tail);
                lines.push(tail.to_vec());
            }
            (lines, pending.len())
        } else {
            split_universal(&pending)
        };
        pending.drain(..consumed);
        for raw in lines {
            let line = PyStr::from_fs_bytes(&raw);
            let stripped = line.strip();
            if stripped.is_empty() {
                continue;
            }
            let mut write_error = None;
            let response = handle_line(stripped, &mut |progress| {
                if write_error.is_none()
                    && let Err(err) = write_line(&mut output, progress)
                {
                    write_error = Some(err);
                }
            });
            if let Some(err) = write_error {
                return Err(err);
            }
            write_line(&mut output, &response)?;
        }
    }
    Ok(())
}

fn write_line(output: &mut impl Write, value: &PyValue) -> io::Result<()> {
    let mut text = json::dumps(value);
    text.push('\n');
    output.write_all(text.as_bytes())?;
    output.flush()
}

/// 子命令入口：标准输入输出上运行请求循环。
///
/// # Errors
///
/// 管道读写失败。
pub fn run_stdio() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    run(stdin.lock(), stdout.lock())
}
