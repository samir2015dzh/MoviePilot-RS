//! 消息的授权与分发（Python `app/chain/message.py`、`app/application/messaging/interaction/router.py`）。

use std::sync::{Arc, LazyLock};

use mp_authorization::{AuthorizationError, Principal};
use mp_message::Message;
use mp_message::receive::IncomingHandler;
use mp_notify::incoming::IncomingMessage;
use mp_notify::py;
use mp_runtime::event::{BoxFuture, EventBus, EventType};
use regex::Regex;
use serde_json::{Value, json};

use crate::access::{Access, Outcome};
use crate::commands::Commands;
use crate::context::{ChatChannel, Context};
use crate::gateway::Gateway;
use crate::media::{MediaInteraction, Member, parse_callback};
use crate::site;
use crate::view::button;

const NEED_ADMIN: &str = "此命令需要管理员授权。";
const NEED_APPROVAL: &str = "此操作需要管理员授权";
const BIND_WORD: &str = "绑定账号";
const BIND_HELP: &str =
    "请登录 MoviePilot，打开个人信息 → 账号绑定 → 生成关联码，在此私聊发送“绑定账号 关联码”。";
const BIND_PRIVATE: &str =
    "关联码只能在与机器人的私聊里使用。刚才的内容其他人可以看到，请重新生成关联码后在私聊发送。";
const BIND_WEB: &str = "关联码请发给通知渠道里的机器人，网页不需要绑定。";

/// 插件的文字输入；内置插件都不接管输入（见 `mp-plugin`），正式服务不提供。
pub trait PluginInput: Send + Sync {
    /// 交给正在等待输入的插件；没有插件接收时返回 `false`。
    fn handle<'a>(&'a self, incoming: &'a Incoming) -> BoxFuture<'a, bool>;
}

/// 已确认来源的一条用户消息。
#[derive(Debug, Clone, PartialEq)]
pub struct Incoming {
    /// 渠道、来源与用户。
    pub context: Context,
    /// 文本。
    pub text: String,
    /// 按钮回调数据。
    pub callback: Option<String>,
    /// 被回复的消息。
    pub reply_to: Value,
    /// 带有图片、语音或文件。
    pub attachments: bool,
    /// 网页用户的能力；管理员为 `None`。渠道消息不使用，由成员授权决定。
    pub web: Option<Member>,
}

/// 消息链的组成部分。
pub struct ChainParts {
    /// 消息出口。
    pub gateway: Arc<dyn Gateway>,
    /// 渠道授权。
    pub access: Arc<dyn Access>,
    /// 命令。
    pub commands: Arc<Commands>,
    /// 媒体交互。
    pub media: MediaInteraction,
    /// 事件总线。
    pub bus: EventBus,
    /// 插件输入；没有插件系统时为 `None`。
    pub plugins: Option<Arc<dyn PluginInput>>,
}

/// 消息链。
pub struct MessageChain {
    parts: ChainParts,
}

impl std::fmt::Debug for MessageChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageChain").finish_non_exhaustive()
    }
}

/// 去掉包在外面的空白、引号与冒号。
fn unquoted(text: &str) -> &str {
    text.trim_matches(|c: char| {
        py::is_py_space(c) || "“”\"'‘’「」『』《》【】[]()（）<>`:：,，.。;；".contains(c)
    })
}

/// 用户想用关联码：`Some(code)` 为关联码，没有可用的关联码时为 `Some("")`。
///
/// 判断比 Python 宽：带引号、全角空格、没有空格，或只发来关联码本身，都不能当作普通消息记录下来。
fn binding(text: &str) -> Option<&str> {
    static CODE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{24}$").expect("固定的正则表达式"));
    let text = unquoted(text);
    if let Some(rest) = text.strip_prefix(BIND_WORD) {
        return Some(unquoted(rest));
    }
    if text.contains(BIND_WORD) {
        return Some("");
    }
    let bare = CODE.is_match(text)
        && text.bytes().any(|b| b.is_ascii_uppercase())
        && text.bytes().any(|b| b.is_ascii_lowercase())
        && text.bytes().any(|b| b.is_ascii_digit());
    bare.then_some("")
}

