//! `pathlib.PurePosixPath`/`PureWindowsPath` 的最小移植：规范化、`relative_to` 与拼接，供下载器路径映射使用。

/// 已解析的纯路径。
#[derive(Debug, Clone, PartialEq, Eq)]
struct PurePath {
    windows: bool,
    /// 盘符（仅 Windows）
    drive: String,
    /// 根（POSIX 为 `/` 或 `//`，Windows 为 `\`）
    root: String,
    /// 其余各段（已去掉空段与 `.`）
    tail: Vec<String>,
}

impl PurePath {
    fn posix(text: &str) -> Self {
        let root = if text.starts_with("//") && !text.starts_with("///") {
            "//"
        } else if text.starts_with('/') {
            "/"
        } else {
            ""
        };
        Self {
            windows: false,
            drive: String::new(),
            root: root.to_owned(),
            tail: split_parts(text, &['/']),
        }
    }

    /// 只把「盘符 + 根」形式的绝对路径当作 Windows 路径（`mapping_path`）。
    fn mapping(text: &str) -> Self {
        let mut chars = text.chars();
        let first = chars.next();
        let second = chars.next();
        let third = chars.next();
        if first.is_some_and(|c| c != '/' && c != '\\')
            && second == Some(':')
            && third.is_some_and(|c| c == '/' || c == '\\')
        {
            let drive_len = first.map_or(0, char::len_utf8) + 1;
            return Self {
                windows: true,
                drive: text[..drive_len].to_owned(),
                root: "\\".to_owned(),
                tail: split_parts(&text[drive_len..], &['/', '\\']),
            };
        }
        Self::posix(text)
    }

    fn anchor_key(&self) -> String {
        let anchor = format!("{}{}", self.drive, self.root);
        if self.windows {
            anchor.to_lowercase()
        } else {
            anchor
        }
    }

    fn part_eq(&self, a: &str, b: &str) -> bool {
        if self.windows {
            a.to_lowercase() == b.to_lowercase()
        } else {
            a == b
        }
    }

    /// `relative_to`（不允许向上回溯）：返回相对段，`other` 不是本路径或其祖先时为 `None`。
    fn relative_to(&self, other: &Self) -> Option<Vec<String>> {
        if self.windows != other.windows
            || self.anchor_key() != other.anchor_key()
            || other.tail.len() > self.tail.len()
        {
            return None;
        }
        let prefix_matches = self
            .tail
            .iter()
            .zip(&other.tail)
            .all(|(a, b)| self.part_eq(a, b));
        prefix_matches.then(|| self.tail[other.tail.len()..].to_vec())
    }

    fn as_posix(&self) -> String {
        let anchor = if self.windows {
            format!("{}/", self.drive)
        } else {
            self.root.clone()
        };
        let joined = self.tail.join("/");
        if anchor.is_empty() && joined.is_empty() {
            return ".".to_owned();
        }
        format!("{anchor}{joined}")
    }
}

fn split_parts(text: &str, separators: &[char]) -> Vec<String> {
    text.split(separators)
        .filter(|part| !part.is_empty() && *part != ".")
        .map(str::to_owned)
        .collect()
}

/// `PurePosixPath(text).as_posix()`（Linux 上 `Path(text).as_posix()`）。
#[must_use]
pub fn posix_normalize(text: &str) -> String {
    PurePath::posix(text).as_posix()
}

/// `(PurePosixPath(base) / name).relative_to(PurePosixPath(root)).as_posix()`，不在其下时为 `None`。
#[must_use]
pub fn posix_join_relative(base: &str, name: &str, root: &str) -> Option<String> {
    let joined = if name.starts_with('/') {
        PurePath::posix(name)
    } else {
        let mut base = PurePath::posix(base);
        base.tail.extend(split_parts(name, &['/']));
        base
    };
    let rel = joined.relative_to(&PurePath::posix(root))?;
    Some(if rel.is_empty() {
        ".".to_owned()
    } else {
        rel.join("/")
    })
}

/// `_DownloaderBase.__replace_path_prefix`：按路径自身格式替换完整前缀；盘符路径按 Windows 语义
/// （大小写不敏感、两种分隔符），其余按 POSIX；格式不同或不是前缀时为 `None`。
#[must_use]
pub fn replace_path_prefix(path: &str, source: &str, target: &str) -> Option<String> {
    let source = mp_config::py_strip(source);
    let target = mp_config::py_strip(target);
    if source.is_empty() || target.is_empty() {
        return None;
    }
    let path = PurePath::mapping(path);
    let suffix = path.relative_to(&PurePath::mapping(source))?;
    let mut joined = PurePath::posix(&PurePath::mapping(target).as_posix());
    joined.tail.extend(suffix);
    Some(joined.as_posix())
}

/// `FileURI.split_uri`：拆出存储前缀（单个 ASCII 字母视为盘符），无前缀时为 `local`。
#[must_use]
pub fn split_uri(uri: &str) -> (String, String) {
    if let Some((prefix, rest)) = uri.split_once(':') {
        let mut chars = prefix.chars();
        let valid = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
        let drive = prefix.len() == 1 && prefix.as_bytes()[0].is_ascii_alphabetic();
        if valid && !drive {
            return (prefix.to_owned(), rest.to_owned());
        }
    }
    ("local".to_owned(), uri.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_like_pathlib() {
        assert_eq!(posix_normalize("/a//b/./c/"), "/a/b/c");
        assert_eq!(posix_normalize("//a/b"), "//a/b");
        assert_eq!(posix_normalize("///a"), "/a");
        assert_eq!(posix_normalize(""), ".");
        assert_eq!(posix_normalize("a/../b"), "a/../b");
    }

    #[test]
    fn replaces_prefix_by_flavour() {
        assert_eq!(
            replace_path_prefix("z:\\media\\a", "Z:/media", "/z").as_deref(),
            Some("/z/a")
        );
        assert_eq!(
            replace_path_prefix("/a/b", "/a", "C:\\data").as_deref(),
            Some("C:/data/b")
        );
        assert_eq!(replace_path_prefix("/a", "/a", "/t").as_deref(), Some("/t"));
        assert_eq!(replace_path_prefix("C:/a/b", "/a", "/t"), None);
        assert_eq!(
            replace_path_prefix("/media/downloadsX/a", "/media/downloads", "/d"),
            None
        );
    }

    #[test]
    fn splits_storage_prefix() {
        assert_eq!(split_uri("my-nas:/x"), ("my-nas".into(), "/x".into()));
        assert_eq!(split_uri("Z:/x"), ("local".into(), "Z:/x".into()));
        assert_eq!(split_uri("/x:y"), ("local".into(), "/x:y".into()));
        assert_eq!(
            posix_join_relative("/d", "S/a.mkv", "/d/S").as_deref(),
            Some("a.mkv")
        );
        assert_eq!(
            posix_join_relative("/d", "a.mkv", "/d/a.mkv").as_deref(),
            Some(".")
        );
        assert_eq!(posix_join_relative("/d", "a.mkv", "/e"), None);
    }
}
