//! 渠道实例的筛选、目标解析与发送（Python `app/modules/__init__.py` 的 `_MessageBase` 与三个渠道模块的 `post_message`）。

use std::sync::Arc;

use mp_media::text::{py_str, truthy};
use mp_notify::config::{NotificationConf, NotifyClient, NotifyInstance};
use mp_notify::py;
use mp_notify::telegram::client::SendMsg;
use serde_json::{Map, Value};

use crate::message::{Cards, Message, RouteScope, TextFormat, filled};

/// 可以发送通知的渠道类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChannelKind {
    /// Telegram。
    Telegram,
    /// 企业微信。
    Wechat,
    /// 微信 `ClawBot`。
    WechatClawBot,
}

impl ChannelKind {
    /// 渠道配置的 `type`。
    #[must_use]
    pub fn as_type(self) -> &'static str {
        match self {
            Self::Telegram => "telegram",
            Self::Wechat => "wechat",
            Self::WechatClawBot => "wechatclawbot",
        }
    }

    /// 按渠道配置的 `type` 识别。
    #[must_use]
    pub fn from_type(kind: &str) -> Option<Self> {
        match kind {
            "telegram" => Some(Self::Telegram),
            "wechat" => Some(Self::Wechat),
            "wechatclawbot" => Some(Self::WechatClawBot),
            _ => None,
        }
    }

    /// `NotificationChannel` 取值。
    #[must_use]
    pub fn value(self) -> &'static str {
        match self {
            Self::Telegram => "Telegram",
            Self::Wechat => "微信",
            Self::WechatClawBot => "微信ClawBot",
        }
    }

    /// 模块类名与显示名称，用于错误提示。
    #[must_use]
    pub fn module(self) -> (&'static str, &'static str) {
        match self {
            Self::Telegram => ("TelegramModule", "Telegram"),
            Self::Wechat => ("WechatModule", "企业微信"),
            Self::WechatClawBot => ("WechatClawBotModule", "微信 ClawBot"),
        }
    }

    /// 用户个人设置中的绑定键。
    #[must_use]
    pub fn target_key(self) -> &'static str {
        match self {
            Self::Telegram => "telegram_userid",
            Self::Wechat => "wechat_userid",
            Self::WechatClawBot => "wechatclawbot_userid",
        }
    }

    /// 管理员没有个人绑定时使用的默认目标配置键。
    fn admin_default_key(self) -> &'static str {
        match self {
            Self::Telegram => "TELEGRAM_CHAT_ID",
            Self::Wechat => "WECHAT_BOT_CHAT_ID",
            Self::WechatClawBot => "WECHATCLAWBOT_DEFAULT_TARGET",
        }
    }
}

/// 去掉首尾空白后非空的配置文本，原样返回。
fn text_of(map: &Map<String, Value>, key: &str) -> Option<String> {
    let value = map.get(key).filter(|value| truthy(Some(value)))?;
    let text = py_str(value);
    (!py::strip(&text).is_empty()).then_some(text)
}

/// 消息在本渠道的个人目标；Telegram 的标识原样使用，另外两个渠道去掉首尾空白。
fn personal_target(message: &Message, kind: ChannelKind) -> Option<String> {
    let target = text_of(message.targets.as_ref()?, kind.target_key())?;
    Some(match kind {
        ChannelKind::Telegram => target,
        _ => py::strip(&target).to_owned(),
    })
}

/// `check_message`：渠道实例是否处理这条消息。
///
/// 企业微信应用没有默认会话，`WECHAT_BOT_CHAT_ID` 只对智能机器人有效；应用模式缺少目标时会发给全体成员，管理员消息因此
/// 不把它当作默认目标（Python 不区分模式）。
#[must_use]
pub fn accepts(message: &Message, kind: ChannelKind, conf: &NotificationConf) -> bool {
    if filled(message.channel.as_deref()).is_some_and(|channel| channel != kind.value()) {
        return false;
    }
    if filled(message.source.as_deref()).is_some_and(|source| conf.name.as_deref() != Some(source))
    {
        return false;
    }
    let has_userid = message.userid_text().is_some();
    let has_target = has_userid || personal_target(message, kind).is_some();
    let config = conf.config.as_ref();
    let has_default = || {
        let usable = kind != ChannelKind::Wechat
            || config.and_then(|config| config.get("WECHAT_MODE")) == Some(&Value::from("bot"));
        usable && config.is_some_and(|config| text_of(config, kind.admin_default_key()).is_some())
    };
    match message.scope {
        Some(RouteScope::User) if !has_target => return false,
        Some(RouteScope::Admin) if !has_target && !has_default() => return false,
        _ => {}
    }
    let mtype = filled(message.mtype.as_deref());
    if message.scope.is_none() && !has_userid && mtype.is_none() {
        return message.targets.as_ref().is_some_and(|t| !t.is_empty());
    }
    has_userid || mtype.is_none_or(|mtype| conf.switchs.iter().any(|name| name == mtype))
}