/// 首个字符是标点或符号的文本交给插件（`_is_special_plugin_text`）。
fn is_plugin_text(text: &str) -> bool {
    static SPECIAL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\p{P}\p{S}]").expect("固定的正则表达式"));
    let text = text.trim_start_matches(py::is_py_space);
    !text.starts_with('/') && SPECIAL.is_match(text)
}

/// 授权失败的说明；数据库错误不对外显示。
fn denial(error: &AuthorizationError) -> String {
    if let AuthorizationError::Db(error) = error {
        tracing::error!("读取渠道授权失败：{error}");
        crate::FAILED.to_owned()
    } else {
        error.to_string()
    }
}

fn media_member(principal: &Principal) -> Member {
    Member {
        name: principal.user.name.clone(),
        permissions: principal.user.permissions.clone().unwrap_or_default(),
    }
}

impl MessageChain {
    /// 创建。
    #[must_use]
    pub fn new(parts: ChainParts) -> Self {
        Self { parts }
    }

    async fn say(&self, context: &Context, title: impl Into<String>) {
        self.parts.gateway.post(context.reply(title)).await;
    }

    /// 处理一条消息；失败时记日志并告诉用户。
    pub async fn receive(&self, mut incoming: Incoming) {
        let attached = incoming.attachments || incoming.callback.is_some();
        let web = incoming.context.channel == Some(ChatChannel::Web);
        if incoming.callback.is_none()
            && let Some(code) = binding(&incoming.text)
        {
            self.bind(&incoming.context, code).await;
            return;
        }
        let special = !web && !attached && is_plugin_text(&incoming.text);
        if !web {
            match self.authorize(&incoming, special).await {
                Ok(true) => {}
                Ok(false) => return,
                Err(error) => {
                    self.say(&incoming.context, denial(&error)).await;
                    return;
                }
            }
        }
        if incoming.callback.is_none()
            && let Some(data) = incoming.text.strip_prefix("CALLBACK:")
        {
            incoming.callback = Some(py::strip(data).to_owned()).filter(|data| !data.is_empty());
        }
        if incoming.text.is_empty() && incoming.callback.is_none() && !incoming.attachments {
            return;
        }
        if special {
            if !self.plugin_input(&incoming).await {
                self.publish_text(&incoming);
            }
            return;
        }
        let result = if web {
            self.dispatch(&incoming, incoming.web.as_ref()).await
        } else {
            match self.parts.access.is_admin(&incoming.context).await {
                Ok(true) => self.dispatch(&incoming, None).await,
                Ok(false) => self.member(&incoming).await,
                Err(error) => {
                    self.say(&incoming.context, denial(&error)).await;
                    return;
                }
            }
        };
        if let Err(error) = result {
            tracing::error!("处理用户消息出错：{error}");
            self.say(&incoming.context, crate::FAILED).await;
        }
    }

    /// 关联码只从私聊接收；内容不写入历史、日志与事件。
    async fn bind(&self, context: &Context, code: &str) {
        let title = if context.channel == Some(ChatChannel::Web) {
            BIND_WEB
        } else if code.is_empty() {
            BIND_HELP
        } else if !context.is_private() {
            BIND_PRIVATE
        } else {
            match self.parts.access.bind(context, code).await {
                Ok(member) if member.status == "approved" => "账号已关联。请重新发送要执行的操作。",
                Ok(_) => "账号已关联。渠道权限仍需管理员批准。",
                Err(error) => return self.say(context, denial(&error)).await,
            }
        };
        self.parts.gateway.post(context.private_reply(title)).await;
    }

