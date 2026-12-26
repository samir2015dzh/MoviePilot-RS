//! 通知路由（Python `app/chain/_messaging.py` 的 `_notification_route_steps`）。
//!
//! 每类消息按通知开关（系统配置 `NotificationSwitchs`）发给管理员、关联用户或全部用户。指定了接收人的消息不查开关，只发
//! 给该接收人。用户没有绑定任何渠道时不发送，不会改成群发。

use mp_media::text::{py_str, truthy};
use mp_notify::py;
use mp_runtime::event::BoxFuture;
use serde_json::{Map, Value};

use crate::message::{MESSAGE_TYPES, Message, RouteScope};

/// 用户通知绑定的来源（`ChainUserRepository.get_notification_settings`）。
pub trait SettingsLookup: Send + Sync {
    /// 指定用户名的个人设置；用户不存在时为 `None`。
    fn settings<'a>(
        &'a self,
        username: &'a str,
    ) -> BoxFuture<'a, Result<Option<Map<String, Value>>, String>>;
}

/// 一次投递。
#[derive(Debug, Clone, PartialEq)]
pub struct Delivery {
    /// 已确定目标与范围的消息。
    pub message: Message,
    /// 不受发送时段限制。
    pub immediately: bool,
}

/// 通知开关：`(消息类型, 范围)`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Switches(Vec<(Option<String>, Option<String>)>);

impl Switches {
    /// 解析 `NotificationSwitchs`；不是对象或字段类型不符的项记录后跳过。
    #[must_use]
    pub fn parse(config: &Value) -> Self {
        let mut out = Vec::new();
        for item in config.as_array().into_iter().flatten() {
            let Some(fields) = item.as_object() else {
                tracing::warn!("NotificationSwitchs 配置格式不正确，已跳过");
                continue;
            };
            let text = |name: &str, default: Option<&str>| match fields.get(name) {
                None => Ok(default.map(str::to_owned)),
                Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.clone())),
                Some(_) => Err(()),
            };
            if let (Ok(kind), Ok(action)) = (text("type", None), text("action", Some("all"))) {
                out.push((kind, action));
            } else {
                tracing::error!("NotificationSwitchs 配置校验失败，已跳过");
            }
        }
        Self(out)
    }

    /// `get_notification_switch`：该类消息的发送范围，没有配置时只发给管理员。
    #[must_use]
    pub fn action(&self, mtype: &str) -> &str {
        self.0
            .iter()
            .find(|(kind, _)| kind.as_deref() == Some(mtype))
            .and_then(|(_, action)| action.as_deref())
            .filter(|action| !action.is_empty())
            .unwrap_or("admin")
    }

    /// `get_user_notification_types`：发送范围恰好为全部用户的消息类型，普通用户可以在历史里看到。
    #[must_use]
    pub fn public_types(&self) -> Vec<String> {
        MESSAGE_TYPES
            .iter()
            .filter(|mtype| self.action(mtype) == "all")
            .map(|mtype| (*mtype).to_owned())
            .collect()
    }

    /// `_notification_route_action`：指定了接收人时为 `None`。
    #[must_use]
    pub fn route_action(&self, message: &Message) -> Option<&str> {
        if message.userid_text().is_some() {
            return None;
        }
        Some(match message.mtype.as_deref() {
            None | Some("") => "admin",
            Some(mtype) => self.action(mtype),
        })
    }
}

struct Router<'a> {
    message: &'a Message,
    mtype: String,
    superuser: &'a str,
    lookup: &'a dyn SettingsLookup,
    admin_sent: bool,
    out: Vec<Delivery>,
}

impl Router<'_> {
    fn deliver(&mut self, targets: Option<Map<String, Value>>, scope: RouteScope) {
        let mut message = self.message.clone();
        message.targets = targets;
        message.scope = Some(scope);
        self.out.push(Delivery {
            message,
            immediately: false,
        });
    }

    /// 发给管理员。
    async fn admin(&mut self, note: String) -> Result<(), String> {
        tracing::info!("{note}");
        let targets = self.lookup.settings(self.superuser).await?;
        self.admin_sent = true;
        self.deliver(targets, RouteScope::Admin);
        Ok(())
    }

    async fn user(&mut self) -> Result<(), String> {
        let Some(username) = self.message.username_text() else {
            if self.admin_sent {
                tracing::info!("消息未关联用户，且管理员已收到消息");
                return Ok(());
            }
            return self
                .admin("消息未关联用户，消息将发送给管理员".into())
                .await;
        };
        if self.admin_sent && username == self.superuser {
            tracing::info!("用户 {username} 就是管理员，且已收到消息");
            return Ok(());
        }
        tracing::info!("{} 的消息已设置发送给用户 {username}", self.mtype);
        let Some(settings) = self.lookup.settings(&username).await? else {
            if self.admin_sent {
                tracing::info!("用户 {username} 不存在，消息无法发送到对应用户");
                return Ok(());
            }
            return self
                .admin(format!("用户 {username} 不存在，消息将发送给管理员"))
                .await;
        };
        let bound = settings
            .values()
            .any(|value| truthy(Some(value)) && !py::strip(&py_str(value)).is_empty());
        if !bound {
            tracing::info!("用户 {username} 未绑定通知渠道，消息不会发送");
            return Ok(());
        }
        if username == self.superuser {
            self.admin_sent = true;
        }
        self.deliver(Some(settings), RouteScope::User);
        Ok(())
    }
}

/// 计算一条消息的全部投递；`action` 为 `None` 表示消息自带接收人，原样投递。
///
/// # Errors
///
/// 读取用户绑定失败；此时不产生任何投递。
pub async fn deliveries(
    message: &Message,
    action: Option<&str>,
    superuser: &str,
    lookup: &dyn SettingsLookup,
) -> Result<Vec<Delivery>, String> {
    let Some(action) = action else {
        return Ok(vec![Delivery {
            message: message.clone(),
            immediately: message.userid_text().is_some(),
        }]);
    };
    let mut router = Router {
        message,
        mtype: message.mtype.clone().unwrap_or_else(|| "未分类".into()),
        superuser,
        lookup,
        admin_sent: false,
        out: Vec::new(),
    };
    for part in action.split(',').map(py::strip) {
        match part {
            "" | "admin" if !router.admin_sent => {
                let note = format!("{} 的消息已设置发送给管理员", router.mtype);
                router.admin(note).await?;
            }
            "user" => router.user().await?,
            "all" => {
                tracing::info!("{} 的消息已设置发送给所有用户", router.mtype);
                if !router.admin_sent {
                    let mut message = message.clone();
                    message.scope = Some(RouteScope::All);
                    router.out.push(Delivery {
                        message,
                        immediately: false,
                    });
                }
                break;
            }
            other => {
                let shown = if other.is_empty() { "admin" } else { other };
                tracing::info!("未知通知路由 {shown}，消息将按管理员范围发送");
                if !router.admin_sent {
                    router
                        .admin("通知路由无效，消息将发送给管理员".into())
                        .await?;
                }
            }
        }
    }
    Ok(router.out)
}
