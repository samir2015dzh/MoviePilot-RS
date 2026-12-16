//! Python `pathlib`/`posixpath` 在 POSIX 上的路径语义（按原始字节处理，兼容非 UTF-8 文件名）。
//!
//! - [`py_path`]：`str(PurePosixPath(s))`：折叠重复分隔符、去掉 `.` 段与末尾斜杠，保留 `..`；
//!   恰好两个前导斜杠保留为 `//`；空串为 `.`。
//! - [`name`]、[`parent`]、[`suffix`]、[`stem`]、[`with_suffix`]、[`with_name`]：与 Python 3.14 相同
//!   （`suffix` 先去掉前导点再找最后一个点，所以 `a.` 的后缀是 `.`）。
//! - [`normpath`]：`posixpath.normpath`（会消去 `..`）。
//! - [`realpath`]：`os.path.realpath(strict=False)`，逐段 `lstat`/`readlink`，末段可以不存在。

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

fn os(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes))
}

/// 拆成根（`""`、`"/"` 或 `"//"`）与非空、非 `.` 的段。
fn parts(raw: &[u8]) -> (&'static [u8], Vec<&[u8]>) {
    let root: &'static [u8] = if raw.starts_with(b"//") && !raw.starts_with(b"///") {
        b"//"
    } else if raw.starts_with(b"/") {
        b"/"
    } else {
        b""
    };
    let segments = raw
        .split(|b| *b == b'/')
        .filter(|s| !s.is_empty() && *s != b".")
        .collect();
    (root, segments)
}

fn join_parts(root: &[u8], segments: &[&[u8]]) -> Vec<u8> {
    let mut out = root.to_vec();
    for (index, segment) in segments.iter().enumerate() {
        if index > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(segment);
    }
    if out.is_empty() {
        out.push(b'.');
    }
    out
}

/// `PurePosixPath(raw)` 的规范文本。
#[must_use]
pub fn py_path(raw: impl AsRef<OsStr>) -> PathBuf {
    let (root, segments) = parts(raw.as_ref().as_bytes());
    os(join_parts(root, &segments))
}

/// `PurePosixPath(base) / child`（`child` 为绝对路径时取 `child`）。
#[must_use]
pub fn join(base: impl AsRef<OsStr>, child: impl AsRef<OsStr>) -> PathBuf {
    let child = child.as_ref().as_bytes();
    if child.starts_with(b"/") {
        return py_path(OsStr::from_bytes(child));
    }
    let mut raw = base.as_ref().as_bytes().to_vec();
    raw.push(b'/');
    raw.extend_from_slice(child);
    py_path(OsStr::from_bytes(&raw))
}

/// `PurePosixPath(raw).name`：最后一段；只有根或为 `.` 时为空。
#[must_use]
pub fn name(raw: impl AsRef<OsStr>) -> OsString {
    let (_, segments) = parts(raw.as_ref().as_bytes());
    segments
        .last()
        .map_or_else(OsString::new, |s| OsStr::from_bytes(s).to_owned())
}

/// `PurePosixPath(raw).parent`：去掉最后一段；只有根或 `.` 时为自身。
#[must_use]
pub fn parent(raw: impl AsRef<OsStr>) -> PathBuf {
    let (root, mut segments) = parts(raw.as_ref().as_bytes());
    segments.pop();
    os(join_parts(root, &segments))
}

/// Python 3.14 `PurePath.suffix`（以点开头；没有时为空）。
#[must_use]
pub fn suffix(file_name: impl AsRef<OsStr>) -> OsString {
    let bytes = file_name.as_ref().as_bytes();
    let trimmed = &bytes[bytes.iter().take_while(|b| **b == b'.').count()..];
    trimmed
        .iter()
        .rposition(|b| *b == b'.')
        .map_or_else(OsString::new, |i| {
            OsStr::from_bytes(&trimmed[i..]).to_owned()
        })
}

/// Python 3.14 `PurePath.stem`。
#[must_use]
pub fn stem(file_name: impl AsRef<OsStr>) -> OsString {
    let bytes = file_name.as_ref().as_bytes();
    if let Some(i) = bytes.iter().rposition(|b| *b == b'.') {
        let stem = &bytes[..i];
        if stem.iter().any(|b| *b != b'.') {
            return OsStr::from_bytes(stem).to_owned();
        }
    }
    bytes_to_os(bytes)
}

