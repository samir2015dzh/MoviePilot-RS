//! 本地文件系统原语（Python `app/adapters/system/host.py` 的 `SystemUtils` 相关部分）。
//!
//! 返回值沿用 Python 的 `(状态码, 错误信息)` 约定：[`SysResult`] 为 `Ok(())` 或带错误信息的 `Err`。
//! 写时复制克隆（`FICLONE`）通过 [`ReflinkFn`] 注入，测试可替换为模拟实现。

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::pathutil;

/// 系统操作结果：失败时为错误信息（Python 返回 `(-1, str(err))`）。
pub type SysResult = Result<(), String>;

/// `_reflink_copy(src, dest)`：把 `src` 克隆到新建的 `dest`。
pub type ReflinkFn = Arc<dyn Fn(&Path, &Path) -> SysResult + Send + Sync>;

/// Python `OSError` 的文本：`[Errno N] 描述`（带文件名时附 `: 'path'`）。
#[must_use]
pub fn os_error_text(error: &io::Error, filename: Option<&Path>) -> String {
    match error.raw_os_error() {
        Some(code) => {
            let base = format!("[Errno {code}] {}", mp_fsworker::worker::strerror(code));
            match filename {
                Some(path) => format!("{base}: '{}'", path.display()),
                None => base,
            }
        }
        None => error.to_string(),
    }
}

/// `Path.exists()`：跟随符号链接，任何错误都视为不存在。
#[must_use]
pub fn exists(path: &Path) -> bool {
    fs::metadata(path).is_ok()
}

/// `Path.is_symlink()`。
#[must_use]
pub fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// `Path.is_dir()`（跟随符号链接）。
#[must_use]
pub fn is_dir(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_dir())
}

/// `Path.is_file()`（跟随符号链接）。
#[must_use]
pub fn is_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

/// `shutil.copystat`：复制访问/修改时间与权限位。
pub fn copystat(src: &Path, dest: &Path) -> io::Result<()> {
    let meta = fs::metadata(src)?;
    let file = File::open(dest)?;
    let times = fs::FileTimes::new()
        .set_accessed(meta.accessed()?)
        .set_modified(meta.modified()?);
    file.set_times(times)?;
    fs::set_permissions(dest, fs::Permissions::from_mode(meta.mode() & 0o7777))
}

/// `shutil.copy2`：复制内容与元数据。
pub fn copy2(src: &Path, dest: &Path) -> io::Result<()> {
    fs::copy(src, dest)?;
    copystat(src, dest)
}

/// `shutil.move(src, dst)`：目标是目录时移入其中（同名已存在报错）；先 `rename`，失败后复制再删除源。
pub fn shutil_move(src: &Path, dst: &Path) -> SysResult {
    let mut real_dst = dst.to_path_buf();
    if is_dir(dst) {
        let name = pathutil::name(src.as_os_str());
        real_dst = pathutil::join(dst, &name);
        if exists(&real_dst) {
            return Err(format!(
                "Destination path '{}' already exists",
                real_dst.display()
            ));
        }
    }
    match fs::rename(src, &real_dst) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            let meta = fs::symlink_metadata(src).map_err(|e| os_error_text(&e, Some(src)))?;
            if meta.file_type().is_symlink() {
                let target = fs::read_link(src).map_err(|e| os_error_text(&e, Some(src)))?;
                std::os::unix::fs::symlink(&target, &real_dst)
                    .map_err(|e| os_error_text(&e, Some(&real_dst)))?;
                fs::remove_file(src).map_err(|e| os_error_text(&e, Some(src)))
            } else if meta.is_dir() {
                Err(os_error_text(&rename_error, Some(src)))
            } else {
                copy2(src, &real_dst).map_err(|e| os_error_text(&e, Some(src)))?;
                fs::remove_file(src).map_err(|e| os_error_text(&e, Some(src)))
            }
        }
    }
}

/// `SystemUtils.link`：先在 `目标名 + 后缀 + .mp` 建硬链接，再移到目标（覆盖已有文件）。
pub fn link(src: &Path, dest: &Path) -> SysResult {
    let suffix = pathutil::suffix(pathutil::name(dest.as_os_str()));
    let mut new_suffix = suffix.into_encoded_bytes();
    new_suffix.extend_from_slice(b".mp");
    let tmp = pathutil::with_suffix(dest.as_os_str(), OsStr::from_bytes(&new_suffix))
        .ok_or_else(|| format!("{} has an empty name", dest.display()))?;
    if exists(&tmp) {
        fs::remove_file(&tmp).map_err(|e| os_error_text(&e, Some(&tmp)))?;
    }
    fs::hard_link(src, &tmp).map_err(|e| {
        let code = e.raw_os_error().unwrap_or(0);
        format!(
            "[Errno {code}] {}: '{}' -> '{}'",
            mp_fsworker::worker::strerror(code),
            tmp.display(),
            src.display()
        )
    })?;
    shutil_move(&tmp, dest)
}

