//! 渠道管理动作（Python `WechatClawBotModule.channel_manage`）：扫码登录、状态、连接探测与登录缓存迁移。
//!
//! 目前只有微信 `ClawBot` 支持管理动作；找不到已保存的实例时，用表单参数创建临时客户端供未保存的配置扫码。

use std::sync::Arc;

use mp_notify::clawbot::bot::WechatClawBot;
use mp_notify::config::{NotifyClient, NotifyInstance};
use mp_notify::py;
use serde_json::{Map, Value};

use crate::channel::ChannelKind;
use crate::service::MessageService;

/// 没有渠道处理该动作时的提示。
pub const UNSUPPORTED: &str = "该通知渠道未启用或不支持此管理动作";

/// 管理动作的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ManageResult {
    /// 是否成功。
    pub success: bool,
    /// 提示。
    pub message: Option<String>,
    /// 数据。
    pub data: Value,
}

impl ManageResult {
    fn new(success: bool, message: impl Into<String>) -> Self {
        Self {
            success,
            message: Some(message.into()),
            data: Value::Null,
        }
    }

    fn from_data(data: Value) -> Self {
        Self {
            success: data.get("success").is_some_and(py::truthy),
            message: data.get("message").filter(|m| !m.is_null()).map(py::py_str),
            data,
        }
    }
}

fn text(params: &Map<String, Value>, name: &str) -> String {
    match params.get(name) {
        Some(value) if py::truthy(value) => py::strip(&py::py_str(value)).to_owned(),
        _ => String::new(),
    }
}

/// 使用已保存的实例或临时客户端。
enum Client {
    Saved(Arc<NotifyInstance>),
    Temporary(Box<WechatClawBot>),
}

impl Client {
    fn bot(&self) -> Option<&WechatClawBot> {
        match self {
            Self::Saved(instance) => match &instance.client {
                NotifyClient::WechatClawBot(bot) => Some(bot),
                _ => None,
            },
            Self::Temporary(bot) => Some(bot),
        }
    }
}

fn resolve(service: &MessageService, params: &Map<String, Value>) -> Result<Client, String> {
    let (source, fallback) = (text(params, "source"), text(params, "fallback_source"));
    let saved: Vec<Arc<NotifyInstance>> = service
        .channels()
        .into_iter()
        .filter(|channel| channel.kind == ChannelKind::WechatClawBot)
        .map(|channel| channel.instance)
        .collect();
    let candidates: Vec<&str> = [fallback.as_str(), source.as_str()]
        .into_iter()
        .filter(|name| !name.is_empty())
        .collect();
    if candidates.is_empty() {
        if let Some(first) = saved.first() {
            return Ok(Client::Saved(Arc::clone(first)));
        }
        return Err("微信 ClawBot 通知未启用或配置尚未保存，请先保存并启用当前渠道".into());
    }
    for name in &candidates {
        let found = saved
            .iter()
            .find(|instance| instance.conf.name.as_deref() == Some(name))
            .or_else(|| saved.iter().find(|instance| instance.conf.id == *name));
        if let Some(instance) = found {
            return Ok(Client::Saved(Arc::clone(instance)));
        }
    }
    let identity = if source.is_empty() {
        &fallback
    } else {
        &source
    };
    let name = if fallback.is_empty() {
        identity
    } else {
        &fallback
    };
    let config = [
        "WECHATCLAWBOT_BASE_URL",
        "WECHATCLAWBOT_DEFAULT_TARGET",
        "WECHATCLAWBOT_ADMINS",
        "WECHATCLAWBOT_POLL_TIMEOUT",
    ]
    .into_iter()
    .filter_map(|key| Some((key.to_owned(), params.get(key)?.clone())))
    .collect();
    let deps = service.client_deps();
    Ok(Client::Temporary(Box::new(WechatClawBot::new(
        &config,
        Some(name),
        Some(identity),
        deps.env,
        deps.clawbot_store,
    ))))
}

impl MessageService {
    /// 对指定渠道执行管理动作（`NotificationChain.manage_channel`）。
    pub async fn manage_channel(
        &self,
        channel: &str,
        action: &str,
        params: &Map<String, Value>,
    ) -> ManageResult {
        if !matches!(channel, "WechatClawBot" | "微信ClawBot") {
            return ManageResult::new(false, UNSUPPORTED);
        }
        let flag = |name: &str, default: bool| params.get(name).map_or(default, py::truthy);
        match action {
            "migrate_cache" => {
                let store = self.client_deps().clawbot_store;
                let (success, message) = WechatClawBot::migrate_cached_state(
                    store.as_ref(),
                    &text(params, "old_name"),
                    &text(params, "new_name"),
                    flag("cleanup_old", false),
                    flag("overwrite", false),
                );
                return ManageResult::new(success, message);
            }
            "reconcile_config" => {
                let list = |name: &str| match params.get(name) {
                    Some(Value::Array(items)) => items.clone(),
                    _ => Vec::new(),
                };
                let result = self.reconcile_channels(&list("previous"), &list("current"));
                return ManageResult {
                    data: Value::Null,
                    ..ManageResult::from_data(result)
                };
            }
            "status" | "refresh_qrcode" | "logout" | "test_connection" => {}
            other => {
                return ManageResult::new(false, format!("不支持的渠道管理动作：{other}"));
            }
        }
        let client = match resolve(self, params) {
            Ok(client) => client,
            Err(message) => return ManageResult::new(false, message),
        };
        let Some(bot) = client.bot() else {
            return ManageResult::new(false, UNSUPPORTED);
        };
        match action {
            "status" => {
                let (remote, qrcode) = (
                    flag("refresh_remote", true),
                    flag("auto_generate_qrcode", true),
                );
                ManageResult::from_data(bot.get_status(remote, qrcode).await)
            }
            "refresh_qrcode" => ManageResult::from_data(bot.refresh_qrcode().await),
            "logout" => ManageResult::from_data(bot.logout()),
            _ => {
                let (success, message) = bot.test_connection().await;
                ManageResult::new(success, py::py_str(&message))
            }
        }
    }

    /// 配置变更后迁移改名实例的登录缓存、清理已删除实例的缓存（`reconcile_cached_states`）。
    #[must_use]
    pub fn reconcile_channels(&self, previous: &[Value], current: &[Value]) -> Value {
        let store = self.client_deps().clawbot_store;
        WechatClawBot::reconcile_cached_states(store.as_ref(), previous, current)
    }
}