    /// 渠道成员的申请与准入（`_handle_channel_authorization`）；返回是否继续处理。
    async fn authorize(&self, incoming: &Incoming, special: bool) -> Outcome<bool> {
        let context = &incoming.context;
        let access = &self.parts.access;
        let callback = incoming.callback.as_deref();
        let value = py::strip(callback.unwrap_or(&incoming.text));
        let prefixed = value.strip_prefix("CALLBACK:");
        let value = prefixed.map_or(value, py::strip);
        let member = access.find(context).await?;
        let waiting = member
            .as_ref()
            .is_none_or(|member| member.status == "pending");
        if waiting && special {
            return Ok(true);
        }
        if value == "authorization:bind" {
            let message = context.private_reply(BIND_HELP);
            self.parts.gateway.post(message).await;
            return Ok(false);
        }
        if matches!(
            value.to_lowercase().as_str(),
            "申请使用" | "/申请使用" | "/apply" | "authorization:apply"
        ) {
            let first = member.is_none();
            let member = access.request(context).await?;
            let title = match member.status.as_str() {
                "approved" => "你已获得授权，请重新发送要执行的操作。",
                "pending" => "申请已提交，请等待管理员审批。",
                "disabled" => "当前授权已停用，请联系管理员。",
                _ => "申请未通过，请联系管理员。",
            };
            self.say(context, title).await;
            if first && member.status == "pending" {
                self.parts.gateway.post(application_notice(context)).await;
            }
            return Ok(false);
        }
        let Some(member) = member.filter(|member| member.status == "approved") else {
            let buttons = json!([[
                button("申请使用", "authorization:apply"),
                button("绑定已有账号", "authorization:bind"),
            ]]);
            let message = Message {
                text: Some("点击申请使用，或发送“申请使用”。批准后重新发送要执行的操作。".into()),
                buttons: Some(buttons),
                ..context.reply(NEED_APPROVAL)
            };
            self.parts.gateway.post(message).await;
            return Ok(false);
        };
        let principal = access.principal(&member).await?;
        let command = value.starts_with('/');
        let managed = (callback.is_some() || prefixed.is_some()) && parse_callback(value).is_none();
        if (command || managed) && !principal.user.is_superuser {
            self.say(context, NEED_ADMIN).await;
            return Ok(false);
        }
        Ok(true)
    }

    /// 普通成员只能使用媒体搜索、订阅与下载（`_handle_channel_member_message`）。
    async fn member(&self, incoming: &Incoming) -> Result<(), String> {
        let context = &incoming.context;
        let callback = incoming.callback.as_deref().map(parse_callback);
        if matches!(callback, Some(None)) {
            self.say(context, NEED_ADMIN).await;
            return Ok(());
        }
        let principal = match self.approved(context).await {
            Ok(principal) => principal,
            Err(error) => {
                self.say(context, denial(&error)).await;
                return Ok(());
            }
        };
        let Some(principal) = principal else {
            if callback.is_none() {
                self.say(context, NEED_APPROVAL).await;
            }
            return Ok(());
        };
        let member = media_member(&principal);
        if let Some(Some(callback)) = callback {
            if Self::accepts_callbacks(context) {
                let _typing = self.parts.gateway.processing(context);
                self.parts
                    .media
                    .callback(context, &callback, Some(&member))
                    .await?;
            }
            return Ok(());
        }
        let text = incoming.text.as_str();
        if text.is_empty() {
            return Ok(());
        }
        if site::redacted(text, false).is_some() {
            self.say(context, NEED_ADMIN).await;
            return Ok(());
        }
        let _typing = self.parts.gateway.processing(context);
        let handled = self.parts.media.text(context, text, Some(&member)).await?;
        if !handled {
            let title = "未识别到可处理的内容，请发送要搜索或订阅的媒体名称。";
            self.say(context, title).await;
        }
        Ok(())
    }

    /// 已批准成员的当前主体；没有登记或等待审批时为 `None`。
    async fn approved(&self, context: &Context) -> Outcome<Option<Principal>> {
        let member = self.parts.access.find(context).await?;
        match member.filter(|member| member.status != "pending") {
            Some(member) => Ok(Some(self.parts.access.principal(&member).await?)),
            None => Ok(None),
        }
    }

    fn accepts_callbacks(context: &Context) -> bool {
        let accepted = context.buttons();
        if !accepted {
            let channel = context.channel.map_or("None", ChatChannel::value);
            tracing::warn!("渠道 {channel} 不支持回调，但收到了回调消息");
        }
        accepted
    }

