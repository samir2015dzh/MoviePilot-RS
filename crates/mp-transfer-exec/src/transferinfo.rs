//! 整理结果（Python `app/schemas/transfer.py::TransferInfo`）与文件项 JSON 互转。
//!
//! JSON 形状与 `model_dump(mode="json")` 相同：字段顺序固定，纳秒时间写成十进制字符串。

use std::ffi::OsString;

use mp_storage::FileItem;
use serde_json::{Map, Value, json};

/// 文件项转 JSON（非 UTF-8 文本按替换字符输出，Python 的 surrogateescape 文本不会进入 JSON 列）。
#[must_use]
pub fn item_json(item: &FileItem) -> Value {
    item.to_json_with(&mut |text| Value::String(text.to_string_lossy().into_owned()))
}

/// 可选文件项转 JSON（`__serialize_step_item`）。
#[must_use]
pub fn opt_item_json(item: Option<&FileItem>) -> Value {
    item.map_or(Value::Null, item_json)
}

fn text(map: &Map<String, Value>, key: &str, default: Option<&str>) -> Result<Option<String>, ()> {
    match map.get(key) {
        None => Ok(default.map(str::to_owned)),
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(()),
    }
}

#[allow(clippy::cast_possible_truncation)] // 只转换无小数部分的浮点数。
fn int(map: &Map<String, Value>, key: &str) -> Result<Option<i64>, ()> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
            .map(Some)
            .ok_or(()),
        Some(Value::String(s)) => s.trim().parse().map(Some).map_err(|_| ()),
        Some(Value::Bool(b)) => Ok(Some(i64::from(*b))),
        Some(_) => Err(()),
    }
}

fn float(map: &Map<String, Value>, key: &str) -> Result<Option<f64>, ()> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_f64().map(Some).ok_or(()),
        Some(Value::String(s)) => s.trim().parse().map(Some).map_err(|_| ()),
        Some(_) => Err(()),
    }
}

/// `FileItem.model_validate`：字段类型不符时为 `None`。
#[must_use]
pub fn fileitem_from_json(value: &Value) -> Option<FileItem> {
    let Value::Object(map) = value else {
        return None;
    };
    let build = || -> Result<FileItem, ()> {
        let os = |v: Option<String>| v.map(OsString::from);
        let children = match map.get("children") {
            None => Some(Vec::new()),
            Some(Value::Null) => None,
            Some(Value::Array(list)) => Some(
                list.iter()
                    .map(|child| fileitem_from_json(child).ok_or(()))
                    .collect::<Result<_, ()>>()?,
            ),
            Some(_) => return Err(()),
        };
        Ok(FileItem {
            path: os(text(map, "path", Some("/"))?),
            storage: text(map, "storage", Some("local"))?,
            kind: text(map, "type", None)?,
            name: os(text(map, "name", None)?),
            basename: os(text(map, "basename", None)?),
            extension: os(text(map, "extension", None)?),
            size: int(map, "size")?,
            modify_time: float(map, "modify_time")?,
            modify_time_ns: int(map, "modify_time_ns")?,
            change_time_ns: int(map, "change_time_ns")?,
            children,
            fileid: text(map, "fileid", None)?,
            parent_fileid: text(map, "parent_fileid", None)?,
            thumbnail: text(map, "thumbnail", None)?,
            pickcode: text(map, "pickcode", None)?,
            drive_id: text(map, "drive_id", None)?,
            url: text(map, "url", None)?,
        })
    };
    build().ok()
}

/// 文件整理结果。
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct TransferInfo {
    pub success: bool,
    pub fileitem: Option<FileItem>,
    pub target_diritem: Option<FileItem>,
    pub target_item: Option<FileItem>,
    pub transfer_type: Option<String>,
    pub file_count: Option<i64>,
    pub file_list: Option<Vec<String>>,
    pub file_list_new: Option<Vec<String>>,
    pub total_size: Option<i64>,
    pub fail_list: Option<Vec<String>>,
    pub message: Option<String>,
    pub need_scrape: Option<bool>,
    pub need_notify: Option<bool>,
    pub overwrite_skipped: Option<bool>,
    pub failure_stage: Option<String>,
    pub recovery_action: Option<String>,
    pub cleanup_status: Option<String>,
    pub cleanup_error: Option<String>,
}

