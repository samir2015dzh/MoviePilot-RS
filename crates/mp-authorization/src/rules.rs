//! 渠道、能力与操作清单（Python `app/domain/authorization.py`）。

/// 新成员默认拥有的能力。
pub const DEFAULT_SCOPES: [&str; 3] = ["search", "subscribe", "download"];
/// 全部能力；管理员拥有全部能力，定时任务须单独授予普通成员。
pub const SCOPES: [&str; 4] = ["search", "subscribe", "download", "schedule"];
/// 审批可以设置的状态；刚申请的成员为 `pending`。
pub const REVIEW_STATUSES: [&str; 3] = ["approved", "rejected", "disabled"];
/// 成员角色。
pub const ROLES: [&str; 2] = ["member", "admin"];

/// 支持授权的渠道：配置类型、渠道名称与用户设置里的绑定键。
pub const CHANNELS: [(&str, &str, &str); 3] = [
    ("telegram", "Telegram", "telegram_userid"),
    ("wechat", "微信", "wechat_userid"),
    ("wechatclawbot", "微信ClawBot", "wechatclawbot_userid"),
];

/// 配置类型对应的渠道名称；不支持授权的类型为 `None`。
#[must_use]
pub fn channel_name(kind: Option<&str>) -> Option<&'static str> {
    let kind = kind?;
    CHANNELS
        .iter()
        .find(|channel| channel.0 == kind)
        .map(|channel| channel.1)
}

/// 渠道在用户设置里的绑定键。
pub(crate) fn binding_key(channel: &str) -> Option<&'static str> {
    CHANNELS
        .iter()
        .find(|known| known.1 == channel)
        .map(|known| known.2)
}

/// 普通成员执行该操作需要的能力；清单以外的操作只有管理员能执行。
#[must_use]
pub fn operation_scope(operation_id: &str) -> Option<&'static str> {
    Some(match operation_id {
        "media.recognize" | "search.torrents" => "search",
        "download.add"
        | "download.history.list"
        | "download.tasks.active"
        | "download.clients"
        | "download.paths" => "download",
        "subscription.add"
        | "subscription.update"
        | "subscription.search"
        | "subscription.list"
        | "subscription.get"
        | "subscription.find"
        | "subscription.history"
        | "subscription.delete"
        | "subscription.delete_by_media"
        | "subscription.status.update"
        | "subscription.reset"
        | "subscription.files"
        | "subscription.execution.list"
        | "subscription.execution.get"
        | "subscription.execution.cancel" => "subscribe",
        _ => return None,
    })
}

/// 任一已授权成员都能执行的公共资料查询。
#[must_use]
pub fn is_public_operation(operation_id: &str) -> bool {
    matches!(
        operation_id,
        "media.search"
            | "media.person.search"
            | "media.person.credits"
            | "media.episode_schedule"
            | "media.detail"
            | "media.episode_groups"
            | "media.episode_group.seasons"
            | "media.seasons"
            | "plugin.statistics"
    )
}