    /// 管理员与网页用户的消息；`limited` 为网页普通用户的能力。
    async fn dispatch(&self, incoming: &Incoming, limited: Option<&Member>) -> Result<(), String> {
        let context = &incoming.context;
        let text = incoming.text.as_str();
        if limited.is_none() && self.plugin_input(incoming).await {
            return Ok(());
        }
        if text.is_empty() && incoming.callback.is_none() {
            tracing::debug!("忽略未被插件接收的纯附件消息");
            return Ok(());
        }
        if let Some(callback) = &incoming.callback {
            if Self::accepts_callbacks(context) {
                let _typing = self.parts.gateway.processing(context);
                return self.callback(context, callback).await;
            }
            return Ok(());
        }
        let commands = &self.parts.commands;
        let login = commands.sites().awaiting(context).await == Some("cookie");
        let open = commands.sites().store().current(context).is_some();
        let hidden = site::redacted(text, open).or_else(|| login.then(site::masked_input));
        let recorded = hidden.as_deref().unwrap_or(text);
        self.parts.gateway.record(context, recorded).await;
        let typing = self.parts.gateway.processing(context);
        if text.starts_with('/') {
            if limited.is_some() {
                self.say(context, "只有管理员才有权限执行此命令").await;
            } else {
                commands.publish(context, text, typing);
            }
            return Ok(());
        }
        if limited.is_none() && self.active_list(context, text).await? {
            return Ok(());
        }
        if hidden.is_some() {
            // 没有站点会话时，账号密码不能当作片名搜索，也不能随事件发出。
            self.say(context, "站点交互已失效，请重新发送 /sites").await;
            return Ok(());
        }
        if !self.parts.media.text(context, text, limited).await? {
            self.publish_text(incoming);
        }
        Ok(())
    }

    /// 用户最近打开的是站点或订阅列表时，由它处理文本；最近的是媒体会话时返回 `false`。
    async fn active_list(&self, context: &Context, text: &str) -> Result<bool, String> {
        let (sites, subscribes) = (
            self.parts.commands.sites(),
            self.parts.commands.subscribes(),
        );
        let created = [
            sites.store().current(context).map(|s| s.created_at),
            subscribes.store().current(context).map(|s| s.created_at),
            self.parts
                .media
                .store()
                .current(context)
                .map(|s| s.created_at),
        ];
        // 时间相同时取先登记的，同 Python。
        let mut latest = None;
        for (index, created) in created.into_iter().enumerate() {
            if let Some(created) = created
                && latest.is_none_or(|(_, latest)| created > latest)
            {
                latest = Some((index, created));
            }
        }
        match latest {
            Some((0, _)) => sites.text(context, text).await,
            Some((1, _)) => subscribes.text(context, text).await,
            _ => Ok(false),
        }
    }

    /// 管理员的按钮回调（`_handle_callback`）。
    async fn callback(&self, context: &Context, data: &str) -> Result<(), String> {
        tracing::info!("处理按钮回调");
        let commands = &self.parts.commands;
        let handled = if commands.transfer().callback(context, data).await? {
            true
        } else if commands.sites().matches(data) {
            commands.sites().callback(context, data).await?
        } else if commands.subscribes().matches(data) {
            commands.subscribes().callback(context, data).await?
        } else if let Some(callback) = parse_callback(data) {
            self.parts.media.callback(context, &callback, None).await?
        } else {
            self.plugin_callback(context, data).await
        };
        if !handled {
            tracing::error!("回调数据格式错误");
            self.say(context, "回调数据格式错误，请检查！").await;
        }
        Ok(())
    }

    /// 插件按钮：发布 `MessageAction` 事件；没有插件系统时告诉用户。
    async fn plugin_callback(&self, context: &Context, data: &str) -> bool {
        let Some((plugin, text)) = data
            .strip_prefix("[PLUGIN]")
            .and_then(|data| data.split_once('|'))
        else {
            return false;
        };
        if self.parts.plugins.is_none() {
            self.say(context, "暂不支持插件操作").await;
            return true;
        }
        let data = json!({
            "plugin_id": plugin,
            "text": text,
            "userid": context.userid,
            "channel": context.channel.map(ChatChannel::value),
            "source": context.source,
            "original_message_id": context.message_id,
            "original_chat_id": context.chat_id,
        });
        self.parts
            .bus
            .post(EventType::MessageAction, Some(data), None);
        true
    }

