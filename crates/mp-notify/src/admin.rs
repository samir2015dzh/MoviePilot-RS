//! 渠道管理员判定（Python `app.application.messaging.channel.admin` 与
//! `_MessageChannelModuleBase._should_reject_admin_command`）。
//!
//! 仅实现旧式配置名单；`ChannelAuthorizationService`（统一授权服务）尚未迁移，启用后
//! Python 会改由该服务判定，见 crate 文档“延后事项”。

use std::collections::BTreeSet;

use serde_json::Value;

use crate::py::{self, JsonMap};

/// `resolve_config_principal_ids(config, *keys)`：逗号分隔、去空白、去空项后的集合。
#[must_use]
pub fn resolve_config_principal_ids(config: &JsonMap, keys: &[&str]) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for key in keys {
        let raw = config
            .get(*key)
            .filter(|v| py::truthy(v))
            .map(py::py_str)
            .unwrap_or_default();
        for item in raw.split(',') {
            let item = py::strip(item);
            if !item.is_empty() {
                ids.insert(item.to_owned());
            }
        }
    }
    ids
}

/// 候选 ID 的 `str(x).strip()` 集合（忽略 `None` 与空串）。
fn candidates(principal_ids: &[Option<&Value>]) -> BTreeSet<String> {
    principal_ids
        .iter()
        .flatten()
        .filter(|v| !v.is_null())
        .map(|v| py::strip(&py::py_str(v)).to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

/// `matches_channel_admin`：授权名单与候选 ID 有交集。
#[must_use]
pub fn matches(authorized: &BTreeSet<String>, principal_ids: &[Option<&Value>]) -> bool {
    !authorized.is_empty() && !authorized.is_disjoint(&candidates(principal_ids))
}

/// 企业微信管理员：`WECHAT_ADMINS`，机器人模式再加 `WECHAT_BOT_CHAT_ID`。
#[must_use]
pub fn wechat_admins(config: &JsonMap) -> BTreeSet<String> {
    let mut keys = vec!["WECHAT_ADMINS"];
    if config.get("WECHAT_MODE").and_then(Value::as_str) == Some("bot") {
        keys.push("WECHAT_BOT_CHAT_ID");
    }
    resolve_config_principal_ids(config, &keys)
}

/// Telegram 管理员：`TELEGRAM_ADMINS` 与 `TELEGRAM_CHAT_ID`。
#[must_use]
pub fn telegram_admins(config: &JsonMap) -> BTreeSet<String> {
    resolve_config_principal_ids(config, &["TELEGRAM_ADMINS", "TELEGRAM_CHAT_ID"])
}

/// 微信 `ClawBot` 管理员：`WECHATCLAWBOT_ADMINS` 与 `WECHATCLAWBOT_DEFAULT_TARGET`。
#[must_use]
pub fn clawbot_admins(config: &JsonMap) -> BTreeSet<String> {
    resolve_config_principal_ids(
        config,
        &["WECHATCLAWBOT_ADMINS", "WECHATCLAWBOT_DEFAULT_TARGET"],
    )
}

/// `_should_reject_admin_command`：`admin_key` 名单为空时放行，否则不在渠道管理员中即拒绝。
#[must_use]
pub fn should_reject(
    config: &JsonMap,
    admin_key: &str,
    channel_admins: &BTreeSet<String>,
    principal_ids: &[Option<&Value>],
) -> bool {
    if resolve_config_principal_ids(config, &[admin_key]).is_empty() {
        return false;
    }
    !matches(channel_admins, principal_ids)
}
