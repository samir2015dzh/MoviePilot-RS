//! 下载器配置：系统配置 `Downloaders` 条目（`DownloaderConf`）的校验、服务地址解析与路径映射。

use serde::Serialize;
use serde_json::{Map, Value};

use crate::pypath;

/// 一条下载器配置（`app.schemas.system.DownloaderConf`）。
///
/// 字段为 `Option` 以区分显式 `null`；缺省值同 Python：`default`/`enabled` 为 `false`，
/// `config` 为空对象，`path_mapping` 为空列表。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DownloaderConf {
    /// 名称
    pub name: Option<String>,
    /// 类型（`qbittorrent`、`transmission`……）
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// 是否默认
    pub default: Option<bool>,
    /// 客户端构造参数
    pub config: Option<Map<String, Value>>,
    /// 是否启用
    pub enabled: Option<bool>,
    /// 路径映射：（存储路径, 下载器路径）
    pub path_mapping: Option<Vec<(String, String)>>,
}

impl DownloaderConf {
    /// 是否启用（`None` 视为否）。
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled == Some(true)
    }

    /// 是否标记为默认（`None` 视为否）。
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.default == Some(true)
    }
}

/// pydantic 宽松模式的 `bool`：布尔、0/1 数值与常见文本。
fn lax_bool(value: &Value) -> Result<Option<bool>, ()> {
    match value {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(*b)),
        Value::Number(n) => match n.as_f64() {
            Some(0.0) => Ok(Some(false)),
            Some(1.0) => Ok(Some(true)),
            _ => Err(()),
        },
        Value::String(s) => match s.to_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(Some(false)),
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(Some(true)),
            _ => Err(()),
        },
        _ => Err(()),
    }
}

fn lax_str(value: &Value) -> Result<Option<String>, ()> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(()),
    }
}

fn lax_mapping(value: &Value) -> Result<Option<Vec<(String, String)>>, ()> {
    match value {
        Value::Null => Ok(None),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Array(pair) if pair.len() == 2 => match (&pair[0], &pair[1]) {
                    (Value::String(a), Value::String(b)) => Ok((a.clone(), b.clone())),
                    _ => Err(()),
                },
                _ => Err(()),
            })
            .collect::<Result<Vec<_>, ()>>()
            .map(Some),
        _ => Err(()),
    }
}

impl DownloaderConf {
    /// 按 pydantic 宽松模式校验一条配置；不合法时返回 `None`（Python 记录错误后跳过）。
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        let Value::Object(map) = value else {
            return None;
        };
        let get = |key: &str| map.get(key);
        let name = get("name").map_or(Ok(None), lax_str).ok()?;
        let kind = get("type").map_or(Ok(None), lax_str).ok()?;
        let default = get("default").map_or(Ok(Some(false)), lax_bool).ok()?;
        let enabled = get("enabled").map_or(Ok(Some(false)), lax_bool).ok()?;
        let config = match get("config") {
            None => Some(Map::new()),
            Some(Value::Null) => None,
            Some(Value::Object(config)) => Some(config.clone()),
            Some(_) => return None,
        };
        let path_mapping = get("path_mapping")
            .map_or(Ok(Some(Vec::new())), lax_mapping)
            .ok()?;
        Some(Self {
            name,
            kind,
            default,
            config,
            enabled,
            path_mapping,
        })
    }
}

/// `ServiceConfigHelper.get_downloader_configs`：读取系统配置 `Downloaders` 的值并逐条校验，
/// 非对象或校验失败的条目跳过（记录日志）。
#[must_use]
pub fn parse_downloader_configs(value: &Value) -> Vec<DownloaderConf> {
    let Value::Array(items) = value else {
        if crate::pyfmt::truthy(value) {
            tracing::warn!("Downloaders 配置格式不正确，已忽略");
        }
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            if !item.is_object() {
                tracing::warn!(
                    "Downloaders 配置格式不正确，已跳过：{}",
                    crate::pyfmt::py_str(item)
                );
                return None;
            }
            let conf = DownloaderConf::from_value(item);
            if conf.is_none() {
                tracing::error!(
                    "Downloaders 配置 {} 校验失败，已跳过",
                    item.get("name")
                        .map_or_else(|| "None".to_owned(), crate::pyfmt::py_str)
                );
            }
            conf
        })
        .collect()
}

/// `url_tools.parse_address` 抛出的 `ValueError`（显式端口不是整数）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct AddressError(pub String);

/// `url_tools.parse_address(address, include_scheme)`：按历史规则拆出域名文本与端口；结构不受支持时
/// 为 `(None, None)`。
pub fn parse_address(
    address: &str,
    include_scheme: bool,
) -> Result<(Option<String>, Option<i128>), AddressError> {
    if address.is_empty() {
        return Ok((None, None));
    }
    let mut address = address.trim_end_matches('/').to_owned();
    if include_scheme && !address.starts_with("http") {
        address = format!("http://{address}");
    } else if !include_scheme && address.starts_with("http") {
        let stripped = address.rsplit("://").next().unwrap_or_default().to_owned();
        address = stripped;
    }
    let parts: Vec<&str> = address.split(':').collect();
    match parts.len() {
        3 => {
            let last = parts[2];
            let port = mp_config::parse_py_int(last).ok_or_else(|| {
                AddressError(format!(
                    "invalid literal for int() with base 10: {}",
                    mp_config::str_repr(last)
                ))
            })?;
            let domain = parts[..2].join(":").trim_end_matches('/').to_owned();
            Ok((Some(domain), Some(port)))
        }
        2 => {
            let port = if address.starts_with("https") {
                443
            } else {
                80
            };
            Ok((Some(address), Some(port)))
        }
        _ => Ok((None, None)),
    }
}

/// `_DownloaderBase.normalize_path`：存储路径按映射转为下载器路径，并去掉存储前缀。
#[must_use]
pub fn normalize_path(path: &str, conf: Option<&DownloaderConf>) -> String {
    let mut normalized = pypath::posix_normalize(path);
    if let Some(mapping) = conf.and_then(|c| c.path_mapping.as_ref()) {
        for (storage_path, download_path) in mapping {
            if let Some(mapped) =
                pypath::replace_path_prefix(&normalized, storage_path, download_path)
            {
                normalized = mapped;
                break;
            }
        }
    }
    pypath::split_uri(&normalized).1
}

/// `_DownloaderBase.normalize_return_path`：下载器路径反向映射为存储 URI，只去掉 `local:` 前缀。
#[must_use]
pub fn normalize_return_path(path: &str, conf: Option<&DownloaderConf>) -> String {
    let mut normalized = pypath::posix_normalize(path);
    if let Some(mapping) = conf.and_then(|c| c.path_mapping.as_ref()) {
        for (storage_path, download_path) in mapping {
            if let Some(mapped) =
                pypath::replace_path_prefix(&normalized, download_path, storage_path)
            {
                normalized = mapped;
                break;
            }
        }
    }
    normalized
        .strip_prefix("local:")
        .map_or(normalized.clone(), str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_like_pydantic() {
        let confs = parse_downloader_configs(&json!([
            {"name": "qb", "type": "qbittorrent", "enabled": "yes", "path_mapping": [["/a", "/b"]]},
            {"name": 5},
            "bad",
            {"name": "tr", "enabled": null, "config": null}
        ]));
        assert_eq!(confs.len(), 2);
        assert_eq!(confs[0].enabled, Some(true));
        assert_eq!(confs[0].default, Some(false));
        assert_eq!(confs[0].config, Some(Map::new()));
        assert_eq!(confs[1].enabled, None);
        assert_eq!(confs[1].config, None);
    }
}
