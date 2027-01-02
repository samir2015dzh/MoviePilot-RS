//! `contracts/storage/local.json` 回放（`mp-storage` 直接模式与 `moviepilot` 代理模式共用）。
//!
//! 每个场景在临时目录建出同一棵树，固定随机标识（`UUID(int=n)`，每场景从 1 计数）、时钟、文件名
//! 上限与写时复制实现，按顺序执行各步并比对结果与执行后的目录树。

#![allow(dead_code, clippy::missing_panics_doc)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mp_fsworker::FsProxy;
use mp_runtime::progress::ProgressStore;
use mp_storage::base::{
    SnapshotEntry, SnapshotInfo, SnapshotOptions, StorageBase, StorageError, snapshot,
};
use mp_storage::{
    FileItem, LocalHooks, LocalSettings, LocalStorage, TransferStops, pathutil, system,
};
use serde_json::{Value, json};

#[path = "fs_tree.rs"]
mod fs_tree;

use fs_tree::{build_tree, decode, encode, tree_state};

/// 固定时钟。
const FIXED_NOW: f64 = 1_800_000_000.0;

/// 文件项 JSON（与导出脚本的规范化相同）。
fn item_json(item: &FileItem, root: &Path) -> Value {
    let mut value = item.to_json_with(&mut |text| encode(text, root));
    let map = value.as_object_mut().unwrap();
    if map["type"] == "dir" && !map["modify_time"].is_null() {
        map.insert("modify_time".into(), json!("<mtime>"));
    }
    if let Some(Value::String(ns)) = map.get("modify_time_ns") {
        let parsed: i64 = ns.parse().unwrap();
        map.insert("modify_time_ns".into(), json!(parsed));
    }
    if !map["change_time_ns"].is_null() {
        map.insert("change_time_ns".into(), json!("<ctime>"));
    }
    if !map["fileid"].is_null() {
        map.insert("fileid".into(), json!("<fileid>"));
    }
    if let Some(Value::Array(children)) = map.get_mut("children") {
        assert!(children.is_empty());
    }
    value
}

fn snapshot_json(info: &SnapshotInfo, root: &Path) -> Value {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    for (path, entry) in info {
        let key = match encode(path, root) {
            Value::String(s) => s,
            other => format!("hex:{}", other["fs_hex"].as_str().unwrap()),
        };
        out.insert(
            key,
            json!({
                "size": entry.size,
                "modify_time": entry.modify_time,
                "fileid": entry.fileid.as_ref().map(|_| "<fileid>"),
                "type": entry.kind,
            }),
        );
    }
    json!({"snapshot": out})
}

fn error_json(error: &StorageError, root: &Path) -> Value {
    match error {
        StorageError::Query(message) => {
            json!({"raises": "StorageQueryError", "message": encode(OsStr::new(message), root)})
        }
        StorageError::Fs(e) => json!({"raises": "OSError", "errno": e.errno()}),
        StorageError::Value(message) => {
            json!({"raises": "ValueError", "message": encode(OsStr::new(message), root)})
        }
    }
}

/// 数字统一为浮点再比较（Python `1` 与 `1.0` 在快照中等价）。
fn normalize(value: &Value) -> Value {
    match value {
        Value::Number(n) => json!(n.as_f64().unwrap()),
        Value::Array(items) => Value::Array(items.iter().map(normalize).collect()),
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), normalize(v))).collect())
        }
        other => other.clone(),
    }
}

fn fileitem(value: &Value, root: &Path) -> FileItem {
    let mut item = FileItem::default();
    for (key, field) in value.as_object().unwrap() {
        match key.as_str() {
            "path" => item.path = (!field.is_null()).then(|| decode(field, root)),
            "storage" => item.storage = field.as_str().map(str::to_owned),
            "type" => item.kind = field.as_str().map(str::to_owned),
            other => panic!("未支持的文件项字段：{other}"),
        }
    }
    item
}

fn simulated_reflink(src: &Path, dest: &Path) -> system::SysResult {
    fs::copy(src, dest)
        .and_then(|_| system::copystat(src, dest))
        .map_err(|e| {
            format!(
                "Linux ioctl(FICLONE) 失败: {}",
                system::os_error_text(&e, None)
            )
        })
}

fn unsupported_reflink(src: &Path, dest: &Path) -> system::SysResult {
    fs::File::open(src).map_err(|e| system::os_error_text(&e, Some(src)))?;
    fs::File::create(dest).map_err(|e| system::os_error_text(&e, Some(dest)))?;
    Err("Linux ioctl(FICLONE) 失败: [Errno 95] Operation not supported".to_owned())
}

