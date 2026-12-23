//! 目录可写与磁盘剩余空间。
//!
//! 能不能写只问系统「当前用户有没有权限」（`access`），不创建试写文件。它能看出权限位、访问控制列表和只读挂载；看不出
//! 磁盘已满、网络盘服务端另外限制了用户，也只代表运行本命令的这个用户。剩余空间只报数：仓库里没有依据可以定一个门槛。

use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use mp_config::Settings;
use rustix::fs::{Access, access, statvfs};
use serde_json::Value;

use crate::reader::{Reader, describe, system_configs};
use crate::report::Item;

pub const ITEM: (&str, &str) = ("storage", "目录与磁盘空间");

/// 目录的可写情况。
#[derive(Debug, PartialEq, Eq)]
enum Writable {
    Yes,
    No,
    ReadOnlyMount,
    Missing,
    NotDirectory,
    Unknown,
}

fn writable(path: &Path) -> Writable {
    match path.metadata() {
        Ok(meta) if !meta.is_dir() => return Writable::NotDirectory,
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Writable::Missing,
        Err(_) => return Writable::Unknown,
    }
    match access(path, Access::WRITE_OK | Access::EXEC_OK | Access::READ_OK) {
        Ok(()) => Writable::Yes,
        Err(rustix::io::Errno::ROFS) => Writable::ReadOnlyMount,
        Err(rustix::io::Errno::ACCESS | rustix::io::Errno::PERM) => Writable::No,
        Err(_) => Writable::Unknown,
    }
}

/// 从路径本身往上找第一个存在的目录。
fn existing_ancestor(path: &Path) -> Option<&Path> {
    path.ancestors().find(|dir| dir.is_dir())
}

fn gib(bytes: u128) -> String {
    let tenths = bytes * 10 / (1 << 30);
    format!("{}.{} GiB", tenths / 10, tenths % 10)
}

const FIX: &str =
    "用正式运行 Rust 版的那个用户把目录的所有者或权限改对，或检查挂载时是否设成了只读";

fn check_directory(item: &mut Item, name: &str, path: &Path, own: bool) {
    let shown = path.display();
    match writable(path) {
        Writable::Yes => {}
        Writable::No => item.action(format!("{name} {shown} 当前用户不能读写"), FIX),
        Writable::ReadOnlyMount => item.action(format!("{name} {shown} 是只读挂载，不能写"), FIX),
        Writable::NotDirectory => item.action(
            format!("{name} {shown} 不是目录"),
            "改正设置，或把占用这个名字的文件移走",
        ),
        // 配置目录下的子目录启动时会自动新建，只要上层能写就行。
        Writable::Missing if own => match existing_ancestor(path) {
            Some(parent) if writable(parent) == Writable::Yes => {
                item.info(format!("{name} {shown} 还不存在，启动时会自动新建"));
            }
            _ => item.action(format!("{name} {shown} 不存在，也没有权限新建"), FIX),
        },
        Writable::Missing => item.unknown(
            format!("{name} {shown} 在这台机器（或这个容器）里看不到，没法检查"),
            "在副本上演练、没有挂载媒体目录时属于正常；正式切换前要在挂载了这些目录的环境里再检查一次",
        ),
        Writable::Unknown => item.unknown(
            format!("{name} {shown} 没有权限查看"),
            "用正式运行 Rust 版的那个用户再检查一次",
        ),
    }
}

/// 目录设置里在本地存储上的下载目录与媒体库目录。
fn media_directories(directories: &Value) -> Vec<(&'static str, PathBuf)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for directory in directories.as_array().into_iter().flatten() {
        for (name, path, storage) in [
            ("下载目录", "download_path", "storage"),
            ("媒体库目录", "library_path", "library_storage"),
        ] {
            let local = matches!(directory[storage].as_str(), None | Some("" | "local"));
            if let Some(path) = directory[path].as_str().filter(|path| !path.is_empty())
                && local
                && seen.insert(path.to_owned())
            {
                out.push((name, PathBuf::from(path)));
            }
        }
    }
    out
}

fn free_space(item: &mut Item, paths: &[PathBuf]) {
    let mut devices = BTreeSet::new();
    for path in paths {
        let Some(dir) = existing_ancestor(path) else {
            continue;
        };
        let Ok(meta) = dir.metadata() else { continue };
        if !devices.insert(meta.dev()) {
            continue;
        }
        match statvfs(dir) {
            Ok(stat) => {
                let unit = u128::from(stat.f_frsize);
                item.info(format!(
                    "{} 所在的磁盘剩余 {}，共 {}（只报数，不判断够不够）",
                    dir.display(),
                    gib(u128::from(stat.f_bavail) * unit),
                    gib(u128::from(stat.f_blocks) * unit),
                ));
            }
            Err(_) => item.unknown(format!("{} 的剩余空间没能读到", dir.display()), ""),
        }
    }
}

pub async fn check(reader: &mut Reader, settings: &Settings) -> Item {
    let mut item = Item::new(ITEM.0, ITEM.1);
    let own = [
        ("配置目录", settings.config_path()),
        ("临时目录", settings.temp_path()),
        ("日志目录", settings.log_path()),
        ("Cookie 目录", settings.cookie_path()),
        ("数据库备份目录", settings.database_backup_path()),
    ];
    let mut paths = Vec::new();
    for (name, path) in own {
        check_directory(&mut item, name, &path, true);
        paths.push(path);
    }
    let directories = match reader.begin().await {
        Err(reason) => Err(reason),
        Ok(mut tx) => {
            let configs = system_configs(&mut tx, &["Directories"]).await;
            let _ = tx.rollback().await;
            configs.map_err(|error| describe(&error))
        }
    };
    match directories {
        Ok(configs) => {
            configs.report_broken(&mut item);
            for (name, path) in media_directories(configs.get("Directories")) {
                check_directory(&mut item, name, &path, false);
                paths.push(path);
            }
        }
        Err(reason) => item.unknown(
            format!("没能从数据库读到下载目录和媒体库目录：{reason}"),
            "",
        ),
    }
    free_space(&mut item, &paths);
    item.summary = format!(
        "查了 {} 个目录，按当前用户（编号 {}）的权限判断，没有试着写入",
        paths.len(),
        rustix::process::geteuid().as_raw()
    );
    if rustix::process::geteuid().is_root() {
        item.info(
            "当前是 root，权限检查只能看出只读挂载。容器用 PUID、PGID 指定了别的用户时，请用那个用户再检查一次",
        );
    }
    item
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_local_directories_are_checked_once() {
        let directories = json!([
            {"download_path": "/d", "library_path": "/m", "library_storage": "local"},
            {"storage": "local", "download_path": "/d", "library_path": ""},
            {"storage": "alist", "download_path": "/remote", "library_path": null},
        ]);
        let found = media_directories(&directories);
        assert_eq!(
            found,
            [
                ("下载目录", PathBuf::from("/d")),
                ("媒体库目录", PathBuf::from("/m"))
            ]
        );
        assert!(media_directories(&Value::Null).is_empty());
    }

    #[test]
    fn sizes_are_readable() {
        assert_eq!(gib(0), "0.0 GiB");
        assert_eq!(gib(3 * (1 << 30) / 2), "1.5 GiB");
    }

    #[test]
    fn missing_and_plain_files_are_told_apart() {
        let file = std::env::current_exe().unwrap();
        assert_eq!(writable(&file), Writable::NotDirectory);
        assert_eq!(writable(&file.with_extension("missing")), Writable::Missing);
        assert_eq!(writable(&std::env::temp_dir()), Writable::Yes);
    }
}
