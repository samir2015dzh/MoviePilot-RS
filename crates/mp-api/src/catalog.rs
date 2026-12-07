//! Python 版的静态目录数据（`contracts/api/static.json`，由 `scripts/export_api_contract.py` 导出）：
//! 设置合同（210 项）、宿主模块目录、内置媒体来源、存储类型目录、默认分类策略、过滤规则语法等。
//!
//! 这些数据在 Python 版里是代码常量或由代码常量推导，Rust 版直接编进二进制，避免两份手写副本漂移；
//! 契约检查脚本校验文件的 Python 提交与 openapi 快照一致。

use std::sync::OnceLock;

use serde_json::{Map, Value};

static STATIC: OnceLock<Value> = OnceLock::new();

/// 整份静态数据。
///
/// # Panics
/// 编译期嵌入的 JSON 损坏时（测试保证不会发生）。
#[must_use]
pub fn data() -> &'static Value {
    STATIC.get_or_init(|| {
        serde_json::from_str(include_str!("../../../contracts/api/static.json"))
            .expect("contracts/api/static.json 不是合法 JSON")
    })
}

fn object(value: &Value) -> &Map<String, Value> {
    static EMPTY: OnceLock<Map<String, Value>> = OnceLock::new();
    value
        .as_object()
        .unwrap_or_else(|| EMPTY.get_or_init(Map::new))
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// 后端版本（`APP_VERSION`）。
#[must_use]
pub fn app_version() -> &'static str {
    data()["versions"]["app"].as_str().unwrap_or_default()
}

/// 声明的前端版本（`FRONTEND_VERSION`，`version.txt` 缺失时使用）。
#[must_use]
pub fn frontend_version() -> &'static str {
    data()["versions"]["frontend"].as_str().unwrap_or_default()
}

/// 设置合同全部条目（Python `ALL_SETTING_SPECS` 的顺序）。
#[must_use]
pub fn setting_specs() -> &'static [Value] {
    array(&data()["settings"]["specs"])
}

/// 按规范键取设置合同。
#[must_use]
pub fn setting_spec(key: &str) -> Option<&'static Value> {
    setting_specs().iter().find(|spec| spec["key"] == key)
}

/// 设置分组名（排序后）。
#[must_use]
pub fn setting_groups() -> &'static [Value] {
    array(&data()["settings"]["groups"])
}

/// 分组别名 → 规范分组。
#[must_use]
pub fn group_aliases() -> &'static Map<String, Value> {
    object(&data()["settings"]["group_aliases"])
}

/// 设置键别名 → 规范键。
#[must_use]
pub fn key_aliases() -> &'static Map<String, Value> {
    object(&data()["settings"]["key_aliases"])
}

/// 单键分组别名 → 规范键。
#[must_use]
pub fn single_key_group_aliases() -> &'static Map<String, Value> {
    object(&data()["settings"]["single_key_group_aliases"])
}

/// 敏感字段判定所用的名称表。
#[must_use]
pub fn secret_keys() -> &'static Value {
    &data()["secret_keys"]
}

/// 宿主模块目录（Python `build_host_module_registry().list_specs()` 的顺序）。
#[must_use]
pub fn modules() -> &'static [Value] {
    array(&data()["modules"]["modules"])
}

/// 内置媒体来源。
#[must_use]
pub fn builtin_media_sources() -> &'static [Value] {
    array(&data()["media"]["builtin_sources"])
}

/// 内置媒体来源 → 提供它的模块 ID。
#[must_use]
pub fn builtin_media_source_modules() -> &'static Map<String, Value> {
    object(&data()["media"]["builtin_source_modules"])
}

/// 内置存储类型目录（类型、名称、图标、是否远程）。
#[must_use]
pub fn storage_catalog() -> &'static [Value] {
    array(&data()["storage"]["catalog"])
}

/// 内置默认分类策略（`build_default_classification_policy()`）。
#[must_use]
pub fn default_classification_policy() -> &'static Value {
    &data()["classification"]["default_policy"]
}

/// 过滤规则串语法说明（`RULE_STRING_SYNTAX`）。
#[must_use]
pub fn rule_string_syntax() -> &'static Value {
    &data()["rules"]["rule_string_syntax"]
}

/// 规则组默认用量结构（`default_rule_group_usage()`）。
#[must_use]
pub fn default_rule_group_usage() -> Value {
    data()["rules"]["rule_group_usage_default"].clone()
}

/// `SystemConfigKey` 的 `(name, value)` 列表。
#[must_use]
pub fn system_config_keys() -> &'static [Value] {
    array(&data()["system"]["system_config_keys"])
}

/// 普通用户可读的 `SystemConfigKey` 值（`_PUBLIC_SYSTEM_CONFIG_KEYS`）。
#[must_use]
pub fn public_system_config_keys() -> &'static [Value] {
    array(&data()["system"]["public_system_config_keys"])
}

/// 普通用户可读的部署设置（`_PUBLIC_SETTINGS_KEYS`）。
#[must_use]
pub fn public_settings_keys() -> &'static [Value] {
    array(&data()["system"]["public_settings_keys"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_data_is_complete() {
        assert_eq!(setting_specs().len(), 210);
        assert_eq!(modules().len(), 12);
        assert!(app_version().starts_with('v'));
        assert!(!storage_catalog().is_empty());
        assert!(default_classification_policy()["categories"].is_array());
        assert!(rule_string_syntax().is_object() || rule_string_syntax().is_string());
        // 默认策略的 revision 为 0（未发布草稿）。
        assert_eq!(default_classification_policy()["revision"], 0);
    }
}