/// 场景的临时根目录。
struct TempRoot(PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[allow(clippy::too_many_lines)]
async fn run_step(
    storage: &LocalStorage,
    op: &str,
    args: &Value,
    root: &Path,
    moved: &Mutex<Option<PathBuf>>,
    cross_device: bool,
) -> Value {
    let text = |key: &str| decode(&args[key], root);
    let path = |key: &str| PathBuf::from(decode(&args[key], root));
    let item = || fileitem(&args["fileitem"], root);
    let value = |v: Value| json!({"value": v});
    let item_result = |result: Result<Option<FileItem>, StorageError>| match result {
        Ok(Some(item)) => json!({"item": item_json(&item, root)}),
        Ok(None) => json!({"value": null}),
        Err(e) => error_json(&e, root),
    };
    match op {
        "stop_transfer" => {
            storage.stops().stop_transfer(text("path"));
            value(Value::Null)
        }
        "list" => match storage.list(&item()).await {
            Ok(mut items) => {
                items.sort_by(|a, b| {
                    (a.kind.as_deref() != Some("dir"), a.path_bytes())
                        .cmp(&(b.kind.as_deref() != Some("dir"), b.path_bytes()))
                });
                json!({"items": items.iter().map(|i| item_json(i, root)).collect::<Vec<_>>()})
            }
            Err(e) => error_json(&e, root),
        },
        "get_item" => item_result(storage.get_item(&path("path")).await),
        "get_item_strict" => item_result(storage.get_item_strict(&path("path")).await),
        "get_folder" => item_result(storage.get_folder(&path("path")).await.map(Some)),
        "get_parent" => item_result(StorageBase::get_parent(storage, &item()).await),
        "detail" => item_result(storage.detail(&item()).await),
        "check" => value(json!(storage.check())),
        "support_transtype" => value(Value::Object(
            storage
                .support_transtype()
                .iter()
                .map(|(k, v)| ((*k).to_owned(), json!(v)))
                .collect(),
        )),
        "is_support_transtype" => value(json!(
            storage.is_support_transtype(args["transtype"].as_str().unwrap())
        )),
        "copy" => value(json!(
            storage
                .copy(
                    &item(),
                    &path("path"),
                    &text("new_name"),
                    args.get("try_reflink").and_then(Value::as_bool)
                )
                .await
        )),
        "move" => {
            let source = item();
            if cross_device {
                *moved.lock().unwrap() = source
                    .has_path()
                    .then(|| pathutil::py_path(source.path_os()));
            }
            value(json!(
                storage
                    .r#move(&source, &path("path"), &text("new_name"))
                    .await
            ))
        }
        "link" => value(json!(storage.link(&item(), &path("target_file")).await)),
        "softlink" => value(json!(storage.softlink(&item(), &path("target_file")).await)),
        "reflink" => value(json!(storage.reflink(&item(), &path("target_file")).await)),
        "upload" => {
            let name = args.get("new_name").map(|n| decode(n, root));
            match storage
                .upload(&item(), &path("path"), name.as_deref())
                .await
            {
                Some(item) => json!({"item": item_json(&item, root)}),
                None => json!({"value": null}),
            }
        }
        "create_folder" => item_result(storage.create_folder(&item(), &text("name")).await),
        "rename" => value(json!(storage.rename(&item(), &text("name")).await)),
        "delete" => value(json!(storage.delete(&item()).await)),
        "download" => match storage.download(&item()) {
            Ok(path) => json!({"path": encode(path.as_os_str(), root)}),
            Err(e) => error_json(&e, root),
        },
        "snapshot" => {
            let mut options = SnapshotOptions::default();
            if let Some(depth) = args.get("max_depth") {
                options.max_depth = depth.as_i64().unwrap();
            }
            options.last_snapshot_time = args.get("last_snapshot_time").and_then(Value::as_f64);
            if let Some(previous) = args.get("previous_snapshot") {
                options.previous = Some(
                    previous
                        .as_object()
                        .unwrap()
                        .iter()
                        .map(|(key, entry)| {
                            (
                                decode(&json!(key), root),
                                SnapshotEntry {
                                    size: entry["size"].as_i64().unwrap_or(0),
                                    modify_time: entry["modify_time"].as_f64(),
                                    fileid: entry["fileid"].as_str().map(str::to_owned),
                                    kind: entry["type"].as_str().map(str::to_owned),
                                },
                            )
                        })
                        .collect(),
                );
            }
            match snapshot(storage, &path("path"), options).await {
                Ok(Some(info)) => snapshot_json(&info, root),
                Ok(None) => json!({"value": null}),
                Err(e) => error_json(&e, root),
            }
        }
        other => panic!("未支持的操作：{other}"),
    }
}

/// 目录树里的全部中间文件。
fn partials(directory: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            found.extend(partials(&path));
        } else if path
            .as_os_str()
            .as_encoded_bytes()
            .ends_with(b".mp-partial")
        {
            found.push(path);
        }
    }
    found
}

