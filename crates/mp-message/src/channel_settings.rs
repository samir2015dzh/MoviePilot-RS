//! 从官方版的渠道设置导入通知渠道（工单 #120）。
//!
//! 官方版 v3.3 起以系统配置 `ChannelSettings` 为准：连接、通知投递与机器人交互分开保存；`Notifications` 是升级前的旧值，不再
//! 更新，直接使用会用到过期的渠道。Rust 版只有一份 `Notifications`，所以启动时把 `ChannelSettings` 折算过来：
//!
//! - 只读取、不改写 `ChannelSettings`，退回官方版后渠道设置还是切换前的样子；
//! - 导入过的内容用摘要记在 [`IMPORTED_KEY`]。没有变化就不再导入，不会盖掉在 Rust 版里改过的渠道；
//!   退回官方版改过设置、再切换过来时，摘要变了，会重新导入。
//!
//! 折算规则同官方版 `app/application/messaging/channel/catalog.py` 的 `project_runtime_channels`：连接启用、凭据可用，
//! 且通知或交互至少开了一项，渠道才启用。Rust 版没有的能力见 [`limits`]。

use std::collections::BTreeSet;

use mp_notify::py;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

use crate::config::NOTIFICATIONS_KEY;

/// 官方版的渠道设置。
pub const CHANNEL_SETTINGS_KEY: &str = "ChannelSettings";
/// 已导入的 `ChannelSettings` 的 SHA-256，Rust 版自己的标记。
pub const IMPORTED_KEY: &str = "RustImportedChannelSettings";

/// 官方版移到投递规则里的默认目标：渠道类型、规则的目标类型、渠道配置键、话题配置键。
const DEFAULT_TARGETS: [(&str, &str, &str, Option<&str>); 3] = [
    (
        "telegram",
        "conversation",
        "TELEGRAM_CHAT_ID",
        Some("TELEGRAM_TOPIC_ID"),
    ),
    ("wechat", "user", "WECHAT_BOT_CHAT_ID", None),
    (
        "wechatclawbot",
        "user",
        "WECHATCLAWBOT_DEFAULT_TARGET",
        None,
    ),
];

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// 启用的投递规则；没有保存规则（插件渠道）时为 `None`。
fn active_rules(route: &Value) -> Option<Vec<&Value>> {
    let rules = route["rules"].as_array()?;
    // `enabled` 省略时为启用。
    let active = rules.iter().filter(|rule| rule["enabled"] != false);
    Some(active.collect())
}

/// 投递的消息类型，按出现次序去重。
fn message_types(route: &Value) -> Vec<Value> {
    let mut types: Vec<Value> = Vec::new();
    let listed: Vec<&Value> = match active_rules(route) {
        Some(rules) => rules
            .into_iter()
            .flat_map(|rule| items(&rule["message_types"]))
            .collect(),
        None => items(&route["message_types"]).collect(),
    };
    for kind in listed {
        if kind.as_str().is_some_and(|kind| !kind.is_empty()) && !types.contains(kind) {
            types.push(kind.clone());
        }
    }
    types
}

