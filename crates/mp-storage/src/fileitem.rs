//! 文件条目与文件 URI（Python `app/schemas/file.py` 的 `FileURI`、`FileItem`、`StorageUsage`）。
//!
//! 路径类字段（`path`、`name`、`basename`、`extension`）用 [`OsString`] 保存：本地文件名可能不是合法
//! UTF-8（Python 以 `surrogateescape` 码点保存），整理流程需要原样传递。转成 JSON 时
//! （[`FileItem::to_json`]）遇到非 UTF-8 文本报错，对应 Python pydantic 无法序列化代理码点
//! （接口返回 500）。

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::pathutil;

/// 本地存储类型（`StorageSchema.Local`）。
pub const LOCAL: &str = "local";

/// 带存储前缀的 URI：`[A-Za-z0-9][A-Za-z0-9_.-]*:` 加路径（`re.DOTALL`）。
static STORAGE_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)^([A-Za-z0-9][A-Za-z0-9_.\-]*):(.*)$").unwrap_or_else(|_| unreachable!())
});
/// Windows 盘符绝对路径（`Z:/`、`Z:\`）。
static WINDOWS_DRIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z]:[\\/]").unwrap_or_else(|_| unreachable!()));

/// Python `FileURI.split_uri`：拆出存储前缀与未规范化的路径；单个英文字母视为 Windows 盘符。
#[must_use]
pub fn split_uri(uri: &str, default_storage: &str) -> (String, String) {
    if let Some(captures) = STORAGE_PREFIX.captures(uri) {
        let prefix = &captures[1];
        let single_letter = prefix.len() == 1 && prefix.as_bytes()[0].is_ascii_alphabetic();
        if !single_letter {
            return (prefix.to_owned(), captures[2].to_owned());
        }
    }
    (default_storage.to_owned(), uri.to_owned())
}

/// Python `FileURI.from_uri`：返回 `(storage, path)`；路径补根斜杠（盘符路径除外）并按 `Path` 规范化。
#[must_use]
pub fn from_uri(uri: &str) -> (String, String) {
    let (storage, mut path) = split_uri(uri, LOCAL);
    if !path.starts_with('/') && !WINDOWS_DRIVE.is_match(&path) {
        path.insert(0, '/');
    }
    let path = pathutil::py_path(&path).to_string_lossy().into_owned();
    (storage, path)
}

/// Python `FileURI.uri`：本地存储为路径，其余为 `storage:path`。
#[must_use]
pub fn uri(storage: Option<&str>, path: Option<&str>) -> String {
    if storage == Some(LOCAL) {
        path.filter(|p| !p.is_empty()).unwrap_or("/").to_owned()
    } else {
        format!("{}:{}", storage.unwrap_or("None"), path.unwrap_or("None"))
    }
}

/// 文件或目录条目（字段与 JSON 顺序同 Python `FileItem`）。
#[derive(Debug, Clone, PartialEq)]
pub struct FileItem {
    /// 文件路径（默认 `/`；目录以 `/` 结尾）。
    pub path: Option<OsString>,
    /// 存储实例 ID 或类型（默认 `local`）。
    pub storage: Option<String>,
    /// 条目类型：`dir` 或 `file`（JSON 字段 `type`）。
    pub kind: Option<String>,
    /// 文件名。
    pub name: Option<OsString>,
    /// 不含扩展名的名称。
    pub basename: Option<OsString>,
    /// 扩展名（不含点；本地文件没有扩展名时为空串）。
    pub extension: Option<OsString>,
    /// 字节数。
    pub size: Option<i64>,
    /// 修改时间（Unix 秒）。
    pub modify_time: Option<f64>,
    /// 修改时间（纳秒，JSON 为十进制字符串）。
    pub modify_time_ns: Option<i64>,
    /// 状态变化时间（纳秒，JSON 为十进制字符串）。
    pub change_time_ns: Option<i64>,
    /// 子节点（默认空列表）。
    pub children: Option<Vec<FileItem>>,
    /// 文件标识（本地为 `设备号:inode`）。
    pub fileid: Option<String>,
    /// 父标识。
    pub parent_fileid: Option<String>,
    /// 缩略图。
    pub thumbnail: Option<String>,
    /// 提取码。
    pub pickcode: Option<String>,
    /// 云盘驱动器标识。
    pub drive_id: Option<String>,
    /// 访问地址。
    pub url: Option<String>,
}

impl Default for FileItem {
    fn default() -> Self {
        Self {
            path: Some(OsString::from("/")),
            storage: Some(LOCAL.to_owned()),
            kind: None,
            name: None,
            basename: None,
            extension: None,
            size: None,
            modify_time: None,
            modify_time_ns: None,
            change_time_ns: None,
            children: Some(Vec::new()),
            fileid: None,
            parent_fileid: None,
            thumbnail: None,
            pickcode: None,
            drive_id: None,
            url: None,
        }
    }
}

