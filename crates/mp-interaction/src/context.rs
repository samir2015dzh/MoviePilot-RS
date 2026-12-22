//! 一次交互的渠道、来源与用户（Python `InteractionContext` 与 `ChannelCapabilityManager` 的相关部分）。

use mp_message::Message;
use mp_message::channel::ChannelKind;
use mp_notify::incoming::Channel;
use mp_notify::py;
use serde_json::{Value, json};

/// 可以发来消息的渠道。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatChannel {
    /// Telegram。
    Telegram,
    /// 企业微信。
    Wechat,
    /// 微信 `ClawBot`。
    WechatClawBot,
    /// 网页。
    Web,
}

impl From<Channel> for ChatChannel {
    fn from(channel: Channel) -> Self {
        match channel {
            Channel::Telegram => Self::Telegram,
            Channel::Wechat => Self::Wechat,
            Channel::WechatClawBot => Self::WechatClawBot,
        }
    }
}

impl ChatChannel {
    /// 按 `NotificationChannel` 取值识别。
    #[must_use]
    pub fn from_value(value: &str) -> Option<Self> {
        [Self::Telegram, Self::Wechat, Self::WechatClawBot, Self::Web]
            .into_iter()
            .find(|channel| channel.value() == value)
    }

    /// `NotificationChannel` 取值。
    #[must_use]
    pub fn value(self) -> &'static str {
        match self.kind() {
            Some(kind) => kind.value(),
            None => "Web",
        }
    }

    /// 对应的通知渠道；网页没有投递渠道。
    #[must_use]
    pub fn kind(self) -> Option<ChannelKind> {
        match self {
            Self::Telegram => Some(ChannelKind::Telegram),
            Self::Wechat => Some(ChannelKind::Wechat),
            Self::WechatClawBot => Some(ChannelKind::WechatClawBot),
            Self::Web => None,
        }
    }

    /// 个人设置中的绑定键（`{渠道}_userid`）。
    #[must_use]
    pub fn binding_key(self) -> &'static str {
        self.kind().map_or("web_userid", ChannelKind::target_key)
    }

    /// 成员由 `mp-authorization` 管理；网页用户已经登录。
    #[must_use]
    pub fn managed(self) -> bool {
        self != Self::Web
    }

    /// 支持按钮与按钮回调。
    #[must_use]
    pub fn buttons(self) -> bool {
        self == Self::Telegram
    }

    /// 支持更新已发出的消息。
    #[must_use]
    pub fn editing(self) -> bool {
        self == Self::Telegram
    }

    /// 支持 Markdown。
    #[must_use]
    pub fn markdown(self) -> bool {
        self != Self::Wechat
    }
}

/// 一次交互的上下文；由接口直接触发的命令没有渠道与用户。
#[derive(Debug, Clone, PartialEq)]
pub struct Context {
    /// 渠道。
    pub channel: Option<ChatChannel>,
    /// 渠道实例名称；网页为用户名。
    pub source: Option<String>,
    /// 渠道内的用户标识（文本或整数）。
    pub userid: Value,
    /// 显示名称。
    pub username: Option<String>,
    /// 原消息编号。
    pub message_id: Value,
    /// 原会话编号。
    pub chat_id: Option<String>,
}

impl Context {
    /// 用户标识的文本。
    #[must_use]
    pub fn user_text(&self) -> String {
        py::py_str(&self.userid)
    }

    /// 是否有渠道支持按钮。
    #[must_use]
    pub fn buttons(&self) -> bool {
        self.channel.is_some_and(ChatChannel::buttons)
    }

    /// 发给本人的消息，写入历史。
    #[must_use]
    pub fn message(&self, title: impl Into<String>) -> Message {
        Message {
            channel: self.channel.map(|channel| channel.value().to_owned()),
            source: self.source.clone(),
            userid: self.userid.clone(),
            username: json!(self.username),
            title: Some(title.into()),
            ..Message::default()
        }
    }

    /// 发给本人的交互提示，不写历史。
    #[must_use]
    pub fn reply(&self, title: impl Into<String>) -> Message {
        Message {
            save_history: false,
            ..self.message(title)
        }
    }

    /// 只能送到本人私聊的提示。
    #[must_use]
    pub fn private_reply(&self, title: impl Into<String>) -> Message {
        Message {
            private_delivery: true,
            ..self.reply(title)
        }
    }

    /// 带上原消息，渠道据此更新原消息或回到原会话。
    #[must_use]
    pub fn in_place(&self, message: Message) -> Message {
        Message {
            original_message_id: self.message_id.clone(),
            original_chat_id: self.chat_id.clone(),
            ..message
        }
    }

    /// 不指向原消息：结果另发新消息，不更新也不回到原会话。
    #[must_use]
    pub fn detached(&self) -> Self {
        Self {
            message_id: Value::Null,
            chat_id: None,
            ..self.clone()
        }
    }

    /// 是否来自与机器人的私聊；无法确定时按群聊处理。
    ///
    /// 企业微信应用消息只有私聊；`ClawBot` 的会话编号不一定等于用户编号，群聊编号以 `@chatroom` 结尾。
    #[must_use]
    pub fn is_private(&self) -> bool {
        match self.channel {
            Some(ChatChannel::Telegram) => self.chat_id.as_deref() == Some(&self.user_text()),
            Some(ChatChannel::WechatClawBot) => self
                .chat_id
                .as_deref()
                .is_none_or(|chat| !chat.ends_with("@chatroom")),
            Some(ChatChannel::Wechat | ChatChannel::Web) => true,
            None => false,
        }
    }
}