/// 回放全部场景；`mode` 为 `proxy` 或 `direct`，`make_fs` 为每个场景创建文件系统代理。
pub async fn replay(contract: &Value, mode: &str, temp_base: &Path, make_fs: &dyn Fn() -> FsProxy) {
    // 与导出脚本的子进程相同（新建文件的权限）。
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));
    let mut failures = Vec::new();
    for (index, scenario) in contract["scenarios"].as_array().unwrap().iter().enumerate() {
        let name = scenario["name"].as_str().unwrap();
        let temp =
            TempRoot(temp_base.join(format!("storage-{mode}-{}-{index}", std::process::id())));
        let _ = fs::remove_dir_all(&temp.0);
        let root = temp.0.join("root");
        fs::create_dir_all(&root).unwrap();
        build_tree(&root, &scenario["tree"]);

        let counter = Arc::new(AtomicU64::new(0));
        let reflink: system::ReflinkFn = match scenario.get("reflink").and_then(Value::as_str) {
            Some("copy") => Arc::new(simulated_reflink),
            Some("unsupported") => Arc::new(unsupported_reflink),
            _ => system::default_reflink(),
        };
        let cross_device = scenario
            .get("cross_device")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let moved: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let moved_hook = moved.clone();
        let hooks = LocalHooks {
            token: Arc::new(move || format!("{:032x}", counter.fetch_add(1, Ordering::SeqCst) + 1)),
            clock: Arc::new(|| FIXED_NOW),
            name_max: scenario.get("name_max").and_then(Value::as_u64),
            reflink,
            replace: Arc::new(move |src, dst| {
                if cross_device
                    && moved_hook.lock().unwrap().as_deref()
                        == Some(pathutil::py_path(src.as_os_str()).as_path())
                {
                    return Err(std::io::Error::from_raw_os_error(18));
                }
                fs::rename(src, dst)
            }),
            ..LocalHooks::default()
        };
        let try_reflink = scenario
            .get("settings")
            .and_then(|s| s.get("TRANSFER_COPY_TRY_REFLINK"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let storage = LocalStorage::new(
            Arc::new(make_fs()),
            Arc::new(move || LocalSettings {
                transfer_copy_try_reflink: try_reflink,
            }),
            ProgressStore::new(),
            TransferStops::new(),
        )
        .with_hooks(hooks);

        // 有意不同：Python 只清理超过 24 小时的残留，这里还清理没有进程在写的，所以不到 24 小时的那些由测试占着
        let _writing: Vec<fs::File> = partials(&root)
            .iter()
            .filter_map(|path| fs::File::options().write(true).open(path).ok())
            .inspect(|file| file.try_lock().unwrap())
            .collect();
        let expected = scenario["results"][mode].as_array().unwrap();
        for (step_index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let actual = run_step(
                &storage,
                step["op"].as_str().unwrap(),
                &step["args"],
                &root,
                &moved,
                cross_device,
            )
            .await;
            if normalize(&actual) != normalize(&expected[step_index]) {
                failures.push(format!(
                    "{name} 第 {step_index} 步 {}：\n  期望 {}\n  实际 {}",
                    step["op"], expected[step_index], actual
                ));
            }
        }
        let after = tree_state(&root);
        // 有意不同：克隆用的暂存名不带目标文件名。
        let expected = scenario["after"][mode].to_string();
        let expected: Value =
            serde_json::from_str(&expected.replace("/.library.0000", "/.0000")).unwrap();
        if after != expected {
            failures.push(format!(
                "{name} 执行后目录树：\n  期望 {expected}\n  实际 {after}"
            ));
        }
        storage.fs().close().await;
    }
    assert!(
        failures.is_empty(),
        "{} 处不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}
