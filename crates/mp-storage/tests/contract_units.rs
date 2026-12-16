//! `contracts/storage/units.json` 回放：临时文件名、存储 URI、存储实例配置与身份快照、子名称校验、
//! 自然排序、通配符过滤、整理进度、通用快照算法、`mimetypes` 与文件响应头。
//!
//! 契约由 `scripts/export_storage_contract.py` 运行 Python 实现导出。

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mp_fsworker::{FsProxy, FsProxySettings};
use mp_runtime::progress::ProgressStore;
use mp_storage::base::{
    SnapshotEntry, SnapshotInfo, SnapshotOptions, StorageBase, StorageError, StorageResult,
    snapshot,
};
use mp_storage::browse::{Glob, NaturalKey, is_safe_child_name};
use mp_storage::fileitem::{FileItem, from_uri, split_uri, uri};
use mp_storage::instances::{StorageSnapshot, normalize_storage_configurations};
use mp_storage::local::{
    CHUNK_SIZE, DEFAULT_NAME_MAX, PARTIAL_STALE_SECONDS, PARTIAL_SUFFIX, STAGED_LINK_SUFFIX,
};
use mp_storage::progress::{Percent, progress_key, transfer_process};
use mp_storage::tables::{ENCODINGS_MAP, SUFFIX_MAP, TYPES_MAP};
use mp_storage::{LocalHooks, LocalSettings, LocalStorage, TransferStops, mime};
use serde_json::{Map, Value, json};

fn contract() -> Value {
    serde_json::from_str(include_str!("../../../contracts/storage/units.json")).unwrap()
}

/// 数字统一为浮点再比较（Python 的 `1` 与 `1.0` 在本契约中等价）。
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

fn text(value: &Value) -> OsString {
    match value {
        Value::String(s) => OsString::from(s),
        Value::Object(map) => {
            let hex = map["fs_hex"].as_str().unwrap();
            let bytes = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            OsString::from_vec(bytes)
        }
        other => panic!("无法解析文本：{other}"),
    }
}

fn storage_with(name_max: u64) -> LocalStorage {
    let settings: mp_fsworker::SettingsProvider = Arc::new(|| FsProxySettings {
        enabled: false,
        ..FsProxySettings::default()
    });
    let fs = FsProxy::new(PathBuf::from("/nonexistent"), Vec::new(), settings);
    LocalStorage::new(
        Arc::new(fs),
        Arc::new(LocalSettings::default),
        ProgressStore::new(),
        TransferStops::new(),
    )
    .with_hooks(LocalHooks {
        token: Arc::new(|| format!("{:032x}", 0xAB_CDEF)),
        name_max: Some(name_max),
        ..LocalHooks::default()
    })
}

#[test]
fn constants_and_transtype() {
    let doc = contract();
    let transtype: Map<String, Value> = mp_storage::local::TRANSTYPE
        .iter()
        .map(|(k, v)| ((*k).to_owned(), json!(v)))
        .collect();
    assert_eq!(Value::Object(transtype), doc["transtype"]);
    let constants = &doc["constants"];
    assert_eq!(constants["PARTIAL_SUFFIX"], PARTIAL_SUFFIX);
    assert_eq!(constants["STAGED_LINK_SUFFIX"], STAGED_LINK_SUFFIX);
    assert_eq!(constants["DEFAULT_NAME_MAX"], DEFAULT_NAME_MAX);
    assert_eq!(
        constants["PARTIAL_STALE_SECONDS"]
            .as_f64()
            .unwrap()
            .to_bits(),
        PARTIAL_STALE_SECONDS.to_bits()
    );
    assert_eq!(constants["chunk_size"], CHUNK_SIZE);
}

