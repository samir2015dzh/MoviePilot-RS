//! 通知渠道配置的保存校验（Python `app/api/endpoints/notification.py` 的 `_normalize_configs`）与对外脱敏。

use std::collections::HashSet;

use mp_notify::py;
use serde_json::{Map, Value, json};

/// 渠道配置的系统配置键。
pub const NOTIFICATIONS_KEY: &str = mp_notify::config::NOTIFICATIONS_KEY;
/// 通知开关的系统配置键。
pub const SWITCHES_KEY: &str = "NotificationSwitchs";
/// 通知模板的系统配置键。
pub const TEMPLATES_KEY: &str = "NotificationTemplates";
/// 发送时段的系统配置键。
pub const SEND_TIME_KEY: &str = "NotificationSendTime";
/// 通知中心清理水位的系统配置键。
pub const CLEAR_BEFORE_KEY: &str = "NotificationClearBefore";

/// 脱敏后的占位值。
const REDACTED: &str = "***";

/// 请求体中的一条渠道配置（`NotificationConf` 校验后的 `model_dump()`，含 `id`、`name`、`type`、`config`、
/// `switchs`、`enabled`）。
pub type ConfigItem = Map<String, Value>;

/// 已迁移到渠道成员授权的旧配置键（`LEGACY_CHANNELS`）。
fn legacy_keys(kind: &str) -> &'static [&'static str] {
    match kind {
        "telegram" => &["TELEGRAM_USERS", "TELEGRAM_ADMINS"],
        "wechat" => &["", "WECHAT_ADMINS"],
        "wechatclawbot" => &["", "WECHATCLAWBOT_ADMINS"],
        _ => &[],
    }
}

/// 规整渠道身份与名称，去掉旧的成员配置键。
///
/// `validate` 为真时校验稳定身份（新保存的值）；旧值只用于对账，允许身份重复以便修复。
///
/// # Errors
///
/// 身份为空或重复，名称为空或重复；说明可直接给用户看。
pub fn normalize(items: Vec<ConfigItem>, validate: bool) -> Result<Vec<Value>, String> {
    let mut names = HashSet::new();
    let mut identities = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for mut item in items {
        let text = |name: &str| {
            let text = item.get(name).and_then(Value::as_str).unwrap_or_default();
            py::strip(text).to_owned()
        };
        let (identity, name) = (text("id"), text("name"));
        if validate && (identity.is_empty() || identities.contains(&identity)) {
            return Err("通知渠道稳定身份ID不能为空或重复".into());
        }
        identities.insert(identity.clone());
        if name.is_empty() {
            return Err("通知渠道名称不能为空".into());
        }
        if !names.insert(name.to_lowercase()) {
            return Err(format!("通知渠道名称重复：{name}"));
        }
        let legacy = legacy_keys(item.get("type").and_then(Value::as_str).unwrap_or_default());
        if !legacy.is_empty() {
            let mut config = match item.get("config") {
                Some(Value::Object(config)) => config.clone(),
                _ => Map::new(),
            };
            for key in legacy {
                config.shift_remove(*key);
            }
            item.insert("config".into(), Value::Object(config));
        }
        item.insert("id".into(), Value::String(identity));
        item.insert("name".into(), Value::String(name));
        out.push(Value::Object(item));
    }
    Ok(out)
}

/// 已保存的配置：字段不全的旧值补上默认字段与临时身份，非对象项跳过。
#[must_use]
pub fn previous_items(saved: &Value) -> Vec<ConfigItem> {
    saved
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|item| {
            let text = |name: &str, default: &str| match item.get(name) {
                Some(value) if py::truthy(value) => py::py_str(value),
                _ => default.to_owned(),
            };
            let id = match item.get("id") {
                Some(id) if py::truthy(id) => id.clone(),
                _ => json!(format!(
                    "legacy-{}-{}",
                    text("type", "notification"),
                    text("name", "unnamed")
                )),
            };
            let get = |name: &str, default: Value| item.get(name).cloned().unwrap_or(default);
            let mut out = Map::new();
            out.insert("id".into(), id);
            out.insert("name".into(), get("name", Value::Null));
            out.insert("type".into(), get("type", Value::Null));
            out.insert("config".into(), get("config", json!({})));
            out.insert("switchs".into(), get("switchs", json!([])));
            out.insert("enabled".into(), get("enabled", json!(false)));
            out
        })
        .collect()
}

/// 渠道配置里的凭据字段：令牌、密钥与 Webhook 地址，以及带账号、密码或查询参数的地址。
fn is_secret(key: &str, value: &str) -> bool {
    const MARKS: [&str; 6] = ["TOKEN", "SECRET", "AESKEY", "PASSWORD", "WEBHOOK", "COOKIE"];
    let key = key.to_ascii_uppercase();
    let address = value.split_once("://").is_some_and(|(_, rest)| {
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        host.contains('@') || rest.contains('?')
    });
    address || MARKS.iter().any(|mark| key.contains(mark)) || key.ends_with("KEY")
}

/// 对外返回的渠道配置：凭据替换为 `***`。
#[must_use]
pub fn redacted(items: &[Value]) -> Value {
    fn mask(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, value) in map.iter_mut() {
                    match value {
                        Value::String(text) if !text.is_empty() && is_secret(key, text) => {
                            REDACTED.clone_into(text);
                        }
                        other => mask(other),
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(mask),
            _ => {}
        }
    }
    let mut out = Value::Array(items.to_vec());
    for item in out.as_array_mut().into_iter().flatten() {
        if let Some(config) = item.get_mut("config") {
            mask(config);
        }
    }
    out
}

/// 把请求中仍是占位值的凭据还原为同一身份已保存的值：页面可以原样提交脱敏后的配置，不会把 `***` 存成令牌。
pub fn restore_redacted(items: &mut [Value], previous: &[Value]) {
    for item in items {
        let saved = previous
            .iter()
            .find(|saved| saved["id"] == item["id"] && saved["type"] == item["type"])
            .and_then(|saved| saved["config"].as_object());
        let (Some(saved), Some(config)) = (saved, item["config"].as_object_mut()) else {
            continue;
        };
        for (key, value) in config.iter_mut() {
            if value.as_str() == Some(REDACTED)
                && let Some(original) = saved.get(key)
            {
                value.clone_from(original);
            }
        }
    }
}