/// `SystemUtils.softlink`：`dest.symlink_to(src)`。
pub fn softlink(src: &Path, dest: &Path) -> SysResult {
    std::os::unix::fs::symlink(src, dest).map_err(|e| {
        let code = e.raw_os_error().unwrap_or(0);
        format!(
            "[Errno {code}] {}: '{}' -> '{}'",
            mp_fsworker::worker::strerror(code),
            src.display(),
            dest.display()
        )
    })
}

/// Linux `ioctl(FICLONE)` 克隆并复制元数据（Python `SystemUtils._reflink_copy`）。
pub fn reflink_copy(src: &Path, dest: &Path) -> SysResult {
    let run = || -> io::Result<()> {
        let source = File::open(src)?;
        let target = File::create(dest)?;
        rustix::fs::ioctl_ficlone(&target, &source).map_err(io::Error::from)?;
        drop(target);
        copystat(src, dest)
    };
    run().map_err(|e| format!("Linux ioctl(FICLONE) 失败: {}", os_error_text(&e, None)))
}

/// 默认的克隆实现。
#[must_use]
pub fn default_reflink() -> ReflinkFn {
    Arc::new(reflink_copy)
}

/// `SystemUtils.reflink`：克隆到同目录隐藏暂存名 `.{name}.{token}.mp`，成功后移到目标。
pub fn reflink(src: &Path, dest: &Path, token: &str, clone: &ReflinkFn) -> SysResult {
    let mut tmp_name = b".".to_vec();
    tmp_name.extend_from_slice(pathutil::name(dest.as_os_str()).as_bytes());
    tmp_name.push(b'.');
    tmp_name.extend_from_slice(token.as_bytes());
    tmp_name.extend_from_slice(b".mp");
    let tmp = pathutil::with_name(dest.as_os_str(), OsStr::from_bytes(&tmp_name))
        .ok_or_else(|| format!("{} has an empty name", dest.display()))?;
    let cleanup = |tmp: &Path| {
        if exists(tmp) {
            let _ = fs::remove_file(tmp);
        }
    };
    if let Err(message) = clone(src, &tmp) {
        cleanup(&tmp);
        return Err(message);
    }
    shutil_move(&tmp, dest).inspect_err(|_| cleanup(&tmp))
}

/// `SystemUtils.is_same_disk`：两者都存在且设备号相同。
#[must_use]
pub fn is_same_disk(src: &Path, dest: &Path) -> bool {
    match (fs::metadata(src), fs::metadata(dest)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev(),
        _ => false,
    }
}

/// `SystemUtils.list_sub_directory`：直接子目录（跟随符号链接），跳过隐藏目录与 `@eaDir`；按目录读取顺序。
pub fn list_sub_directory(directory: &Path) -> io::Result<Vec<PathBuf>> {
    if !exists(directory) || is_file(directory) {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        if !is_dir(&path) || name.as_bytes().starts_with(b".") || name.as_bytes() == b"@eaDir" {
            continue;
        }
        out.push(path);
    }
    Ok(out)
}

/// `SystemUtils.list_sub_file`：直接子文件（跟随符号链接）；路径本身是文件时返回它自己。
pub fn list_sub_file(directory: &Path) -> io::Result<Vec<PathBuf>> {
    if !exists(directory) {
        return Ok(Vec::new());
    }
    if is_file(directory) {
        return Ok(vec![directory.to_path_buf()]);
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if is_file(&path) {
            out.push(path);
        }
    }
    Ok(out)
}

/// 挂载表八进制转义解码（`\040`）。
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

/// 挂载项：`(设备, 类型, 挂载点)`。
pub type MountEntry = (Vec<u8>, Vec<u8>, Vec<u8>);