/// 发送目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// 渠道内的用户标识。
    User(String),
    /// 渠道的默认目标。
    Default,
    /// 没有可用目标，不得发送。
    Missing,
}

/// 解析消息在本渠道的目标（`get_notification_userid`）。
///
/// 只有管理员与全部用户范围可以使用渠道默认目标。其他消息给出了目标却没有本渠道的标识时不发送；Python 的企业微信与
/// `ClawBot` 此时会改发默认目标（企业微信为全体成员）。
#[must_use]
pub fn resolve_target(message: &Message, kind: ChannelKind) -> Target {
    if let Some(userid) = message.userid_text() {
        return Target::User(userid);
    }
    if let Some(target) = personal_target(message, kind) {
        return Target::User(target);
    }
    match message.scope {
        Some(RouteScope::Admin | RouteScope::All) => Target::Default,
        _ => Target::Missing,
    }
}

/// `notification_parts`：图片与附件同时存在时拆成两条，说明文字只随图片发送一次。三个渠道都支持附件与原图，不需要降级。
fn parts(message: &Message) -> Vec<Message> {
    if filled(message.image.as_deref()).is_none() || filled(message.file_path.as_deref()).is_none()
    {
        return vec![message.clone()];
    }
    let picture = Message {
        file_path: None,
        file_name: None,
        voice_path: None,
        ..message.clone()
    };
    let file = Message {
        image: None,
        poster: None,
        native_image: false,
        voice_path: None,
        title: None,
        text: None,
        rich_content: None,
        rich_message: None,
        link: None,
        buttons: None,
        ..message.clone()
    };
    vec![picture, file]
}

/// 一个渠道实例。
#[derive(Debug, Clone)]
pub struct Channel {
    /// 类型。
    pub kind: ChannelKind,
    /// 配置与客户端。
    pub instance: Arc<NotifyInstance>,
}

/// 结构化正文按普通消息排版；没有结构化正文时为 `None`。
///
/// Python 用 Telegram 的 Rich Message 发送它。这里还没有实现 Rich Message，按它的语法排版只能当纯文本发出，用户会看到
/// `##` 与 `&#45;` 这样的原文，所以改用普通消息支持的粗体与分段。
fn telegram_structured(message: &Message) -> Option<Message> {
    let text = message
        .channel_text(TextFormat::Markdown)
        .filter(|text| !text.is_empty())?;
    let title = message.rich_content.as_ref()?["title"].as_str();
    Some(Message {
        title: filled(title).map(str::to_owned),
        text: Some(text),
        image: None,
        parse_mode: None,
        rich_content: None,
        rich_message: None,
        ..message.clone()
    })
}

/// 原消息编号，文本或整数。
pub(crate) fn original_id(value: &Value) -> Option<i64> {
    match value {
        Value::String(text) => py::py_int(text),
        other => other.as_i64(),
    }
}

impl Channel {
    /// 包装渠道实例；类型不受支持时为 `None`。
    #[must_use]
    pub fn new(instance: Arc<NotifyInstance>) -> Option<Self> {
        let kind = ChannelKind::from_type(instance.conf.kind.as_deref()?)?;
        Some(Self { kind, instance })
    }

    /// 实例名称。
    #[must_use]
    pub fn name(&self) -> &str {
        filled(self.instance.conf.name.as_deref()).unwrap_or(self.kind.module().1)
    }

    /// 稳定身份。
    #[must_use]
    pub fn id(&self) -> &str {
        &self.instance.conf.id
    }

    /// 本实例是否处理这条消息。
    #[must_use]
    pub fn accepts(&self, message: &Message) -> bool {
        accepts(message, self.kind, &self.instance.conf)
    }

