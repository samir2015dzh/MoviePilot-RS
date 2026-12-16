//! Python `pathlib.PurePosixPath` 的字符串运算（基于 `mp_storage::pathutil`）。

use mp_storage::pathutil;

fn text(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `str(PurePosixPath(raw))`：折叠重复分隔符、去掉 `.` 段与末尾斜杠，保留 `..`；空串为 `.`。
#[must_use]
pub fn normalize(raw: &str) -> String {
    text(&pathutil::py_path(raw))
}

/// `PurePosixPath(base) / child`（`child` 为绝对路径时取 `child`）。
#[must_use]
pub fn join(base: &str, child: &str) -> String {
    text(&pathutil::join(base, child))
}

/// `PurePosixPath(raw).name`。
#[must_use]
pub fn name(raw: &str) -> String {
    pathutil::name(raw).to_string_lossy().into_owned()
}

/// `PurePosixPath(raw).parent`。
#[must_use]
pub fn parent(raw: &str) -> String {
    text(&pathutil::parent(raw))
}

/// `PurePosixPath(raw).parents`（由近到远）。
#[must_use]
pub fn parents(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = normalize(raw);
    loop {
        let up = parent(&current);
        if up == current {
            break;
        }
        out.push(up.clone());
        current = up;
    }
    out
}

/// `PurePosixPath(name).suffix`。
#[must_use]
pub fn suffix(raw: &str) -> String {
    pathutil::suffix(name(raw)).to_string_lossy().into_owned()
}

/// `PurePosixPath(name).stem`。
#[must_use]
pub fn stem(raw: &str) -> String {
    pathutil::stem(name(raw)).to_string_lossy().into_owned()
}

/// `PurePosixPath(raw).is_relative_to(root)`（`root` 同样规范化）。
#[must_use]
pub fn is_relative_to(raw: &str, root: &str) -> bool {
    pathutil::is_relative_to(raw, root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_posix_semantics() {
        assert_eq!(normalize("./a//b/./c/"), "a/b/c");
        assert_eq!(normalize(""), ".");
        assert_eq!(join("/library", ""), "/library");
        assert_eq!(normalize(&join("/library", "/etc/x")), "/etc/x");
        assert_eq!(parents("a/b/c.mkv"), ["a/b", "a", "."]);
        assert_eq!(parents("/a/b"), ["/a", "/"]);
        assert_eq!(parents("x.mkv"), ["."]);
        assert_eq!(suffix("a/b.tar.gz"), ".gz");
        assert_eq!(stem("a/b.tar.gz"), "b.tar");
    }
}
