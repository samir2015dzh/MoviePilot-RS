//! 监控路径过滤（Python `watchfiles.DefaultFilter`）：忽略常见的版本库、缓存与编辑器临时文件。

use std::sync::LazyLock;

use regex::Regex;

/// 忽略的目录名（路径中任意一段命中即忽略）。
pub const IGNORE_DIRS: &[&str] = &[
    "__pycache__",
    ".git",
    ".hg",
    ".svn",
    ".tox",
    ".venv",
    ".idea",
    "node_modules",
    ".mypy_cache",
    ".pytest_cache",
    ".hypothesis",
];

/// 忽略的条目名模式（对最后一段做 `re.search`）。
pub const IGNORE_ENTITY_PATTERNS: &[&str] = &[
    r"\.py[cod]$",
    r"\.___jb_...___$",
    r"\.sw.$",
    "~$",
    r"^\.\#",
    r"^\.DS_Store$",
    r"^flycheck_",
];

static ENTITY_REGEXES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    IGNORE_ENTITY_PATTERNS
        .iter()
        // Python `re` 的 `$` 还能匹配末尾换行之前的位置。
        .map(|p| Regex::new(&p.replace('$', r"\n?\z")).expect("固定正则"))
        .collect()
});

/// 路径是否保留（`DefaultFilter()(change, path)`）。
#[must_use]
pub fn default_filter(path: &str) -> bool {
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if parts.iter().any(|p| IGNORE_DIRS.contains(p)) {
        return false;
    }
    let entity = parts.last().copied().unwrap_or_default();
    !ENTITY_REGEXES.iter().any(|r| r.is_match(entity))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_rules() {
        assert!(default_filter("/d/a.mkv"));
        assert!(!default_filter("/d/.git/a.mkv"));
        assert!(!default_filter("/d/a.mkv~"));
        assert!(!default_filter("/d/.a.mkv.swp"));
        assert!(!default_filter("/d/x.___jb_old___"));
        assert!(default_filter("/d/.gitx/a"));
    }
}
