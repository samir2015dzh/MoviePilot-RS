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
        if !names.insert(name.to_uppercase().to_lowercase()) {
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

/// 名称表明是凭据的字段：令牌、密钥与 Webhook 地址。
fn is_secret_key(key: &str) -> bool {
    const MARKS: [&str; 6] = ["TOKEN", "SECRET", "AESKEY", "PASSWORD", "WEBHOOK", "COOKIE"];
    let key = key.to_ascii_uppercase();
    MARKS.iter().any(|mark| key.contains(mark)) || key.ends_with("KEY")
}

/// 带账号、密码或查询参数的地址，其中可能有凭据。
fn is_secret_url(value: &str) -> bool {
    value.split_once("://").is_some_and(|(_, rest)| {
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        host.contains('@') || rest.contains('?')
    })
}

/// 对外返回的渠道配置：凭据替换为 `***`，不论值是文本、数字还是列表。
#[must_use]
pub fn redacted(items: &[Value]) -> Value {
    fn mask(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, value) in map.iter_mut() {
                    if is_secret_key(key) && py::truthy(value) {
                        *value = json!(REDACTED);
                    } else {
                        mask(value);
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(mask),
            Value::String(text) if is_secret_url(text) => REDACTED.clone_into(text),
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
    fn restore(value: &mut Value, saved: &Value) {
        match value {
            Value::String(text) if text == REDACTED => value.clone_from(saved),
            Value::Object(map) => {
                for (key, value) in map.iter_mut() {
                    if let Some(saved) = saved.get(key) {
                        restore(value, saved);
                    }
                }
            }
            Value::Array(items) => {
                for (index, value) in items.iter_mut().enumerate() {
                    if let Some(saved) = saved.get(index) {
                        restore(value, saved);
                    }
                }
            }
            _ => {}
        }
    }
    for item in items {
        let saved = previous
            .iter()
            .find(|saved| saved["id"] == item["id"] && saved["type"] == item["type"]);
        if let Some(saved) = saved {
            restore(&mut item["config"], &saved["config"]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_masked_and_restored() {
        let saved = json!([{"id": "1", "type": "wechat", "config": {
            "WECHAT_APP_SECRET": 123, "WECHAT_TOKEN": "t", "WECHAT_ENCODING_AESKEY": ["k"], "WECHAT_CORPID": "corp", "EMPTY_TOKEN": "",
            "WECHAT_PROXY": "https://u:p@proxy.example.invalid", "LIST": [{"HOOK": "https://hook.example.invalid/?key=1"}, "x"],
        }}]);
        let saved = saved.as_array().unwrap();
        let masked = redacted(saved);
        assert_eq!(
            masked[0]["config"],
            json!({
                "WECHAT_APP_SECRET": "***", "WECHAT_TOKEN": "***", "WECHAT_ENCODING_AESKEY": "***", "WECHAT_CORPID": "corp", "EMPTY_TOKEN": "",
                "WECHAT_PROXY": "***", "LIST": [{"HOOK": "***"}, "x"],
            })
        );
        let mut submitted = masked.as_array().unwrap().clone();
        restore_redacted(&mut submitted, saved);
        assert_eq!(submitted, *saved);
        // 换了身份或类型时不还原，凭据不会跟着跑到别的渠道。
        let mut other = masked.as_array().unwrap().clone();
        other[0]["type"] = json!("telegram");
        restore_redacted(&mut other, saved);
        assert_eq!(other[0]["config"]["WECHAT_TOKEN"], "***");
    }
}