fn bytes_to_os(bytes: &[u8]) -> OsString {
    OsStr::from_bytes(bytes).to_owned()
}

/// `PurePath.with_name(new)`；名称非法（空、含 `/`、为 `.`）或路径没有名称时为 `None`（Python `ValueError`）。
#[must_use]
pub fn with_name(raw: impl AsRef<OsStr>, new_name: impl AsRef<OsStr>) -> Option<PathBuf> {
    let new_name = new_name.as_ref().as_bytes();
    if new_name.is_empty() || new_name.contains(&b'/') || new_name == b"." {
        return None;
    }
    let (root, mut segments) = parts(raw.as_ref().as_bytes());
    let last = segments.last_mut()?;
    *last = new_name;
    Some(os(join_parts(root, &segments)))
}

/// `PurePath.with_suffix(suffix)`；词干为空或后缀不以点开头时为 `None`（Python `ValueError`）。
#[must_use]
pub fn with_suffix(raw: impl AsRef<OsStr>, new_suffix: impl AsRef<OsStr>) -> Option<PathBuf> {
    let raw = raw.as_ref();
    let new_suffix = new_suffix.as_ref().as_bytes();
    let stem = stem(name(raw));
    if stem.is_empty() || (!new_suffix.is_empty() && !new_suffix.starts_with(b".")) {
        return None;
    }
    let mut new_name = stem.into_vec();
    new_name.extend_from_slice(new_suffix);
    with_name(raw, OsStr::from_bytes(&new_name))
}

/// `PurePosixPath(path).is_relative_to(root)`（按段比较，两者都先规范化）。
#[must_use]
pub fn is_relative_to(path: impl AsRef<OsStr>, root: impl AsRef<OsStr>) -> bool {
    let (path_root, path_segments) = parts(path.as_ref().as_bytes());
    let (root_root, root_segments) = parts(root.as_ref().as_bytes());
    path_root == root_root
        && path_segments.len() >= root_segments.len()
        && path_segments[..root_segments.len()] == root_segments[..]
}

/// `posixpath.normpath`。
#[must_use]
pub fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let initial = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else {
        usize::from(path.starts_with('/'))
    };
    let mut components: Vec<&str> = Vec::new();
    for component in path.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component != ".."
            || (initial == 0 && components.is_empty())
            || components.last() == Some(&"..")
        {
            components.push(component);
        } else if !components.is_empty() {
            components.pop();
        }
    }
    let joined = components.join("/");
    let out = format!("{}{joined}", "/".repeat(initial));
    if out.is_empty() { ".".to_owned() } else { out }
}

/// `os.path.expanduser`（`Path.expanduser` 在无法确定主目录时报错，这里返回 `None`）。
#[must_use]
pub fn expanduser(path: &str) -> Option<String> {
    if !path.starts_with('~') {
        return Some(path.to_owned());
    }
    let end = path[1..].find('/').map_or(path.len(), |i| i + 1);
    let home = if end == 1 {
        match std::env::var_os("HOME") {
            Some(home) => home.to_string_lossy().into_owned(),
            None => passwd_home(None)?,
        }
    } else {
        passwd_home(Some(&path[1..end]))?
    };
    let home = home.trim_end_matches('/');
    let out = format!("{home}{}", &path[end..]);
    Some(if out.is_empty() { "/".to_owned() } else { out })
}

/// 从 `/etc/passwd` 读取用户主目录（`None` 为当前用户）。
fn passwd_home(user: Option<&str>) -> Option<String> {
    let text = std::fs::read_to_string("/etc/passwd").ok()?;
    let uid = rustix::process::getuid().as_raw().to_string();
    text.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 7 {
            return None;
        }
        let matched = match user {
            Some(name) => fields[0] == name,
            None => fields[2] == uid,
        };
        matched.then(|| fields[5].to_owned())
    })
}

