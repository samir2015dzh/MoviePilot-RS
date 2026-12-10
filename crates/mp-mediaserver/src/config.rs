//! 媒体服务器配置：系统配置 `MediaServers` 条目（`app.schemas.system.MediaServerConf`）的校验，
//! 以及 `UrlUtils.standardize_base_url`。

use serde::Serialize;
use serde_json::{Map, Value};

use crate::pyval::{lax_bool, lax_str, py_str, truthy};

/// 一条媒体服务器配置（`MediaServerConf`）。
///
/// 字段为 `Option` 以区分显式 `null`；缺省值同 Python：`enabled` 为 `false`，`config` 为空对象，
/// `sync_libraries` 为空列表。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MediaServerConf {
    /// 名称
    pub name: Option<String>,
    /// 类型（`emby`……）
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// 客户端构造参数
    pub config: Option<Map<String, Value>>,
    /// 是否启用
    pub enabled: Option<bool>,
    /// 同步媒体库列表
    pub sync_libraries: Option<Vec<String>>,
    /// 自动同步间隔（小时）
    pub sync_interval: Option<i64>,
}

impl MediaServerConf {
    /// 是否启用（`None` 视为否）。
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled == Some(true)
    }

    /// 按 pydantic 宽松模式校验一条配置；不合法时返回 `None`（Python 记录错误后跳过）。
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        let Value::Object(map) = value else {
            return None;
        };
        let get = |key: &str| map.get(key);
        let name = get("name").map_or(Ok(None), lax_str).ok()?;
        let kind = get("type").map_or(Ok(None), lax_str).ok()?;
        let enabled = get("enabled").map_or(Ok(Some(false)), lax_bool).ok()?;
        let config = match get("config") {
            None => Some(Map::new()),
            Some(Value::Null) => None,
            Some(Value::Object(config)) => Some(config.clone()),
            Some(_) => return None,
        };
        let sync_libraries = match get("sync_libraries") {
            None => Some(Vec::new()),
            Some(value) => crate::pyval::lax_str_list(value).ok()?,
        };
        let sync_interval = get("sync_interval").and_then(sync_interval);
        Some(Self {
            name,
            kind,
            config,
            enabled,
            sync_libraries,
            sync_interval,
        })
    }
}

/// `validate_sync_interval`：空白文本与无法解析的值为 `None`，其余按 `int()` 转换。
fn sync_interval(value: &Value) -> Option<i64> {
    match value {
        Value::String(s) if mp_config::py_strip(s).is_empty() => None,
        Value::Null => None,
        other => crate::pyval::py_int(other).ok(),
    }
}

/// `ServiceConfigHelper.get_configs(MediaServers, MediaServerConf)`：读取系统配置值并逐条校验，
/// 非对象或校验失败的条目跳过（记录日志）。
#[must_use]
pub fn parse_mediaserver_configs(value: &Value) -> Vec<MediaServerConf> {
    let Value::Array(items) = value else {
        if truthy(value) {
            tracing::warn!("MediaServers 配置格式不正确，已忽略");
        }
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let conf = MediaServerConf::from_value(item);
            if conf.is_none() {
                tracing::error!(
                    "MediaServers 配置 {} 校验失败，已跳过",
                    item.get("name").map_or_else(|| "None".to_owned(), py_str)
                );
            }
            conf
        })
        .collect()
}

/// `UrlUtils.standardize_base_url`：补末尾斜杠，未以 `http://`/`https://` 开头时补 `http://`。
#[must_use]
pub fn standardize_base_url(host: &str) -> String {
    if host.is_empty() {
        return String::new();
    }
    let mut host = host.to_owned();
    if !host.ends_with('/') {
        host.push('/');
    }
    if !host.starts_with("http://") && !host.starts_with("https://") {
        host.insert_str(0, "http://");
    }
    host
}
