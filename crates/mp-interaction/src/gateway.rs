//! 交互使用的消息能力（Python `MessageGateway` 与处理状态）。

use std::time::Duration;

use mp_message::system::{Level, SystemMessage};
use mp_message::typing::Typing;
use mp_message::{Message, MessageService, RenderContext};
use mp_runtime::event::BoxFuture;

use crate::context::{ChatChannel, Context};

/// [`Gateway::flush`] 等待渠道的上限。
const FLUSH_TIMEOUT: Duration = Duration::from_secs(10);

/// 发送、更新与记录消息。
pub trait Gateway: Send + Sync {
    /// 发送一条消息；失败只记日志。
    fn post(&self, message: Message) -> BoxFuture<'_, ()>;

    /// 等已发送的消息交给渠道，最多等几秒。
    fn flush(&self) -> BoxFuture<'_, ()>;

    /// 更新 [`Message::original_message_id`] 指向的消息；没有更新成功时返回 `false`，由调用方改发新消息。
    fn edit<'a>(&'a self, context: &'a Context, message: &'a Message) -> BoxFuture<'a, bool>;

    /// 记录用户发来的文本。
    fn record<'a>(&'a self, context: &'a Context, text: &'a str) -> BoxFuture<'a, ()>;

    /// 网页上的系统错误提示。
    fn alert(&self, title: &str, message: &str);

    /// 开始显示“正在处理”；丢弃返回值即结束，渠道不支持时为 `None`。
    fn processing(&self, context: &Context) -> Option<Typing>;
}

impl Gateway for MessageService {
    fn post(&self, message: Message) -> BoxFuture<'_, ()> {
        Box::pin(self.post_message(message, RenderContext::default()))
    }

    fn flush(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if !self.settle(FLUSH_TIMEOUT).await {
                tracing::warn!("消息未在 {FLUSH_TIMEOUT:?} 内全部发出");
            }
        })
    }

    fn edit<'a>(&'a self, context: &'a Context, message: &'a Message) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            match context.channel.and_then(ChatChannel::kind) {
                Some(kind) => self.edit_message(kind, message).await,
                None => false,
            }
        })
    }

    fn record<'a>(&'a self, context: &'a Context, text: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // 历史记录以用户名为用户标识，没有用户名时用渠道标识（同 Python）。
            let userid = context
                .username
                .clone()
                .filter(|name| !name.is_empty())
                .map_or_else(|| context.userid.clone(), Into::into);
            let message = Message {
                userid,
                title: None,
                text: Some(text.to_owned()),
                ..context.message("")
            };
            if let Err(error) = self.record_incoming(&message).await {
                tracing::error!("保存用户消息失败：{error}");
            }
        })
    }

    fn alert(&self, title: &str, message: &str) {
        self.system()
            .put(SystemMessage::system(title, message, Level::Error));
    }

    fn processing(&self, context: &Context) -> Option<Typing> {
        self.start_typing(
            context.channel?.kind()?,
            context.source.as_deref()?,
            context.chat_id.as_deref(),
            Some(&context.user_text()),
        )
    }
}

/// `update_or_post_message`：有原消息时先更新，更新失败再发送；发送时保留原会话，群聊里的回复不会改到私聊。
pub(crate) async fn update_or_post(gateway: &dyn Gateway, context: &Context, message: Message) {
    let message = context.in_place(message);
    let editable = context.channel.is_some_and(ChatChannel::editing)
        && mp_notify::py::truthy(&message.original_message_id)
        && message
            .original_chat_id
            .as_deref()
            .is_some_and(|chat| !chat.is_empty());
    if editable && gateway.edit(context, &message).await {
        return;
    }
    gateway.post(message).await;
}