    async fn plugin_input(&self, incoming: &Incoming) -> bool {
        match &self.parts.plugins {
            Some(plugins) if incoming.callback.is_none() => plugins.handle(incoming).await,
            _ => false,
        }
    }

    /// 没有识别出操作的文本交给插件（`UserMessage` 事件）。
    fn publish_text(&self, incoming: &Incoming) {
        let context = &incoming.context;
        let data = json!({
            "text": incoming.text,
            "userid": context.userid,
            "channel": context.channel.map(ChatChannel::value),
            "source": context.source,
            "chat_id": context.chat_id,
            "reply_to_message_id": incoming.reply_to,
        });
        self.parts
            .bus
            .post(EventType::UserMessage, Some(data), None);
    }
}

/// 通知管理员有新的申请。
fn application_notice(context: &Context) -> Message {
    Message {
        mtype: Some("手动处理".into()),
        title: Some("有新的渠道授权申请".into()),
        text: Some(format!(
            "{} · {}\n请打开用户管理右下角的渠道授权处理。",
            context.username.as_deref().unwrap_or_default(),
            context.source.as_deref().unwrap_or_default()
        )),
        save_history: false,
        ..Message::default()
    }
}

/// 渠道消息转换为 [`Incoming`]（`MessageChain.process`）；缺少渠道、用户或内容时为 `None`。
fn incoming(message: IncomingMessage) -> Option<Incoming> {
    let channel = message.channel?.into();
    let userid = message
        .userid
        .filter(|userid| !userid.is_null() && userid != "")?;
    let username = message
        .username
        .filter(|name| !name.is_null() && name != "")
        .map_or_else(|| py::py_str(&userid), |name| py::py_str(&name));
    let text = py::strip(message.text.as_deref().unwrap_or_default()).to_owned();
    let callback = message
        .callback_data
        .map(|data| py::strip(&data).to_owned())
        .filter(|data| !data.is_empty());
    let attachments = message.images.is_some_and(|images| !images.is_empty())
        || message.audio_refs.is_some_and(|refs| !refs.is_empty())
        || message.files.is_some_and(|files| !files.is_empty());
    if text.is_empty() && callback.is_none() && !attachments {
        return None;
    }
    Some(Incoming {
        context: Context {
            channel: Some(channel),
            source: message.source,
            userid,
            username: Some(username),
            message_id: message.message_id.unwrap_or_default(),
            chat_id: message.chat_id,
        },
        text,
        callback,
        reply_to: message.reply_to_message_id.unwrap_or_default(),
        attachments,
        web: None,
    })
}

impl IncomingHandler for MessageChain {
    fn handle(&self, message: IncomingMessage) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(incoming) = incoming(message) {
                self.receive(incoming).await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_codes_are_recognized_in_any_wrapping() {
        let code = "Ab3dEf6hIj9kLm2nOp5qRs8t";
        for text in [
            format!("绑定账号 {code}"),
            format!("“绑定账号 {code}”"),
            format!("绑定账号\u{a0}{code}"),
            format!("绑定账号：{code}"),
            format!("「绑定账号{code}」"),
        ] {
            assert_eq!(binding(&text), Some(code), "{text}");
        }
        for text in [
            "绑定账号".to_owned(),
            code.to_owned(),
            format!("我要绑定账号 {code}"),
        ] {
            assert_eq!(binding(&text), Some(""), "{text}");
        }
        for text in [
            "The.Matrix.1999.1080p",
            "abcdefghijklmnopqrstuvwx",
            "申请使用",
        ] {
            assert_eq!(binding(text), None, "{text}");
        }
    }

    #[test]
    fn plugin_text_starts_with_punctuation_or_symbol() {
        for text in ["#abc", " ！验证码", "￥1", "《电影》", "=1"] {
            assert!(is_plugin_text(text), "{text}");
        }
        for text in ["", "/sites", "电影", "a#", "1"] {
            assert!(!is_plugin_text(text), "{text}");
        }
    }
}
