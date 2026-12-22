//! 最小接线：从 `SystemConfig` `Notifications` 读取通知配置并创建渠道客户端。
//!
//! 对应 Python `ServiceConfigHelper.get_notification_configs()` 与各渠道模块的
//! `init_service`：非字典项告警跳过，结构校验失败记错误跳过；按 `type` 与 `enabled`
//! 选出 `wechat`、`telegram`、`wechatclawbot` 实例，单个实例初始化失败只记错误不影响其余实例。

use std::sync::Arc;

use serde_json::Value;

use crate::clawbot::bot::{StateStore, WechatClawBot};
use crate::py::{self, JsonMap};
use crate::runtime::NotifyEnv;
use crate::telegram::client::{Telegram, TelegramDeps};
use crate::wechat::app::WeChat;

/// `SystemConfig` 键名。
pub const NOTIFICATIONS_KEY: &str = "Notifications";

/// 通知配置（Python `NotificationConf`）。
#[derive(Debug, Clone, PartialEq)]
pub struct NotificationConf {
    /// 稳定渠道身份（缺失时生成 UUID4）
    pub id: String,
    /// 名称
    pub name: Option<String>,
    /// 类型 `telegram`/`wechat`/`wechatclawbot`
    pub kind: Option<String>,
    /// 渠道配置；`None` 表示配置显式为 `null`
    pub config: Option<JsonMap>,
    /// 场景开关名称
    pub switchs: Vec<String>,
    /// 是否启用
    pub enabled: bool,
}

fn opt_string(map: &JsonMap, key: &str) -> Result<Option<String>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(format!(
            "{key}: Input should be a valid string [input_value={}]",
            py::py_repr(other)
        )),
    }
}

impl NotificationConf {
    /// 按 `NotificationConf(**conf)` 的字段类型校验一条配置。
    pub fn from_map(map: &JsonMap, env: &NotifyEnv) -> Result<Self, String> {
        let id = match map.get("id") {
            None => env.hooks.uuid4(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => {
                return Err(format!(
                    "id: Input should be a valid string [input_value={}]",
                    py::py_repr(other)
                ));
            }
        };
        let config = match map.get("config") {
            None => Some(JsonMap::new()),
            Some(Value::Null) => None,
            Some(Value::Object(m)) => Some(m.clone()),
            Some(other) => {
                return Err(format!(
                    "config: Input should be a valid dictionary [input_value={}]",
                    py::py_repr(other)
                ));
            }
        };
        let switchs = match map.get("switchs") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str().map(str::to_owned).ok_or_else(|| {
                        format!(
                            "switchs: Input should be a valid string [input_value={}]",
                            py::py_repr(v)
                        )
                    })
                })
                .collect::<Result<_, _>>()?,
            Some(other) => {
                return Err(format!(
                    "switchs: Input should be a valid list [input_value={}]",
                    py::py_repr(other)
                ));
            }
        };
        let enabled = match map.get("enabled") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(other) => {
                return Err(format!(
                    "enabled: Input should be a valid boolean [input_value={}]",
                    py::py_repr(other)
                ));
            }
        };
        Ok(Self {
            id,
            name: opt_string(map, "name")?,
            kind: opt_string(map, "type")?,
            config,
            switchs,
            enabled,
        })
    }
}

/// `ServiceConfigHelper.get_notification_configs()`：逐条校验，非法项记录后跳过。
#[must_use]
pub fn parse_notification_configs(value: &Value, env: &NotifyEnv) -> Vec<NotificationConf> {
    let Some(items) = value.as_array().filter(|a| !a.is_empty()) else {
        return Vec::new();
    };
    let mut configs = Vec::new();
    for item in items {
        let Value::Object(map) = item else {
            tracing::warn!(target: "mp_notify", "{NOTIFICATIONS_KEY} 配置格式不正确，已跳过：{}", py::py_str(item));
            continue;
        };
        match NotificationConf::from_map(map, env) {
            Ok(conf) => configs.push(conf),
            Err(err) => {
                let name = map
                    .get("name")
                    .map_or_else(|| "None".to_owned(), py::py_str);
                tracing::error!(target: "mp_notify", "{NOTIFICATIONS_KEY} 配置 {name} 校验失败，已跳过：{err}");
            }
        }
    }
    configs
}

/// 一个已创建的渠道客户端。
#[derive(Debug)]
pub enum NotifyClient {
    /// 企业微信应用
    Wechat(Box<WeChat>),
    /// Telegram
    Telegram(Box<Telegram>),
    /// 微信 `ClawBot`
    WechatClawBot(Box<WechatClawBot>),
}

/// 按配置名称索引的渠道实例。
#[derive(Debug)]
pub struct NotifyInstance {
    /// 配置
    pub conf: NotificationConf,
    /// 客户端
    pub client: NotifyClient,
}