impl Default for TransferInfo {
    fn default() -> Self {
        Self {
            success: true,
            fileitem: None,
            target_diritem: None,
            target_item: None,
            transfer_type: None,
            file_count: Some(0),
            file_list: Some(Vec::new()),
            file_list_new: Some(Vec::new()),
            total_size: Some(0),
            fail_list: Some(Vec::new()),
            message: None,
            need_scrape: Some(false),
            need_notify: Some(false),
            overwrite_skipped: Some(false),
            failure_stage: None,
            recovery_action: None,
            cleanup_status: None,
            cleanup_error: None,
        }
    }
}

impl TransferInfo {
    /// 失败结果（`fail_list` 为源路径）。
    #[must_use]
    pub fn failure(
        message: impl Into<String>,
        fileitem: &FileItem,
        transfer_type: &str,
        need_notify: bool,
    ) -> Self {
        Self {
            success: false,
            message: Some(message.into()),
            fileitem: Some(fileitem.clone()),
            fail_list: Some(source_fail_list(fileitem)),
            transfer_type: Some(transfer_type.to_owned()),
            need_notify: Some(need_notify),
            ..Self::default()
        }
    }

    /// `model_dump(mode="json")`。
    #[must_use]
    pub fn to_json(&self) -> Value {
        let list = |v: &Option<Vec<String>>| v.as_ref().map_or(Value::Null, |l| json!(l));
        json!({
            "success": self.success,
            "fileitem": opt_item_json(self.fileitem.as_ref()),
            "target_diritem": opt_item_json(self.target_diritem.as_ref()),
            "target_item": opt_item_json(self.target_item.as_ref()),
            "transfer_type": self.transfer_type,
            "file_count": self.file_count,
            "file_list": list(&self.file_list),
            "file_list_new": list(&self.file_list_new),
            "total_size": self.total_size,
            "fail_list": list(&self.fail_list),
            "message": self.message,
            "need_scrape": self.need_scrape,
            "need_notify": self.need_notify,
            "overwrite_skipped": self.overwrite_skipped,
            "failure_stage": self.failure_stage,
            "recovery_action": self.recovery_action,
            "cleanup_status": self.cleanup_status,
            "cleanup_error": self.cleanup_error,
        })
    }

    /// `TransferInfo.model_validate`（宽松：类型不符的字段按缺省处理）。
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let Value::Object(map) = value else {
            return None;
        };
        let defaults = Self::default();
        let item = |key: &str| map.get(key).and_then(fileitem_from_json);
        let string = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_owned);
        let list = |key: &str, default: Option<Vec<String>>| match map.get(key) {
            None => default,
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect(),
            ),
            Some(_) => None,
        };
        let boolean = |key: &str, default: Option<bool>| match map.get(key) {
            None => default,
            Some(v) => v.as_bool(),
        };
        let number = |key: &str, default: Option<i64>| match map.get(key) {
            None => default,
            Some(v) => v.as_i64(),
        };
        Some(Self {
            success: map.get("success").and_then(Value::as_bool).unwrap_or(true),
            fileitem: item("fileitem"),
            target_diritem: item("target_diritem"),
            target_item: item("target_item"),
            transfer_type: string("transfer_type"),
            file_count: number("file_count", defaults.file_count),
            file_list: list("file_list", defaults.file_list.clone()),
            file_list_new: list("file_list_new", defaults.file_list_new.clone()),
            total_size: number("total_size", defaults.total_size),
            fail_list: list("fail_list", defaults.fail_list.clone()),
            message: string("message"),
            need_scrape: boolean("need_scrape", defaults.need_scrape),
            need_notify: boolean("need_notify", defaults.need_notify),
            overwrite_skipped: boolean("overwrite_skipped", defaults.overwrite_skipped),
            failure_stage: string("failure_stage"),
            recovery_action: string("recovery_action"),
            cleanup_status: string("cleanup_status"),
            cleanup_error: string("cleanup_error"),
        })
    }

    /// 是否为覆盖策略跳过。
    #[must_use]
    pub fn is_overwrite_skipped(&self) -> bool {
        self.overwrite_skipped == Some(true)
    }
}

/// `[fileitem.path] if fileitem.path else []`。
#[must_use]
pub fn source_fail_list(fileitem: &FileItem) -> Vec<String> {
    if fileitem.has_path() {
        vec![fileitem.path_os().to_string_lossy().into_owned()]
    } else {
        Vec::new()
    }
}