    /// 发送一条已筛选的消息；返回是否确认送达。
    ///
    /// 企业微信与 `ClawBot` 的客户端自行记录失败原因，这里不当作错误（同 Python）；只有 Telegram 未确认时需要重试。
    pub(crate) async fn send(&self, message: &Message) -> bool {
        let userid = match resolve_target(message, self.kind) {
            Target::User(userid) => Some(userid),
            // 官方版的 Telegram 渠道可以没有默认会话；重试也没有地方可发，不算失败
            Target::Default if self.lacks_default(message) => {
                tracing::warn!("渠道 {} 没有默认会话，消息未发送", self.name());
                return true;
            }
            Target::Default => None,
            Target::Missing => {
                tracing::warn!("用户没有指定 {} 用户ID，消息无法发送", self.kind.module().1);
                return true;
            }
        };
        if let Some(cards) = &message.cards {
            return self.send_cards(message, cards, userid.as_deref()).await;
        }
        let mut confirmed = true;
        for part in parts(message) {
            confirmed &= self.send_part(&part, userid.as_deref()).await;
        }
        confirmed
    }

    /// Telegram 没有配置默认会话，消息也没有写明会话。
    fn lacks_default(&self, message: &Message) -> bool {
        matches!(&self.instance.client, NotifyClient::Telegram(client) if !client.has_default_chat())
            && filled(message.original_chat_id.as_deref()).is_none()
    }

    async fn send_part(&self, message: &Message, userid: Option<&str>) -> bool {
        let title = message.title.as_deref();
        let text = message.text.as_deref();
        let image = message.image.as_deref();
        let link = message.link.as_deref();
        let file = filled(message.file_path.as_deref());
        if filled(message.voice_path.as_deref()).is_some() && file.is_none() {
            tracing::warn!("渠道 {} 暂不支持发送语音，改发文字", self.name());
        }
        match &self.instance.client {
            NotifyClient::Telegram(client) => {
                let chat = message.original_chat_id.as_deref();
                let mode = message.parse_mode.as_deref();
                let result = if let Some(image) = filled(image).filter(|_| message.native_image) {
                    let buttons = message.buttons.as_ref();
                    let private = message.private_delivery;
                    client
                        .send_image(
                            image, title, text, userid, chat, mode, buttons, private, true,
                        )
                        .await
                } else if let Some(path) = file {
                    let name = message.file_name.as_deref();
                    let private = message.private_delivery;
                    client
                        .send_file(path, userid, title, text, name, chat, mode, None, private)
                        .await
                } else {
                    let structured = telegram_structured(message);
                    let message = structured.as_ref().unwrap_or(message);
                    let interactive =
                        message.buttons.as_ref().is_some_and(py::truthy) || message.force_reply;
                    let request = SendMsg {
                        title: message.title.clone(),
                        text: message.text.clone(),
                        image: message.image.clone(),
                        userid: userid.map(str::to_owned),
                        link: message.link.clone(),
                        buttons: message.buttons.clone(),
                        force_reply: message.force_reply,
                        original_message_id: original_id(&message.original_message_id)
                            .filter(|_| interactive),
                        original_chat_id: message.original_chat_id.clone(),
                        disable_web_page_preview: message.disable_web_page_preview,
                        parse_mode: message.parse_mode.clone(),
                        rich_message: message.rich_message.clone(),
                        private_delivery: message.private_delivery,
                        wait_for_rate_limit: true,
                    };
                    client.send_msg(&request).await
                };
                result.is_some_and(|result| result.get("success").is_some_and(py::truthy))
            }
            NotifyClient::Wechat(client) => {
                let result = if let Some(path) = file {
                    let name = message.file_name.as_deref();
                    client.send_file(path, name, title, text, userid).await
                } else {
                    let native = message.native_image && filled(image).is_some();
                    client
                        .send_msg(title, text, image, userid, link, native)
                        .await
                };
                self.note_unconfirmed(result == Some(true));
                true
            }
            NotifyClient::WechatClawBot(client) => {
                let sent = if let Some(path) = file {
                    let name = message.file_name.as_deref();
                    client.send_file(path, name, title, text, userid).await
                } else {
                    let title = Some(title.unwrap_or_default());
                    let native = message.native_image;
                    client
                        .send_msg(title, text, image, userid, link, native)
                        .await
                };
                self.note_unconfirmed(sent);
                true
            }
        }
    }