/// `os.path.realpath(path, strict=False)`；相对路径以当前目录为起点。
#[must_use]
pub fn realpath(path: impl AsRef<OsStr>) -> PathBuf {
    let filename = path.as_ref().as_bytes();
    let mut rest: Vec<Option<Vec<u8>>> = filename
        .split(|b| *b == b'/')
        .rev()
        .map(|s| Some(s.to_vec()))
        .collect();
    let mut part_count = rest.len();
    let mut current: Vec<u8> = if filename.starts_with(b"/") {
        b"/".to_vec()
    } else {
        std::env::current_dir().map_or_else(|_| b"/".to_vec(), |d| d.into_os_string().into_vec())
    };
    let mut seen: HashMap<Vec<u8>, Option<Vec<u8>>> = HashMap::new();
    while part_count > 0 {
        let Some(entry) = rest.pop() else { break };
        let Some(segment) = entry else {
            if let Some(Some(link)) = rest.pop() {
                seen.insert(link, Some(current.clone()));
            }
            continue;
        };
        part_count -= 1;
        if segment.is_empty() || segment == b"." {
            continue;
        }
        if segment == b".." {
            let cut = current.iter().rposition(|b| *b == b'/').unwrap_or(0);
            current.truncate(cut);
            if current.is_empty() {
                current.push(b'/');
            }
            continue;
        }
        let mut newpath = current.clone();
        if newpath != b"/" {
            newpath.push(b'/');
        }
        newpath.extend_from_slice(&segment);
        let newpath_os = OsStr::from_bytes(&newpath);
        let Ok(meta) = std::fs::symlink_metadata(newpath_os) else {
            current = newpath;
            continue;
        };
        if !meta.file_type().is_symlink() {
            current = newpath;
            continue;
        }
        if let Some(resolved) = seen.get(&newpath) {
            match resolved {
                Some(resolved) => current.clone_from(resolved),
                None => current = newpath,
            }
            continue;
        }
        let Ok(target) = std::fs::read_link(newpath_os) else {
            current = newpath;
            continue;
        };
        let target = target.into_os_string().into_vec();
        if target.starts_with(b"/") {
            current = b"/".to_vec();
        }
        seen.insert(newpath.clone(), None);
        rest.push(Some(newpath));
        rest.push(None);
        let target_parts: Vec<Option<Vec<u8>>> = target
            .split(|b| *b == b'/')
            .rev()
            .map(|s| Some(s.to_vec()))
            .collect();
        part_count += target_parts.len();
        rest.extend(target_parts);
    }
    os(current)
}

/// `Path(raw).as_posix()` 的字节形式。
#[must_use]
pub fn bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn pure_paths_match_python() {
        assert_eq!(s(&py_path("")), ".");
        assert_eq!(s(&py_path("/")), "/");
        assert_eq!(s(&py_path("//a//b/./c/")), "//a/b/c");
        assert_eq!(s(&py_path("///a/../b")), "/a/../b");
        assert_eq!(s(&join("/a", "b/c")), "/a/b/c");
        assert_eq!(s(&join("/a", "/b")), "/b");
        assert_eq!(name("/a/b.mkv/"), "b.mkv");
        assert_eq!(name("/"), "");
        assert_eq!(s(&parent("/a/b")), "/a");
        assert_eq!(s(&parent("/")), "/");
        assert_eq!(s(&parent("a")), ".");
        assert_eq!(suffix("a.tar.gz"), ".gz");
        assert_eq!(suffix(".hidden"), "");
        assert_eq!(suffix("a."), ".");
        assert_eq!(suffix("..a.b"), ".b");
        assert_eq!(stem("a.tar.gz"), "a.tar");
        assert_eq!(stem(".hidden"), ".hidden");
        assert_eq!(stem("a."), "a");
        assert_eq!(stem("..."), "...");
        assert_eq!(
            s(&with_suffix("/d/x.mkv", ".mkv.mp").unwrap()),
            "/d/x.mkv.mp"
        );
        assert_eq!(s(&with_suffix("/d/noext", ".mp").unwrap()), "/d/noext.mp");
        assert!(with_suffix("/", ".mp").is_none());
        assert!(is_relative_to("/r/a", "/r"));
        assert!(is_relative_to("/r", "/r/"));
        assert!(!is_relative_to("/rx/a", "/r"));
        assert_eq!(normpath("/a/../../b/./c//"), "/b/c");
        assert_eq!(normpath("a/../.."), "..");
        assert_eq!(normpath("//x/.."), "//");
        assert_eq!(normpath(""), ".");
    }
}