/// 文本不是合法 UTF-8，无法写成 JSON。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("'utf-8' codec can't encode characters: surrogates not allowed")]
pub struct NonUtf8Error;

impl FileItem {
    /// 只有路径的条目（其余为默认值）。
    #[must_use]
    pub fn with_path(path: impl Into<OsString>) -> Self {
        Self {
            path: Some(path.into()),
            ..Self::default()
        }
    }

    /// 路径（缺省时为空）。
    #[must_use]
    pub fn path_os(&self) -> &OsStr {
        self.path.as_deref().unwrap_or_else(|| OsStr::new(""))
    }

    /// 路径非空（Python `if fileitem.path`）。
    #[must_use]
    pub fn has_path(&self) -> bool {
        self.path.as_ref().is_some_and(|p| !p.is_empty())
    }

    /// 路径按 UTF-8 解码（非 UTF-8 时为 `None`）。
    #[must_use]
    pub fn path_str(&self) -> Option<&str> {
        self.path.as_deref().and_then(OsStr::to_str)
    }

    /// 是否目录。
    #[must_use]
    pub fn is_dir(&self) -> bool {
        self.kind.as_deref() == Some("dir")
    }

    /// 按 `FastAPI` 响应的 JSON 形状输出（纳秒时间为字符串）；文本含非 UTF-8 字节时报错。
    pub fn to_json(&self) -> Result<Value, NonUtf8Error> {
        let mut failed = false;
        let value = self.to_json_with(&mut |text| {
            if let Some(s) = text.to_str() {
                Value::String(s.to_owned())
            } else {
                failed = true;
                Value::Null
            }
        });
        if failed { Err(NonUtf8Error) } else { Ok(value) }
    }

    /// 按 JSON 形状输出，路径类文本由 `text` 转换（契约测试用它输出非 UTF-8 文本）。
    pub fn to_json_with(&self, text: &mut dyn FnMut(&OsStr) -> Value) -> Value {
        let mut out = Map::new();
        let os_field = |value: &Option<OsString>, text: &mut dyn FnMut(&OsStr) -> Value| {
            value.as_deref().map_or(Value::Null, &mut *text)
        };
        let string = |value: &Option<String>| value.clone().map_or(Value::Null, Value::String);
        out.insert("path".into(), os_field(&self.path, text));
        out.insert("storage".into(), string(&self.storage));
        out.insert("type".into(), string(&self.kind));
        out.insert("name".into(), os_field(&self.name, text));
        out.insert("basename".into(), os_field(&self.basename, text));
        out.insert("extension".into(), os_field(&self.extension, text));
        out.insert("size".into(), self.size.map_or(Value::Null, Value::from));
        out.insert(
            "modify_time".into(),
            self.modify_time
                .and_then(serde_json::Number::from_f64)
                .map_or(Value::Null, Value::Number),
        );
        let ns = |value: Option<i64>| value.map_or(Value::Null, |v| Value::String(v.to_string()));
        out.insert("modify_time_ns".into(), ns(self.modify_time_ns));
        out.insert("change_time_ns".into(), ns(self.change_time_ns));
        out.insert(
            "children".into(),
            self.children.as_ref().map_or(Value::Null, |children| {
                Value::Array(children.iter().map(|c| c.to_json_with(text)).collect())
            }),
        );
        out.insert("fileid".into(), string(&self.fileid));
        out.insert("parent_fileid".into(), string(&self.parent_fileid));
        out.insert("thumbnail".into(), string(&self.thumbnail));
        out.insert("pickcode".into(), string(&self.pickcode));
        out.insert("drive_id".into(), string(&self.drive_id));
        out.insert("url".into(), string(&self.url));
        Value::Object(out)
    }

    /// 路径（`Path` 视图）。
    #[must_use]
    pub fn as_path(&self) -> &Path {
        Path::new(self.path_os())
    }

    /// 路径字节。
    #[must_use]
    pub fn path_bytes(&self) -> &[u8] {
        self.path_os().as_bytes()
    }
}

/// 存储容量（字节）。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StorageUsage {
    /// 总容量。
    pub total: f64,
    /// 可用容量。
    pub available: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_round_trip() {
        assert_eq!(
            split_uri("nas:/a", LOCAL),
            ("nas".to_owned(), "/a".to_owned())
        );
        assert_eq!(
            split_uri("Z:/a", LOCAL),
            ("local".to_owned(), "Z:/a".to_owned())
        );
        assert_eq!(from_uri("u115:"), ("u115".to_owned(), "/".to_owned()));
        assert_eq!(uri(Some("nas"), Some("/x")), "nas:/x");
    }
}
