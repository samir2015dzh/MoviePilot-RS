//! 最小接线：从 `SystemConfig` `Notifications` 读取通知配置并创建渠道客户端。
//!
//! 对应 Python `ServiceConfigHelper.get_notification_configs()` 与各渠道模块的
//! `init_service`：非字典项告警跳过，结构校验失败记错误跳过；按 `type` 与 `enabled`
//! 选出 `wechat`、`telegram`、`wechatclawbot` 实例，单个实例初始化失败只记错误不影响其余实例。

use std::sync::Arc;

use serde_json::Value;

use crate::clawbot::bot::{StateStore, WechatClawBot};
use crate::py::JsonMap;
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
        Some(_) => Err(format!("{key}: Input should be a valid string")),
    }
}

impl NotificationConf {
    /// 按 `NotificationConf(**conf)` 的字段类型校验一条配置；错误提示不带提交的值（可能是渠道凭据）。
    pub fn from_map(map: &JsonMap, env: &NotifyEnv) -> Result<Self, String> {
        let id = match map.get("id") {
            None => env.hooks.uuid4(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err("id: Input should be a valid string".to_owned()),
        };
        let config = match map.get("config") {
            None => Some(JsonMap::new()),
            Some(Value::Null) => None,
            Some(Value::Object(m)) => Some(m.clone()),
            Some(_) => return Err("config: Input should be a valid dictionary".to_owned()),
        };
        let switchs = match map.get("switchs") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| "switchs: Input should be a valid string".to_owned())
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err("switchs: Input should be a valid list".to_owned()),
        };
        let enabled = match map.get("enabled") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("enabled: Input should be a valid boolean".to_owned()),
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
            tracing::warn!(target: "mp_notify", "{NOTIFICATIONS_KEY} 配置格式不正确，已跳过");
            continue;
        };
        match NotificationConf::from_map(map, env) {
            Ok(conf) => configs.push(conf),
            Err(err) => {
                let name = map.get("name").and_then(Value::as_str).unwrap_or("None");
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

/// 没有建成的渠道。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitFailure {
    /// 渠道类型
    pub kind: String,
    /// 配置名称
    pub name: Option<String>,
    /// 原因
    pub error: String,
    /// 不改配置也可能恢复（网络不通等），由后台定时重试
    pub retryable: bool,
}

/// [`build_clients`] 的结果。
#[derive(Debug, Default)]
pub struct BuiltClients {
    /// 建成的渠道
    pub instances: Vec<NotifyInstance>,
    /// 没有建成的渠道（Python `get_init_errors`）
    pub failures: Vec<InitFailure>,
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

/// 没有建成的原因，以及以后能否自行恢复。
struct BuildError {
    message: String,
    retryable: bool,
}

impl BuildError {
    /// 配置问题：不改配置就不会好。
    fn config(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            retryable: false,
        }
    }
}

async fn build_client(
    kind: &str,
    conf: &NotificationConf,
    deps: &ClientDeps,
) -> Result<NotifyClient, BuildError> {
    let config = conf
        .config
        .as_ref()
        .ok_or_else(|| BuildError::config("'NoneType' object is not a mapping"))?;
    Ok(match kind {
        "wechat" => {
            if config.get("WECHAT_MODE").and_then(Value::as_str) == Some("bot") {
                return Err(BuildError::config("智能机器人模式尚未支持"));
            }
            let client = WeChat::new(config, deps.env.clone()).await;
            // 配置齐全却没有取得凭据：接口或代理暂时连不上，或返回了无法识别的内容
            NotifyClient::Wechat(Box::new(client.map_err(|error| BuildError {
                message: error.to_string(),
                retryable: true,
            })?))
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
    })
}

/// 各渠道 `init_service`：只创建启用且类型匹配的实例；企业微信智能机器人模式（WebSocket）尚未迁移，记为没有建成。
pub async fn build_clients(configs: &[NotificationConf], deps: &ClientDeps) -> BuiltClients {
    let mut out = BuiltClients::default();
    for conf in configs.iter().filter(|c| c.enabled) {
        let Some(kind @ ("wechat" | "telegram" | "wechatclawbot")) = conf.kind.as_deref() else {
            continue;
        };
        match build_client(kind, conf, deps).await {
            Ok(client) => out.instances.push(NotifyInstance {
                conf: conf.clone(),
                client,
            }),
            Err(BuildError {
                message: error,
                retryable,
            }) => {
                let name = conf.name.as_deref().filter(|n| !n.is_empty());
                let name = name.unwrap_or("<未命名>");
                tracing::error!(target: "mp_notify", "初始化 {kind} 服务实例 {name} 失败：{error}");
                out.failures.push(InitFailure {
                    kind: kind.to_owned(),
                    name: conf.name.clone(),
                    error,
                    retryable,
                });
            }
        }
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
        let BuiltClients {
            instances,
            failures,
        } = build_clients(&confs, &deps).await;
        let failures: Vec<_> = failures
            .iter()
            .map(|f| (f.kind.as_str(), f.name.as_deref()))
            .collect();
        assert_eq!(
            failures,
            [("wechat", Some("wxbot")), ("telegram", Some("null"))]
        );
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
