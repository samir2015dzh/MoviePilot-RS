//! 渠道成员授权（Python `get_channel_authorization()`），每次都按当前状态判断。

use mp_authorization::{AuthorizationError, ChannelAuthorization, Member, Principal};
use mp_runtime::event::BoxFuture;

use crate::context::Context;

/// 授权判断的结果。
pub type Outcome<T> = Result<T, AuthorizationError>;

/// 渠道成员授权；渠道、来源与发送者都取自 [`Context`]。
pub trait Access: Send + Sync {
    /// 发送者的登记；没有登记时为 `None`。
    fn find<'a>(&'a self, sender: &'a Context) -> BoxFuture<'a, Outcome<Option<Member>>>;
    /// 登记申请。
    fn request<'a>(&'a self, sender: &'a Context) -> BoxFuture<'a, Outcome<Member>>;
    /// 用关联码关联网页账号。
    fn bind<'a>(&'a self, sender: &'a Context, code: &'a str) -> BoxFuture<'a, Outcome<Member>>;
    /// 成员当前的主体。
    fn principal<'a>(&'a self, member: &'a Member) -> BoxFuture<'a, Outcome<Principal>>;
    /// 发送者当前是否管理员。
    fn is_admin<'a>(&'a self, sender: &'a Context) -> BoxFuture<'a, Outcome<bool>>;
}

/// 渠道与来源；没有渠道时为空文本，不会匹配任何实例。
fn origin(sender: &Context) -> (&'static str, &str) {
    let channel = sender
        .channel
        .map_or("", crate::context::ChatChannel::value);
    (channel, sender.source.as_deref().unwrap_or_default())
}

impl Access for ChannelAuthorization {
    fn find<'a>(&'a self, sender: &'a Context) -> BoxFuture<'a, Outcome<Option<Member>>> {
        Box::pin(async move {
            let (channel, source) = origin(sender);
            self.find(channel, source, &sender.user_text()).await
        })
    }

    fn request<'a>(&'a self, sender: &'a Context) -> BoxFuture<'a, Outcome<Member>> {
        Box::pin(async move {
            let (channel, source) = origin(sender);
            let name = sender.username.as_deref().unwrap_or_default();
            self.request(channel, source, &sender.user_text(), name)
                .await
        })
    }

    fn bind<'a>(&'a self, sender: &'a Context, code: &'a str) -> BoxFuture<'a, Outcome<Member>> {
        Box::pin(async move {
            let (channel, source) = origin(sender);
            let name = sender.username.as_deref().unwrap_or_default();
            self.bind(channel, source, &sender.user_text(), name, code)
                .await
        })
    }

    fn principal<'a>(&'a self, member: &'a Member) -> BoxFuture<'a, Outcome<Principal>> {
        Box::pin(self.principal(&member.id, None))
    }

    fn is_admin<'a>(&'a self, sender: &'a Context) -> BoxFuture<'a, Outcome<bool>> {
        Box::pin(async move {
            let (channel, source) = origin(sender);
            Ok(self.is_admin(channel, source, &sender.user_text()).await?)
        })
    }
}