    /// 发送候选列表；各渠道的标题与链接取舍同 Python。
    async fn send_cards(&self, message: &Message, cards: &Cards, userid: Option<&str>) -> bool {
        let (title, link) = (message.title.as_deref(), message.link.as_deref());
        match (&self.instance.client, cards) {
            (NotifyClient::Telegram(client), cards) => {
                let buttons = message.buttons.as_ref();
                let original = original_id(&message.original_message_id);
                let chat = message.original_chat_id.as_deref();
                let mode = message.parse_mode.as_deref();
                let result = match cards {
                    Cards::Medias(medias) => {
                        client
                            .send_medias_msg(
                                medias, userid, title, link, buttons, original, chat, mode,
                            )
                            .await
                    }
                    Cards::Torrents(torrents) => {
                        client
                            .send_torrents_msg(
                                torrents, userid, title, link, buttons, original, chat, mode,
                            )
                            .await
                    }
                };
                result.is_some_and(|result| result.get("success").is_some_and(py::truthy))
            }
            (NotifyClient::Wechat(client), Cards::Medias(medias)) => {
                client
                    .send_msg(title, None, None, userid, link, false)
                    .await;
                let sent = client.send_medias_msg(medias, userid).await;
                self.note_unconfirmed(sent == Some(true));
                true
            }
            (NotifyClient::Wechat(client), Cards::Torrents(torrents)) => {
                let sent = client
                    .send_torrents_msg(torrents, userid, title, link)
                    .await;
                self.note_unconfirmed(sent == Some(true));
                true
            }
            (NotifyClient::WechatClawBot(client), cards) => {
                let sent = match cards {
                    Cards::Medias(medias) => client.send_medias_msg(medias, userid).await,
                    Cards::Torrents(torrents) => {
                        client
                            .send_torrents_msg(torrents, userid, title, link)
                            .await
                    }
                };
                self.note_unconfirmed(sent);
                true
            }
        }
    }

    fn note_unconfirmed(&self, confirmed: bool) {
        if !confirmed {
            tracing::warn!("{} 通知发送未确认：{}", self.kind.module().1, self.name());
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn string(value: &Value) -> Option<String> {
        value.as_str().map(str::to_owned)
    }

    /// 与 Python 有意不同的用例：Python 把消息发到渠道默认目标，这里不发送。
    ///
    /// 消息带了用户目标却没有本渠道的标识，说明它是给某个人的；企业微信应用把空目标当作全体成员，也没有默认会话；有类型却
    /// 没有路由范围的消息不会由服务产生（`typed_plain`），万一出现也不使用默认目标。
    const NOT_SENT: &[&str] = &[
        "telegram_typed_plain",
        "wechat_admin_default",
        "wechat_untyped_scoped",
        "wechat_typed_plain",
        "wechat_typed_targets_other",
        "wechatclawbot_typed_plain",
        "wechatclawbot_typed_targets_other",
    ];

    /// `contracts/message/units.json` 的渠道用例：是否处理、发给谁、拆成几条。
    #[test]
    fn channels_match_python() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/message/units.json"
        );
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let cases = doc["channels"].as_array().unwrap();
        assert_eq!(cases.len(), doc["meta"]["channels"]);
        let mut different = Vec::new();
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let kind = ChannelKind::from_type(case["type"].as_str().unwrap()).unwrap();
            let mut conf = case["conf"].as_object().unwrap().clone();
            conf.insert("name".into(), json!("实例"));
            let conf = NotificationConf::from_map(&conf, &mp_notify::runtime::NotifyEnv::default())
                .unwrap();
            let mut message = Message::from_map(case["message"].as_object().unwrap()).unwrap();
            message.scope = match case["message"]["scope"].as_str() {
                Some("admin") => Some(RouteScope::Admin),
                Some("user") => Some(RouteScope::User),
                Some("all") => Some(RouteScope::All),
                _ => None,
            };
            let accepted = accepts(&message, kind, &conf);
            let target = resolve_target(&message, kind);
            let mut calls = Vec::new();
            if accepted && target != Target::Missing {
                let userid = match &target {
                    Target::User(userid) => Some(userid.clone()),
                    _ => None,
                };
                for part in parts(&message) {
                    calls.push((
                        userid.clone(),
                        part.title,
                        part.text,
                        part.image,
                        part.link,
                        part.file_path,
                    ));
                }
            }
            let expected: Vec<_> = case["calls"]
                .as_array()
                .unwrap()
                .iter()
                .map(|call| {
                    let field = |name: &str| string(&call[name]);
                    // 发送文件时没有链接参数，图片以“文件”方法发送时也没有单独的图片参数。
                    (
                        field("userid"),
                        field("title"),
                        field("text"),
                        field("image"),
                        field("link"),
                        field("file_path"),
                    )
                })
                .collect();
            if NOT_SENT.contains(&name) {
                assert!(calls.is_empty() && !expected.is_empty(), "{name}");
                different.push(name);
                continue;
            }
            assert_eq!(accepted, case["accepted"].as_bool().unwrap(), "{name}");
            assert_eq!(calls, expected, "{name}");
        }
        assert_eq!(different.len(), NOT_SENT.len());
    }
}