#[test]
fn temp_names() {
    for case in contract()["temp_names"].as_array().unwrap() {
        let storage = storage_with(case["name_max"].as_u64().unwrap());
        let suffix = case["suffix"].as_str().unwrap();
        let dest = Path::new("/d").join(text(&case["name"]));
        let scoped = storage.scoped_temp_path(&dest, suffix);
        assert_eq!(scoped.file_name().unwrap(), text(&case["scoped"]), "{case}");
        let compact = storage.compact_temp_path(Path::new("/d"), suffix, None);
        assert_eq!(
            compact.file_name().unwrap(),
            text(&case["compact"]),
            "{case}"
        );
    }
}

#[test]
fn uris() {
    for case in contract()["uris"].as_array().unwrap() {
        let raw = case["uri"].as_str().unwrap();
        let (storage, path) = split_uri(raw, "local");
        assert_eq!(json!([storage, path]), case["split"], "{raw}");
        let (storage, path) = from_uri(raw);
        assert_eq!(json!([storage, path]), case["from_uri"], "{raw}");
        assert_eq!(
            uri(Some(&storage), Some(&path)),
            case["uri_property"],
            "{raw}"
        );
    }
}

#[test]
fn storage_configs() {
    for case in contract()["storage_configs"].as_array().unwrap() {
        let result = normalize_storage_configurations(&case["value"], case.get("previous"));
        match (case.get("ok"), case.get("error")) {
            (Some(ok), _) => assert_eq!(&json!(result.unwrap()), ok, "{case}"),
            (_, Some(Value::String(error))) if error == "validation" => {
                assert!(result.is_err(), "{case}");
            }
            (_, Some(error)) => assert_eq!(json!(result.unwrap_err().0), *error, "{case}"),
            _ => panic!("{case}"),
        }
    }
}