/// 连接配置加上从候补规则取回的默认目标。
fn provider_config(kind: &str, connection: &Value, route: &Value) -> Map<String, Value> {
    let mut config = connection["provider_config"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (_, target, key, topic) in DEFAULT_TARGETS.iter().filter(|item| item.0 == kind) {
        let fallback = active_rules(route)
            .into_iter()
            .flatten()
            .find(|rule| rule["fallback_only"] == true && text(rule, "kind") == *target);
        let Some(rule) = fallback else { continue };
        config.insert((*key).to_owned(), rule["target"].clone());
        if let (Some(topic), Some(thread)) = (topic, rule["thread_id"].as_str()) {
            config.insert((*topic).to_owned(), json!(thread));
        }
    }
    config
}

/// 折算成 `Notifications` 的写法；`settings` 不是官方版的对象时为 `None`。
#[must_use]
pub fn project(settings: &Value) -> Option<Vec<Value>> {
    let connections = settings.get("connections")?.as_object()?;
    let project = |(id, connection): (&String, &Value)| {
        let kind = text(connection, "provider");
        let route = &settings["notifications"][id];
        let notify = route["enabled"] == true;
        let interact = settings["interactions"][id]["enabled"] == true;
        let ready = matches!(text(connection, "credential_status"), "" | "ready");
        json!({
            "id": id,
            "name": connection["name"],
            "type": kind,
            "config": provider_config(kind, connection, route),
            "switchs": if notify { message_types(route) } else { Vec::new() },
            "enabled": connection["enabled"] == true && ready && (notify || interact),
        })
    };
    Some(connections.iter().map(project).collect())
}

/// 启用的渠道用到、而 Rust 版没有的设置：`(渠道名称, 说明)`。
#[must_use]
pub fn limits(settings: &Value) -> Vec<(String, &'static str)> {
    let mut found = Vec::new();
    for channel in project(settings).unwrap_or_default() {
        let id = text(&channel, "id");
        let kind = text(&channel, "type");
        if channel["enabled"] != true || !DEFAULT_TARGETS.iter().any(|item| item.0 == kind) {
            continue;
        }
        let route = &settings["notifications"][id];
        let policy = &settings["interactions"][id];
        let rules = active_rules(route)
            .filter(|_| route["enabled"] == true)
            .unwrap_or_default();
        let default = |rule: &Value| {
            text(rule, "kind") == "bound"
                || (rule["fallback_only"] == true
                    && DEFAULT_TARGETS
                        .iter()
                        .any(|item| item.0 == kind && item.1 == text(rule, "kind")))
        };
        let fallbacks: BTreeSet<_> = rules
            .iter()
            .filter(|rule| rule["fallback_only"] == true)
            .map(|rule| (text(rule, "target"), text(rule, "thread_id")))
            .collect();
        let mut add = |applies: bool, limit| {
            if applies {
                found.push((text(&channel, "name").to_owned(), limit));
            }
        };
        add(
            rules.iter().any(|rule| !default(rule)) || fallbacks.len() > 1,
            "有指定接收对象的投递规则；Rust 版只发给绑定的账号和一个默认目标",
        );
        add(
            rules.iter().any(|rule| {
                let audiences = items(&rule["audiences"]).next().is_some();
                audiences
                    || !matches!(text(rule, "audience"), "" | "any")
                    || py::truthy(&rule["send_time"])
                    || py::truthy(&rule["legacy_usernames"])
                    || py::truthy(&rule["owner_identity"])
            }),
            "投递规则限定了范围、时间或账号；Rust 版只按「消息类型开关」和统一的发送时段决定",
        );
        add(
            route["enabled"] == true && policy["enabled"] == false,
            "只开了通知、关了机器人交互；Rust 版两者用同一个开关，已授权的成员可以使用机器人",
        );
        let interacting = policy["enabled"] == true;
        add(
            interacting && !matches!(text(policy, "admission"), "" | "manual"),
            "机器人按规则或对所有人自动放行；Rust 版一律由管理员批准，没有批准过的人要重新申请",
        );
        add(
            interacting && !matches!(text(policy, "auto_download"), "" | "off"),
            "开了搜索后自动择优下载；Rust 版要在消息里选择资源",
        );
    }
    found
}

/// 按需把 `ChannelSettings` 导入 `Notifications`；返回导入的渠道数，没有导入时为 `None`。
///
/// # Errors
///
/// 读写数据库失败，此时没有改动。
pub async fn import(pool: &PgPool) -> Result<Option<usize>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query(
        "SELECT value::text AS value, encode(sha256(convert_to(value::text, 'UTF8')), 'hex') AS digest \
         FROM systemconfig WHERE key = $1 AND value IS NOT NULL FOR UPDATE",
    )
    .bind(CHANNEL_SETTINGS_KEY)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let digest: String = row.try_get("digest")?;
    let imported: Option<Option<String>> =
        sqlx::query_scalar("SELECT value #>> '{}' FROM systemconfig WHERE key = $1")
            .bind(IMPORTED_KEY)
            .fetch_optional(&mut *tx)
            .await?;
    if imported.flatten().as_deref() == Some(digest.as_str()) {
        return Ok(None);
    }
    let settings = serde_json::from_str(row.try_get("value")?).unwrap_or(Value::Null);
    let Some(channels) = project(&settings) else {
        tracing::warn!("{CHANNEL_SETTINGS_KEY} 格式不正确，没有导入通知渠道");
        return Ok(None);
    };
    let count = channels.len();
    for (key, value) in [
        (NOTIFICATIONS_KEY, Value::Array(channels)),
        (IMPORTED_KEY, Value::String(digest)),
    ] {
        sqlx::query(
            "INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json)) \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        )
        .bind(key)
        .bind(value.to_string())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Some(count))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{limits, project};

    fn settings(connection: &Value, route: &Value, policy: &Value) -> Value {
        let mut base = json!({"id": "c1", "name": "通知", "provider": "telegram", "enabled": true,
            "provider_config": {"TELEGRAM_TOKEN": "t"}});
        for (key, value) in connection.as_object().unwrap() {
            base[key] = value.clone();
        }
        json!({"connections": {"c1": base}, "notifications": {"c1": route}, "interactions": {"c1": policy}, "orders": {}})
    }

    #[test]
    fn projects_connection_route_and_default_target() {
        let route = json!({"enabled": true, "message_types": ["旧"], "rules": [
            {"kind": "bound", "message_types": ["订阅", "站点"]},
            {"kind": "bound", "message_types": ["插件"], "enabled": false},
            {"kind": "conversation", "target": "-100", "thread_id": "7", "fallback_only": true, "message_types": ["站点", "其它"]},
        ]});
        let all = settings(&json!({}), &route, &json!({"enabled": true}));
        assert_eq!(
            project(&all).unwrap(),
            [
                json!({"id": "c1", "name": "通知", "type": "telegram", "enabled": true, "switchs": ["订阅", "站点", "其它"],
                "config": {"TELEGRAM_TOKEN": "t", "TELEGRAM_CHAT_ID": "-100", "TELEGRAM_TOPIC_ID": "7"}})
            ]
        );
        assert_eq!(limits(&all), []);
    }

    #[test]
    fn enabled_needs_a_ready_connection_and_one_feature() {
        let on = json!({"enabled": true, "message_types": ["站点"]});
        let off = json!({"enabled": false, "message_types": ["站点"]});
        let state = |connection: Value, route: &Value, policy: &Value| {
            let channel = project(&settings(&connection, route, policy))
                .unwrap()
                .remove(0);
            (
                channel["enabled"] == true,
                channel["switchs"].as_array().unwrap().len(),
            )
        };
        assert_eq!(state(json!({}), &on, &off), (true, 1));
        // 只开交互：不发事件通知。
        assert_eq!(state(json!({}), &off, &on), (true, 0));
        assert_eq!(state(json!({}), &off, &off), (false, 0));
        assert_eq!(state(json!({"enabled": false}), &on, &on), (false, 1));
        let pending = json!({"credential_status": "verification_required"});
        assert_eq!(state(pending, &on, &on), (false, 1));
        assert_eq!(project(&json!(null)), None);
        assert_eq!(project(&json!({"connections": {}})), Some(Vec::new()));
    }

    #[test]
    fn unsupported_options_are_reported() {
        let route = json!({"enabled": true, "rules": [
            {"kind": "user", "target": "1", "message_types": ["站点"], "audiences": ["admin"]}]});
        let policy = json!({"enabled": true, "admission": "open", "auto_download": "all"});
        assert_eq!(limits(&settings(&json!({}), &route, &policy)).len(), 4);
        assert_eq!(
            limits(&settings(
                &json!({}),
                &json!({"enabled": true, "rules": []}),
                &json!({"enabled": false})
            ))
            .len(),
            1
        );
        // 停用的和已经去掉的渠道不提示。
        assert_eq!(
            limits(&settings(&json!({"enabled": false}), &route, &policy)),
            []
        );
        assert_eq!(
            limits(&settings(&json!({"provider": "slack"}), &route, &policy)),
            []
        );
    }
}
