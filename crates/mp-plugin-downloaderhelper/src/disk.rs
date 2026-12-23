//! 任务的数据文件在本机还在不在。删种之前唯一的依据，分不清时一律不算“已删除”。

use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// 一次检查的上限；网络盘没有响应时当作分不清。
const LIMIT: Duration = Duration::from_secs(30);

/// 检查结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Presence {
    /// 保存目录可见、非空，而且任务的数据文件一个都不剩。
    Gone {
        /// 内容路径还在：只剩未下载完的 `*.!qB`、`.unwanted` 或空目录。
        leftovers: bool,
    },
    /// 还有数据文件，或者读目录出错。
    Remains,
    /// 在本机分不清，附原因。
    Unsure(&'static str),
}

/// 目录项：路径与是否为目录；符号链接不跟随，不算目录。
type Entries = Vec<(PathBuf, bool)>;

/// 可以用来比较和访问的绝对路径：规范化之后不能为空、不能是根目录，也不能含有 `..`。
#[must_use]
pub fn usable(path: &str) -> Option<PathBuf> {
    // 非 UTF-8 的文件名经下载器接口返回后带替换字符，拿它查一定“不存在”。
    if path.contains(['\u{fffd}', '\0']) || !path.starts_with('/') {
        return None;
    }
    let path = PathBuf::from(mp_downloader::pypath::posix_normalize(path));
    let mut parts = path.components();
    if parts.next() != Some(Component::RootDir) {
        return None;
    }
    let mut depth = 0;
    for part in parts {
        if !matches!(part, Component::Normal(_)) {
            return None;
        }
        depth += 1;
    }
    (depth > 0).then_some(path)
}

fn read(path: &Path) -> io::Result<Entries> {
    std::fs::read_dir(path)?
        .map(|entry| {
            let entry = entry?;
            Ok((entry.path(), entry.file_type()?.is_dir()))
        })
        .collect()
}

/// 未下载完的文件；只看后缀，名称里的 `[`、`*` 没有特殊含义。
fn unfinished(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().ends_with(b".!qB"))
}

fn unwanted(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == ".unwanted")
}

/// 目录里还有没有数据文件；读不了的目录按“有”处理。
fn has_files(root: &Path, list: &dyn Fn(&Path) -> io::Result<Entries>) -> bool {
    let mut waiting = vec![root.to_owned()];
    while let Some(dir) = waiting.pop() {
        if unwanted(&dir) {
            continue;
        }
        let Ok(entries) = list(&dir) else {
            return true;
        };
        for (path, is_dir) in entries {
            if is_dir {
                waiting.push(path);
            } else if !unfinished(&path) {
                return true;
            }
        }
    }
    false
}

fn inspect(save: &Path, content: &Path, list: &dyn Fn(&Path) -> io::Result<Entries>) -> Presence {
    if save == content {
        return Presence::Unsure("任务没有自己的目录，文件直接放在保存目录里");
    }
    if !content.starts_with(save) {
        return Presence::Unsure("内容路径不在保存目录里");
    }
    match list(save) {
        Ok(entries) if entries.is_empty() => {
            return Presence::Unsure("保存目录是空的，可能没有挂载");
        }
        Ok(_) => {}
        Err(cause) if cause.kind() == ErrorKind::NotFound => {
            return Presence::Unsure("保存目录在本机不存在，可能没有挂载或路径映射不对");
        }
        Err(_) => return Presence::Unsure("保存目录读取失败"),
    }
    match std::fs::symlink_metadata(content) {
        Err(cause) if cause.kind() == ErrorKind::NotFound => Presence::Gone { leftovers: false },
        Err(_) => Presence::Unsure("内容路径读取失败"),
        Ok(found) if found.is_dir() => {
            if has_files(content, list) {
                Presence::Remains
            } else {
                Presence::Gone { leftovers: true }
            }
        }
        Ok(found) if found.is_file() && unfinished(content) => Presence::Gone { leftovers: true },
        Ok(_) => Presence::Remains,
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let work = tokio::task::spawn_blocking(work);
    tokio::time::timeout(LIMIT, work).await.ok()?.ok()
}

/// 任务的数据文件还在不在；`save`、`content` 是本机路径（[`usable`] 的结果）。
pub async fn presence(save: PathBuf, content: PathBuf) -> Presence {
    blocking(move || inspect(&save, &content, &read))
        .await
        .unwrap_or(Presence::Unsure("检查文件超时"))
}

/// 路径确实不存在；还在、读取出错或超时都是 `false`。
pub async fn absent(path: PathBuf) -> bool {
    let gone = move || {
        std::fs::symlink_metadata(path).is_err_and(|cause| cause.kind() == ErrorKind::NotFound)
    };
    blocking(gone).await.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(names: &[(&str, bool)]) -> Entries {
        names
            .iter()
            .map(|(name, dir)| (PathBuf::from(name), *dir))
            .collect()
    }

    #[test]
    fn only_plain_absolute_paths_are_usable() {
        assert_eq!(usable("/d//a/./b/"), Some(PathBuf::from("/d/a/b")));
        for bad in [
            "",
            "/",
            "//",
            ".",
            "a/b",
            "/d/../a",
            "alist:/d",
            "C:/d",
            "/d/\u{fffd}.mkv",
        ] {
            assert_eq!(usable(bad), None, "{bad:?}");
        }
    }

    /// 读目录出错按“还有文件”处理，不管错在第几层。
    #[test]
    fn an_unreadable_directory_counts_as_files() {
        let denied = || io::Error::from(ErrorKind::PermissionDenied);
        assert!(has_files(Path::new("/d/a"), &|_| Err(denied())));
        assert!(has_files(Path::new("/d/a"), &|path| {
            if path == Path::new("/d/a") {
                Ok(entries(&[("/d/a/b", true)]))
            } else {
                Err(denied())
            }
        }));
        let save = Path::new("/d");
        let found = inspect(save, Path::new("/d/a"), &|_| Err(denied()));
        assert_eq!(found, Presence::Unsure("保存目录读取失败"));
    }

    #[test]
    fn only_unfinished_files_are_ignored() {
        let list = |names: &[(&str, bool)]| {
            let entries = entries(names);
            has_files(Path::new("/d/[a]*"), &move |path| {
                Ok(if path == Path::new("/d/[a]*") {
                    entries.clone()
                } else {
                    Vec::new()
                })
            })
        };
        assert!(!list(&[]));
        assert!(!list(&[
            ("/d/[a]*/1.mkv.!qB", false),
            ("/d/[a]*/.unwanted", true)
        ]));
        assert!(!list(&[("/d/[a]*/空", true)]));
        for name in [
            "/d/[a]*/1.mkv",
            "/d/[a]*/.!qB.mkv",
            "/d/[a]*/x.!qb",
            "/d/[a]*/.unwanted",
        ] {
            assert!(list(&[(name, false)]), "{name}");
        }
    }
}