#[test]
fn storage_snapshots() {
    let doc = contract();
    for case in doc["storage_snapshots"].as_array().unwrap() {
        let records: Vec<Map<String, Value>> = case["storages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_object().unwrap().clone())
            .collect();
        let snap = StorageSnapshot::new(&records);
        assert_eq!(snap.to_payload(), case["payload"], "{case}");
        assert_eq!(
            json!(snap.has_remote_instances()),
            case["has_remote_instances"]
        );
        assert_eq!(
            Value::Object(
                snap.legacy_snapshot_aliases()
                    .into_iter()
                    .map(|(k, v)| (k, json!(v)))
                    .collect()
            ),
            case["legacy_snapshot_aliases"]
        );
        for (probe, expected) in case["lookups"].as_object().unwrap() {
            let actual = json!({
                "id": snap.get_id(probe),
                "type": snap.get_type(probe),
                "aliases": snap.get_aliases(probe),
            });
            assert_eq!(&actual, expected, "{probe} in {case}");
        }
    }
    for case in doc["snapshot_payloads"].as_array().unwrap() {
        let result = StorageSnapshot::from_payload(&case["payload"]);
        match (case.get("ok"), case.get("error")) {
            (Some(ok), _) => assert_eq!(&result.unwrap().to_payload(), ok, "{case}"),
            (_, Some(error)) => assert_eq!(json!(result.unwrap_err().0), *error, "{case}"),
            _ => panic!("{case}"),
        }
    }
}

#[test]
fn child_names_sorting_and_filters() {
    let doc = contract();
    for case in doc["child_names"].as_array().unwrap() {
        assert_eq!(
            json!(is_safe_child_name(case["name"].as_str())),
            case["safe"],
            "{case}"
        );
    }
    let input: Vec<String> = serde_json::from_value(doc["natural_sort"]["input"].clone()).unwrap();
    let mut sorted = input.clone();
    sorted.sort_by_cached_key(|name| NaturalKey::new(OsStr::new(name)));
    assert_eq!(json!(sorted), doc["natural_sort"]["sorted"]);
    for case in doc["keyword_filters"].as_array().unwrap() {
        let matched: Vec<&String> = match case["keyword"].as_str().filter(|k| !k.is_empty()) {
            Some(keyword) => {
                let glob = Glob::new(keyword);
                input
                    .iter()
                    .filter(|n| glob.matches(OsStr::new(n)))
                    .collect()
            }
            None => input.iter().collect(),
        };
        assert_eq!(json!(matched), case["matched"], "{case}");
    }
}

#[test]
fn transfer_progress() {
    let doc = &contract()["transfer_progress"];
    let path = doc["path"].as_str().unwrap();
    assert_eq!(progress_key(OsStr::new(path)), doc["key"]);
    let store = ProgressStore::new();
    let helper = store.helper(progress_key(OsStr::new(path)));
    let progress = transfer_process(&store, OsStr::new(path));
    let steps = doc["steps"].as_array().unwrap();
    assert_eq!(
        normalize(&json!(helper.get())),
        normalize(&steps[0]["start"])
    );
    for step in &steps[1..] {
        let percent = match &step["percent"] {
            Value::Number(n) if n.is_i64() => Percent::Int(n.as_i64().unwrap()),
            other => Percent::Float(other.as_f64().unwrap()),
        };
        progress.update(percent);
        assert_eq!(
            normalize(&json!(helper.get())),
            normalize(&step["snapshot"]),
            "{step}"
        );
    }
}

/// 契约中的模拟存储。
struct FakeStorage {
    case: Value,
}

impl FakeStorage {
    fn tree(&self) -> &Map<String, Value> {
        self.case["tree"].as_object().unwrap()
    }

    fn error(&self, path: &str) -> Option<&str> {
        self.case
            .get("errors")
            .and_then(|e| e.get(path))
            .and_then(Value::as_str)
    }

    fn item(&self, path: &str) -> FileItem {
        let info = &self.tree()[path];
        let kind = info["type"].as_str().unwrap();
        let nopath = self
            .case
            .get("nopath")
            .is_some_and(|n| n.as_array().unwrap().iter().any(|p| p == path));
        FileItem {
            storage: Some("local".into()),
            path: (!nopath).then(|| {
                OsString::from(if kind == "dir" {
                    format!("{path}/")
                } else {
                    path.to_owned()
                })
            }),
            kind: Some(kind.into()),
            name: Some(
                Path::new(path)
                    .file_name()
                    .map(OsStr::to_owned)
                    .unwrap_or_default(),
            ),
            size: info.get("size").and_then(Value::as_i64),
            modify_time: info.get("modify_time").and_then(Value::as_f64),
            fileid: info
                .get("fileid")
                .and_then(Value::as_str)
                .map(str::to_owned),
            ..FileItem::default()
        }
    }

    fn children(&self, item: &FileItem) -> StorageResult<Option<Vec<FileItem>>> {
        let raw = item.path_os().to_str().unwrap();
        let base = raw.trim_end_matches('/');
        match self.error(base) {
            Some("list") => return Err(StorageError::io(&std::io::Error::from_raw_os_error(5))),
            Some("query") => return Err(StorageError::Query(format!("查询失败: {base}"))),
            Some("none") => return Ok(None),
            _ => {}
        }
        Ok(Some(
            self.tree()
                .keys()
                .filter(|p| {
                    p.as_str() != base
                        && Path::new(p)
                            .parent()
                            .is_some_and(|parent| parent == Path::new(base))
                })
                .map(|p| self.item(p))
                .collect(),
        ))
    }

    fn get(&self, path: &Path, strict: bool) -> StorageResult<Option<FileItem>> {
        let key = path.to_str().unwrap();
        if self.error(key) == Some("get") {
            return Err(if strict {
                StorageError::Query(format!("状态未知: {key}"))
            } else {
                StorageError::io(&std::io::Error::from_raw_os_error(5))
            });
        }
        Ok(self.tree().contains_key(key).then(|| self.item(key)))
    }
}

impl StorageBase for FakeStorage {
    fn schema(&self) -> &'static str {
        "local"
    }

    fn snapshot_strict_query(&self) -> bool {
        self.case["strict"].as_bool().unwrap()
    }

    fn snapshot_check_folder_modtime(&self) -> bool {
        self.case["check_modtime"].as_bool().unwrap()
    }

    async fn list(&self, item: &FileItem) -> StorageResult<Option<Vec<FileItem>>> {
        self.children(item)
    }

    async fn list_strict(&self, item: &FileItem) -> StorageResult<Option<Vec<FileItem>>> {
        self.children(item)
    }

    async fn get_item(&self, path: &Path) -> StorageResult<Option<FileItem>> {
        self.get(path, false)
    }

    async fn get_item_strict(&self, path: &Path) -> StorageResult<Option<FileItem>> {
        self.get(path, true)
    }
}