/// 路径所属的最深挂载：`(设备, 类型, 挂载点)`。
#[must_use]
pub fn mount_entry(resolved: &Path, mounts: &[u8]) -> Option<MountEntry> {
    let mut best: Option<(usize, MountEntry)> = None;
    for line in mounts.split(|b| *b == b'\n') {
        let fields: Vec<&[u8]> = line.split(|b| *b == b' ').collect();
        if fields.len() < 3 {
            continue;
        }
        let mountpoint = unescape_mount(fields[1]);
        if !resolved.starts_with(Path::new(OsStr::from_bytes(&mountpoint))) {
            continue;
        }
        let depth = Path::new(OsStr::from_bytes(&mountpoint))
            .components()
            .count();
        if best.as_ref().is_none_or(|(d, _)| depth >= *d) {
            best = Some((
                depth,
                (
                    unescape_mount(fields[0]),
                    unescape_mount(fields[2]),
                    mountpoint,
                ),
            ));
        }
    }
    best.map(|(_, entry)| entry)
}

/// 按挂载信息判断网络文件系统（Python 对 `df -T` 输出做子串匹配）。
#[must_use]
pub fn is_network_mount(
    device: &[u8],
    fstype: &[u8],
    mountpoint: &[u8],
    include_local_fuse: bool,
) -> bool {
    let mut text = Vec::new();
    for part in [device, fstype, mountpoint] {
        text.extend_from_slice(part);
        text.push(b' ');
    }
    let text = String::from_utf8_lossy(&text).to_lowercase();
    if !include_local_fuse
        && ["fuse.shfs", "zfuse.zfsv", "fuseblk"]
            .iter()
            .any(|fs| text.contains(fs))
    {
        return false;
    }
    ["nfs", "cifs", "smbfs", "fuse", "sshfs", "ftpfs"]
        .iter()
        .any(|fs| text.contains(fs))
}

/// `SystemUtils.is_network_filesystem`：路径不存在时为否（`df` 失败），否则按其所属挂载判断。
#[must_use]
pub fn is_network_filesystem(directory: &Path) -> bool {
    is_network_filesystem_with(directory, false)
}

/// `SystemUtils.is_network_filesystem(directory, include_local_fuse)`：`include_local_fuse` 为真时本地 FUSE
/// 挂载（unRAID `shfs`、`zfuse`、`fuseblk`）也视为挂载文件系统。
#[must_use]
pub fn is_network_filesystem_with(directory: &Path, include_local_fuse: bool) -> bool {
    if !exists(directory) {
        return false;
    }
    let resolved = pathutil::realpath(directory.as_os_str());
    let Ok(mounts) = fs::read("/proc/self/mounts") else {
        return false;
    };
    mount_entry(&resolved, &mounts).is_some_and(|(device, fstype, mountpoint)| {
        is_network_mount(&device, &fstype, &mountpoint, include_local_fuse)
    })
}

/// 一组目录所在文件系统的 `(总量, 可用量)`（字节），按设备号去重，不存在的目录跳过
/// （Python `SystemUtils.space_usage` 的默认分支）。
#[must_use]
pub fn space_usage<P: AsRef<Path>>(paths: &[P]) -> (f64, f64) {
    let mut seen = HashSet::new();
    let (mut total, mut free) = (0.0, 0.0);
    for path in paths {
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            continue;
        }
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        if !seen.insert(meta.dev()) {
            continue;
        }
        if let Ok(stat) = rustix::fs::statvfs(path) {
            #[allow(clippy::cast_precision_loss)]
            {
                total += stat.f_blocks.saturating_mul(stat.f_frsize) as f64;
                free += stat.f_bavail.saturating_mul(stat.f_frsize) as f64;
            }
        }
    }
    (total, free)
}

/// 目录所在文件系统的单文件名字节上限（`pathconf(PC_NAME_MAX)`；查询失败或非正数时为 255）。
#[must_use]
pub fn name_max(directory: &Path) -> u64 {
    match rustix::fs::statvfs(directory) {
        Ok(stat) if stat.f_namemax > 0 => stat.f_namemax,
        _ => 255,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_mount_detection() {
        let mounts = b"/dev/sda1 / ext4 rw 0 0\n//nas/share /mnt/nas cifs rw 0 0\nshfs /mnt/user fuse.shfs rw 0 0\n";
        let (d, t, m) = mount_entry(Path::new("/mnt/nas/movie"), mounts).unwrap();
        assert!(is_network_mount(&d, &t, &m, false));
        let (d, t, m) = mount_entry(Path::new("/mnt/user/x"), mounts).unwrap();
        assert!(!is_network_mount(&d, &t, &m, false));
        let (d, t, m) = mount_entry(Path::new("/home"), mounts).unwrap();
        assert!(!is_network_mount(&d, &t, &m, false));
    }
}
