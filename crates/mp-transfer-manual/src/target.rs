//! 手动整理目的路径匹配（Python `app/api/endpoints/transfer.py` 的 `match_manual_transfer_target_path`）。

use mp_naming::{DirQuery, DirectoryHelper};
use mp_storage::FileItem;
use mp_transfer_flow::files::{path_text, posix};
use serde_json::{Map, Value, json};

/// 空的 `ManualTransferTargetPath` 转储。
#[must_use]
pub fn empty_target_path() -> Value {
    json!({
        "target_storage": null,
        "target_path": null,
        "transfer_type": null,
        "scrape": false,
        "library_type_folder": false,
        "library_category_folder": false,
    })
}

fn text(dump: &Map<String, Value>, key: &str) -> Option<String> {
    dump.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn flag(dump: &Map<String, Value>, key: &str) -> bool {
    dump.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// 按源文件逐个匹配整理目录：任一源文件没有匹配到带媒体库路径的目录，或各源文件匹配的
/// （媒体库存储，媒体库路径）不一致时返回空结果；否则返回首个目录的媒体库设置。
///
/// `directories` 为与 [`DirectoryHelper::dirs`] 同序的完整目录配置（`TransferDirectoryConf` 转储）。
/// `items` 已按（存储，路径）去重且路径非空。
#[must_use]
pub fn match_target_path(
    helper: &DirectoryHelper,
    directories: &[Map<String, Value>],
    items: &[FileItem],
    target_storage: Option<&str>,
) -> Value {
    let mut matched: Vec<&Map<String, Value>> = Vec::new();
    for item in items {
        let path = path_text(item).unwrap_or_default();
        let storage = item
            .storage
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("local");
        let query = DirQuery {
            include_unsorted: false,
            storage: Some(storage),
            src_path: Some(&path),
            target_storage: target_storage.filter(|s| !s.is_empty()),
            dest_path: None,
        };
        let found = helper.get_dir(None, &query).and_then(|found| {
            let index = helper.dirs().iter().position(|d| std::ptr::eq(d, found))?;
            directories.get(index)
        });
        match found {
            Some(dump) if text(dump, "library_path").is_some() => matched.push(dump),
            _ => return empty_target_path(),
        }
    }
    let key = |dump: &Map<String, Value>| {
        (
            text(dump, "library_storage").unwrap_or_else(|| "local".to_owned()),
            text(dump, "library_path").map(|p| posix(&p)),
        )
    };
    let Some(first) = matched.first() else {
        return empty_target_path();
    };
    if matched[1..].iter().any(|d| key(d) != key(first)) {
        return empty_target_path();
    }
    json!({
        "target_storage": text(first, "library_storage").unwrap_or_else(|| "local".to_owned()),
        "target_path": first.get("library_path").cloned().unwrap_or(Value::Null),
        "transfer_type": first.get("transfer_type").cloned().unwrap_or(Value::Null),
        "scrape": flag(first, "scraping"),
        "library_type_folder": flag(first, "library_type_folder"),
        "library_category_folder": flag(first, "library_category_folder"),
    })
}
