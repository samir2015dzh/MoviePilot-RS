//! 规划契约回放（`contracts/transfer/planning.json`）：在相同的临时目录树上冻结规划输入并生成
//! 规划检查点，规范化后与 Python `TransferChain`/`FileManagerModule.plan_transfer` 的输出逐字节一致。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

mod common;

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use common::{
    TempDir, assert_json_eq, build_tree, contract, denormalize, error_json, local_storage,
    media_from_spec, meta_from_snapshot, normalize,
};
use mp_naming::{CategoryResolver, DeviceTopology, DirectoryHelper, Namer, NamingSettings};
use mp_storage::FileItem;
use mp_transfer::classification::effective_snapshot;
use mp_transfer::codec::{JsonMap, fingerprint};
use mp_transfer::error::TransferResult;
use mp_transfer::model::TransferPlanCheckpoint;
use mp_transfer::planner::{
    LocalSources, PlanningContext, build_planning_input, plan_host_transfer, rejection_checkpoint,
};
use mp_transfer::task::TransferTask;
use serde_json::{Value, json};

fn naming_settings(doc: &Value) -> NamingSettings {
    let strings = |v: &Value| -> Vec<String> { serde_json::from_value(v.clone()).unwrap() };
    let defaults = &doc["defaults"];
    NamingSettings {
        movie_rename_format: defaults["MOVIE_RENAME_FORMAT"].as_str().unwrap().to_owned(),
        tv_rename_format: defaults["TV_RENAME_FORMAT"].as_str().unwrap().to_owned(),
        default_sub: defaults["DEFAULT_SUB"].as_str().map(str::to_owned),
        media_extensions: strings(&doc["media_extensions"]),
        subtitle_extensions: strings(&doc["subtitle_extensions"]),
        audio_extensions: strings(&doc["audio_extensions"]),
        instance_name: doc["meta"]["hostname"].as_str().unwrap().to_owned(),
    }
}

/// `FileItem(storage="local", type="file", path=..., name=..., basename=..., extension=...)`。
fn missing_fileitem(path: &Path) -> FileItem {
    FileItem {
        path: Some(path.as_os_str().to_owned()),
        kind: Some("file".into()),
        name: path.file_name().map(ToOwned::to_owned),
        basename: path.file_stem().map(ToOwned::to_owned),
        extension: Some(
            path.extension()
                .map_or_else(OsString::new, ToOwned::to_owned),
        ),
        ..FileItem::default()
    }
}

fn opt_text(spec: &JsonMap, key: &str) -> Option<String> {
    spec.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn opt_bool(spec: &JsonMap, key: &str) -> Option<bool> {
    spec.get(key).and_then(Value::as_bool)
}

/// 导出脚本 `_task`：用例的任务参数构造 `TransferTask`。
fn build_task(case: &Value, root: &str, fileitem: FileItem) -> TransferTask {
    let spec = match denormalize(&case["task"], root) {
        Value::Object(map) => map,
        _ => JsonMap::new(),
    };
    let mut task = TransferTask::new(fileitem);
    task.meta = meta_from_snapshot(&case["meta_snapshot"]);
    task.mediainfo = media_from_spec(&case["media"]);
    task.target_directory = spec
        .get("target_directory")
        .and_then(Value::as_object)
        .cloned();
    task.target_path = opt_text(&spec, "target_path").filter(|path| !path.is_empty());
    // 只覆盖用例给出的参数（`if key in spec`），其余保持模型默认值。
    let texts: [(&str, &mut Option<String>); 5] = [
        ("target_storage", &mut task.target_storage),
        ("transfer_type", &mut task.transfer_type),
        ("username", &mut task.username),
        ("downloader", &mut task.downloader),
        ("download_hash", &mut task.download_hash),
    ];
    for (key, slot) in texts {
        if spec.contains_key(key) {
            *slot = opt_text(&spec, key);
        }
    }
    let flags: [(&str, &mut Option<bool>); 5] = [
        ("scrape", &mut task.scrape),
        ("library_type_folder", &mut task.library_type_folder),
        ("library_category_folder", &mut task.library_category_folder),
        ("manual", &mut task.manual),
        ("preview", &mut task.preview),
    ];
    for (key, slot) in flags {
        if spec.contains_key(key) {
            *slot = opt_bool(&spec, key);
        }
    }
    if let Some(Value::Array(episodes)) = case.get("episodes") {
        task.episodes_info = Some(
            episodes
                .iter()
                .map(|episode| episode.as_object().unwrap().clone())
                .collect(),
        );
    }
    task
}

fn checkpoint_json(result: TransferResult<TransferPlanCheckpoint>, root: &str) -> Value {
    match result {
        Ok(checkpoint) => {
            let normalized = normalize(&Value::Object(checkpoint.to_payload()), root);
            let fp = fingerprint(normalized.as_object().unwrap());
            json!({"checkpoint": normalized, "fingerprint": fp})
        }
        Err(error) => normalize(&error_json(&error), root),
    }
}

#[tokio::test]
async fn planning_matches_python() {
    let doc = contract("planning.json");
    let temp = TempDir::new("mp-transfer-plan-");
    let root = temp.root();
    build_tree(
        &temp.0,
        doc["tree"].as_array().unwrap(),
        doc["tree_mtime"].as_f64().unwrap(),
    );
    let storage = local_storage();
    let settings = naming_settings(&doc);
    let resolver = CategoryResolver::new(None);
    let directories = DirectoryHelper::new(
        Vec::new(),
        Vec::new(),
        CategoryResolver::new(None),
        Arc::new(DeviceTopology),
    );
    let sources = LocalSources(storage.clone());
    let context = PlanningContext {
        namer: Namer {
            settings: &settings,
            resolver: &resolver,
            hooks: &mp_naming::NoRenameHooks,
        },
        directories: &directories,
        sources: &sources,
    };

    let cases = doc["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 25);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let source = temp.0.join(case["path"].as_str().unwrap());
        let fileitem = if case["missing"].as_bool() == Some(true) {
            missing_fileitem(&source)
        } else {
            storage.get_item(&source).await.unwrap().unwrap()
        };
        assert_json_eq(
            &normalize(&fileitem.to_json().unwrap(), &root),
            &case["fileitem"],
            &format!("{name} fileitem"),
        );
        let task = build_task(case, &root, fileitem);
        let input = build_planning_input(&task, None).unwrap();
        let normalized = normalize(&Value::Object(input.to_payload()), &root);
        assert_json_eq(
            &normalized,
            &case["planning_input"],
            &format!("{name} input"),
        );
        assert_eq!(
            fingerprint(normalized.as_object().unwrap()),
            case["planning_input_fingerprint"].as_str().unwrap(),
            "{name} input fingerprint",
        );

        let result = if let Some(error) = case["rejection"].as_str() {
            rejection_checkpoint(
                &task,
                error,
                &input,
                effective_snapshot(task.mediainfo.as_ref()),
            )
        } else {
            plan_host_transfer(&context, &task, &input).await
        };
        if let Some(expected) = case["rejected"].as_str() {
            let checkpoint = result.as_ref().unwrap();
            assert_eq!(
                checkpoint.rejection_error.as_deref(),
                Some(expected),
                "{name} rejected"
            );
        }
        assert_json_eq(
            &checkpoint_json(result, &root),
            &case["result"],
            &format!("{name} result"),
        );
    }
}