fn snapshot_json(info: &SnapshotInfo) -> Value {
    Value::Object(
        info.iter()
            .map(|(path, entry)| {
                (
                    path.to_str().unwrap().to_owned(),
                    json!({"size": entry.size, "modify_time": entry.modify_time, "fileid": entry.fileid, "type": entry.kind}),
                )
            })
            .collect(),
    )
}

#[tokio::test]
async fn snapshot_algorithm() {
    for case in contract()["snapshot_algorithm"].as_array().unwrap() {
        let kwargs = &case["kwargs"];
        let mut options = SnapshotOptions::default();
        if let Some(depth) = kwargs.get("max_depth") {
            options.max_depth = depth.as_i64().unwrap();
        }
        options.last_snapshot_time = kwargs.get("last_snapshot_time").and_then(Value::as_f64);
        if let Some(previous) = kwargs.get("previous_snapshot") {
            options.previous = Some(
                previous
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(path, entry)| {
                        (
                            OsString::from(path),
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
        let storage = FakeStorage { case: case.clone() };
        let result = snapshot(&storage, Path::new(case["path"].as_str().unwrap()), options).await;
        if let Some(raises) = case.get("raises") {
            let error = result.unwrap_err();
            assert_eq!(raises, "OSError", "{case}");
            assert_eq!(json!(error.to_string()), case["message"], "{case}");
            continue;
        }
        let actual = result.unwrap().as_ref().map_or(Value::Null, snapshot_json);
        assert_eq!(
            normalize(&actual),
            normalize(&case["result"]),
            "{}",
            case["name"]
        );
    }
}

#[test]
fn mimetypes_and_headers() {
    let doc = contract();
    let mimetypes = &doc["mimetypes"];
    let table = |entries: &[(&str, &str)]| -> Value {
        Value::Object(
            entries
                .iter()
                .map(|(k, v)| ((*k).to_owned(), json!(v)))
                .collect(),
        )
    };
    assert_eq!(table(TYPES_MAP), mimetypes["types_map"]);
    assert_eq!(table(ENCODINGS_MAP), mimetypes["encodings_map"]);
    assert_eq!(table(SUFFIX_MAP), mimetypes["suffix_map"]);
    for sample in mimetypes["samples"].as_array().unwrap() {
        let (kind, encoding) = mime::guess_type(sample["name"].as_str().unwrap());
        assert_eq!(json!([kind, encoding]), sample["guess"], "{sample}");
    }
    for case in doc["file_headers"].as_array().unwrap() {
        let ns = i128::from(case["mtime_ns"].as_i64().unwrap());
        #[allow(clippy::cast_precision_loss)]
        let st_mtime =
            ns.div_euclid(1_000_000_000) as f64 + ns.rem_euclid(1_000_000_000) as f64 * 1e-9;
        assert_eq!(json!(st_mtime), case["st_mtime"], "{case}");
        let size = case["size"].as_u64().unwrap();
        assert_eq!(mime::etag(st_mtime, size), case["etag"], "{case}");
        assert_eq!(mime::http_date(st_mtime), case["last_modified"], "{case}");
    }
}