/// 创建客户端所需的宿主依赖。
#[derive(Clone)]
pub struct ClientDeps {
    /// 运行环境
    pub env: NotifyEnv,
    /// Telegram 依赖
    pub telegram: TelegramDeps,
    /// `ClawBot` 登录状态存储
    pub clawbot_store: Arc<dyn StateStore>,
}

impl std::fmt::Debug for ClientDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientDeps")
            .field("env", &self.env)
            .finish_non_exhaustive()
    }
}

fn service_error(service: &str, conf: &NotificationConf, err: &str) {
    let name = conf
        .name
        .as_deref()
        .filter(|n| !n.is_empty())
        .unwrap_or("<未命名>");
    tracing::error!(target: "mp_notify", "初始化 {service} 服务实例 {name} 失败：{err}");
}

/// 各渠道 `init_service`：只创建启用且类型匹配的实例；企业微信智能机器人模式（WebSocket）尚未迁移，跳过并告警。
pub async fn build_clients(configs: &[NotificationConf], deps: &ClientDeps) -> Vec<NotifyInstance> {
    let mut out = Vec::new();
    for conf in configs.iter().filter(|c| c.enabled) {
        let Some(kind) = conf.kind.as_deref() else {
            continue;
        };
        if !matches!(kind, "wechat" | "telegram" | "wechatclawbot") {
            continue;
        }
        let Some(config) = conf.config.as_ref() else {
            service_error(kind, conf, "'NoneType' object is not a mapping");
            continue;
        };
        let client = match kind {
            "wechat" => {
                if config.get("WECHAT_MODE").and_then(Value::as_str) == Some("bot") {
                    let name = conf.name.as_deref().unwrap_or("<未命名>");
                    tracing::warn!(target: "mp_notify", "企业微信智能机器人模式尚未支持，已跳过实例 {name}");
                    continue;
                }
                match WeChat::new(config, deps.env.clone()).await {
                    Ok(c) => NotifyClient::Wechat(Box::new(c)),
                    Err(e) => {
                        service_error(kind, conf, &e.to_string());
                        continue;
                    }
                }
            }
            "telegram" => NotifyClient::Telegram(Box::new(
                Telegram::new(config, deps.env.clone(), deps.telegram.clone()).await,
            )),
            _ => NotifyClient::WechatClawBot(Box::new(WechatClawBot::new(
                config,
                conf.name.as_deref(),
                Some(&conf.id),
                deps.env.clone(),
                deps.clawbot_store.clone(),
            ))),
        };
        out.push(NotifyInstance {
            conf: conf.clone(),
            client,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_and_skips_invalid() {
        let env = NotifyEnv::default();
        let value = json!([
            {"id": "a", "name": "tg", "type": "telegram", "config": {"TELEGRAM_TOKEN": "x"}, "enabled": true},
            "bad",
            {"name": 5, "type": "wechat"},
            {"id": "b", "name": "wx", "type": "wechat", "config": null},
        ]);
        let confs = parse_notification_configs(&value, &env);
        assert_eq!(confs.len(), 2);
        assert_eq!(confs[0].kind.as_deref(), Some("telegram"));
        assert!(confs[0].enabled);
        assert!(confs[1].config.is_none());
        assert!(!confs[1].enabled);
        assert!(parse_notification_configs(&Value::Null, &env).is_empty());
    }

    #[tokio::test]
    async fn builds_enabled_clients_without_network() {
        let env = NotifyEnv::default();
        let value = json!([
            {"id": "1", "name": "tg", "type": "telegram", "config": {}, "enabled": true},
            {"id": "2", "name": "wx", "type": "wechat", "config": {}, "enabled": true},
            {"id": "3", "name": "wxbot", "type": "wechat", "config": {"WECHAT_MODE": "bot"}, "enabled": true},
            {"id": "4", "name": "claw", "type": "wechatclawbot", "config": {}, "enabled": true},
            {"id": "5", "name": "off", "type": "telegram", "config": {}, "enabled": false},
            {"id": "6", "name": "other", "type": "slack", "config": {}, "enabled": true},
            {"id": "7", "name": "null", "type": "telegram", "config": null, "enabled": true},
        ]);
        let confs = parse_notification_configs(&value, &env);
        let deps = ClientDeps {
            env: env.clone(),
            telegram: TelegramDeps {
                images: Arc::new(crate::image::ProxyImageFetcher {
                    images: Arc::new(mp_image::ImageProxy::new(std::path::Path::new(""))),
                    config: Arc::new(mp_image::ImageConfig::default),
                }),
                markdown: Arc::new(crate::telegram::format::EscapeMarkdown),
                forwarder: None,
            },
            clawbot_store: Arc::new(crate::clawbot::bot::MemoryStateStore::default()),
        };
        let instances = build_clients(&confs, &deps).await;
        let names: Vec<_> = instances
            .iter()
            .map(|i| i.conf.name.clone().unwrap_or_default())
            .collect();
        assert_eq!(names, ["tg", "wx", "claw"]);
        assert!(matches!(
            instances[2].client,
            NotifyClient::WechatClawBot(_)
        ));
    }
}
