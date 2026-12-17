//! 监控事件路径的纯规则：后缀匹配、蓝光原盘目录、`Path.parents` 与段数。

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use mp_storage::pathutil;

/// Python `str.casefold()`（扩展名比较用：Unicode 小写，`ß` 折叠为 `ss`）。
#[must_use]
pub fn casefold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .replace('ß', "ss")
}

/// `Path(path).suffix`（文本；非 UTF-8 字节按替换字符处理）。
#[must_use]
pub fn suffix(path: &Path) -> String {
    pathutil::suffix(pathutil::name(path))
        .to_string_lossy()
        .into_owned()
}

/// 路径后缀是否命中扩展名列表（大小写不敏感；没有后缀时不命中）。
#[must_use]
pub fn has_suffix_in(path: &Path, extensions: &[String]) -> bool {
    let suffix = suffix(path);
    if suffix.is_empty() {
        return false;
    }
    let folded = casefold(&suffix);
    extensions.iter().any(|ext| casefold(ext) == folded)
}

/// `Path(path).as_posix()`（规范化后的文本，非 UTF-8 字节按替换字符处理）。
#[must_use]
pub fn posix(path: &Path) -> String {
    pathutil::py_path(path).to_string_lossy().into_owned()
}

/// `Path(path).parents`：由近到远的全部祖先（不含自身；相对路径以 `.` 结束）。
#[must_use]
pub fn parents(path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut current = pathutil::py_path(path);
    loop {
        let parent = pathutil::parent(&current);
        if parent == current {
            break;
        }
        out.push(parent.clone());
        current = parent;
    }
    out
}

/// `len(Path(path).parts)`：根（如有）算一段。
#[must_use]
pub fn parts_len(path: &Path) -> usize {
    let normalized = pathutil::py_path(path);
    let bytes = normalized.as_os_str().as_bytes();
    if bytes == b"." {
        return 0;
    }
    let segments = bytes
        .split(|b| *b == b'/')
        .filter(|s| !s.is_empty())
        .count();
    segments + usize::from(bytes.starts_with(b"/"))
}

/// 是否蓝光原盘目录内的媒体流文件（路径含 `BDMV/STREAM`，大小写不敏感）。
#[must_use]
pub fn is_bluray_sub(path: &Path) -> bool {
    let text = posix(path).to_ascii_lowercase();
    text.contains("bdmv/stream") || text.contains("bdmv\\stream")
}

/// 蓝光原盘 `BDMV` 目录的上级目录。
#[must_use]
pub fn bluray_dir(path: &Path) -> Option<PathBuf> {
    parents(path)
        .into_iter()
        .find(|p| pathutil::name(p) == OsStr::new("BDMV"))
        .map(pathutil::parent)
}

/// `candidate in path.parents`。
#[must_use]
pub fn is_descendant_of_any<'a>(
    path: &Path,
    candidates: impl IntoIterator<Item = &'a PathBuf>,
) -> bool {
    let ancestors = parents(path);
    candidates
        .into_iter()
        .any(|c| ancestors.contains(&pathutil::py_path(c)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_rules() {
        assert!(has_suffix_in(Path::new("/a/B.MKV"), &[".mkv".into()]));
        assert!(!has_suffix_in(Path::new("/a/.mkv"), &[".mkv".into()]));
        assert_eq!(parts_len(Path::new("/a/b")), 3);
        assert_eq!(parts_len(Path::new("a/b")), 2);
        assert!(is_bluray_sub(Path::new("/x/Movie/bdmv/Stream/0.m2ts")));
        assert_eq!(
            bluray_dir(Path::new("/x/Movie/BDMV/STREAM/0.m2ts")),
            Some(PathBuf::from("/x/Movie"))
        );
        assert!(!is_descendant_of_any(
            Path::new("/a/bc/d"),
            &[PathBuf::from("/a/b")]
        ));
        assert!(is_descendant_of_any(
            Path::new("/a/b/d"),
            &[PathBuf::from("/a/b")]
        ));
    }
}
