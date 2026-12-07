//! 事件类型（Python `app/schemas/types.py` 的 `EventType`、`ChainEventType`）。
//!
//! 成员名、取值与顺序与 Python 版一致，由 `contracts/events/events.json` 校验。

use std::fmt;

macro_rules! event_enum {
    (
        $(#[$meta:meta])*
        $name:ident, $class:literal {
            $($(#[$vmeta:meta])* $variant:ident = $value:literal $(=> $title:literal)?,)*
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name {
            $($(#[$vmeta])* $variant,)*
        }

        impl $name {
            /// 全部成员，顺序与 Python 枚举定义一致。
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];
            /// Python 枚举类名。
            pub const CLASS_NAME: &'static str = $class;

            /// 枚举值（Python `.value`），即持久化与插件 ABI 使用的字符串。
            #[must_use]
            pub const fn value(self) -> &'static str {
                match self {
                    $(Self::$variant => $value,)*
                }
            }

            /// 成员名（Python `.name`）。
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => stringify!($variant),)*
                }
            }

            /// 按枚举值查找（Python `EventType(value)`）。
            #[must_use]
            pub fn from_value(value: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|item| item.value() == value)
            }

            /// 中文名称（Python `EVENT_TYPE_NAMES`；链式事件没有登记名称）。
            #[must_use]
            pub const fn title(self) -> Option<&'static str> {
                match self {
                    $(Self::$variant => event_enum!(@title $($title)?),)*
                }
            }
        }

        impl fmt::Display for $name {
            /// 与 Python `str(EventType.X)` 相同：`EventType.X`。
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}.{}", Self::CLASS_NAME, self.name())
            }
        }
    };
    (@title $title:literal) => { Some($title) };
    (@title) => { None };
}

event_enum! {
    /// 异步广播事件。
    EventType, "EventType" {
        /// 插件需要重载
        PluginReload = "plugin.reload" => "插件重载",
        /// 触发插件动作
        PluginAction = "plugin.action" => "触发插件动作",
        /// 插件触发事件
        PluginTriggered = "plugin.triggered" => "触发插件事件",
        /// 执行命令
        CommandExcute = "command.excute" => "执行命令",
        /// 站点已删除
        SiteDeleted = "site.deleted" => "站点已删除",
        /// 站点已更新
        SiteUpdated = "site.updated" => "站点已更新",
        /// 站点已刷新
        SiteRefreshed = "site.refreshed" => "站点已刷新",
        /// 媒体文件整理完成
        TransferComplete = "transfer.complete" => "整理完成",
        /// 媒体文件整理失败
        TransferFailed = "transfer.failed" => "整理失败",
        /// 字幕整理完成
        SubtitleTransferComplete = "transfer.subtitle.complete" => "字幕整理完成",
        /// 字幕整理失败
        SubtitleTransferFailed = "transfer.subtitle.failed" => "字幕整理失败",
        /// 音频文件整理完成
        AudioTransferComplete = "transfer.audio.complete" => "音频整理完成",
        /// 音频文件整理失败
        AudioTransferFailed = "transfer.audio.failed" => "音频整理失败",
        /// 下载已添加
        DownloadAdded = "download.added" => "添加下载",
        /// 删除历史记录
        HistoryDeleted = "history.deleted" => "删除历史记录",
        /// 删除下载源文件
        DownloadFileDeleted = "downloadfile.deleted" => "删除下载源文件",
        /// 删除下载任务
        DownloadDeleted = "download.deleted" => "删除下载任务",
        /// 收到用户外来消息
        UserMessage = "user.message" => "收到用户消息",
        /// 收到 Webhook 消息
        WebhookMessage = "webhook.message" => "收到Webhook消息",
        /// 发送消息通知
        NoticeMessage = "notice.message" => "发送消息通知",
        /// 订阅已添加
        SubscribeAdded = "subscribe.added" => "添加订阅",
        /// 订阅已调整
        SubscribeModified = "subscribe.modified" => "订阅已调整",
        /// 订阅已删除
        SubscribeDeleted = "subscribe.deleted" => "订阅已删除",
        /// 订阅已完成
        SubscribeComplete = "subscribe.complete" => "订阅已完成",
        /// 系统错误
        SystemError = "system.error" => "系统错误",
        /// 刮削元数据
        MetadataScrape = "metadata.scrape" => "刮削元数据",
        /// 模块需要重载
        ModuleReload = "module.reload" => "模块重载",
        /// 配置项更新
        ConfigChanged = "config.updated" => "配置项更新",
        /// 消息交互动作
        MessageAction = "message.action" => "消息交互动作",
    }
}

event_enum! {
    /// 同步链式事件。
    ChainEventType, "ChainEventType" {
        /// 插件数据重置前
        PluginDataReset = "plugin.data.reset",
        /// 名称识别
        NameRecognize = "name.recognize",
        /// 媒体识别
        MediaRecognize = "media.recognize",
        /// 认证验证
        AuthVerification = "auth.verification",
        /// 认证拦截
        AuthIntercept = "auth.intercept",
        /// 命令注册
        CommandRegister = "command.register",
        /// 整理重命名
        TransferRename = "transfer.rename",
        /// 整理重命名上下文构建
        TransferRenameBuild = "transfer.rename.build",
        /// 整理拦截
        TransferIntercept = "transfer.intercept",
        /// 整理覆盖检查
        TransferOverwriteCheck = "transfer.overwrite.check",
        /// 资源选择
        ResourceSelection = "resource.selection",
        /// 资源下载
        ResourceDownload = "resource.download",
        /// 资源提交下载器前
        ResourceSubmit = "resource.submit",
        /// 媒体识别转换
        MediaRecognizeConvert = "media.recognize.convert",
        /// 存储操作选择
        StorageOperSelection = "storage.operation",
        /// 订阅总集数刷新
        SubscribeEpisodesRefresh = "subscribe.episodes.refresh",
        /// 订阅完成检查
        SubscribeCompletionCheck = "subscribe.completion.check",
    }
}

/// 事件种类：广播、链式，或宿主枚举之外的扩展字符串（旧 SDK 的动态事件）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EventKind {
    /// 广播事件，进入优先级队列由后台消费者分发。
    Broadcast(EventType),
    /// 链式事件，在调用方按优先级串行执行并返回处理后的事件。
    Chain(ChainEventType),
    /// 未登记的扩展事件（Python `normalize_event_type` 保留原字符串）。
    Custom(String),
}

impl EventKind {
    /// 把字符串恢复为已知枚举，未知值保持原样（Python `normalize_event_type`）；广播优先。
    #[must_use]
    pub fn normalize(value: &str) -> Self {
        if let Some(t) = EventType::from_value(value) {
            Self::Broadcast(t)
        } else if let Some(t) = ChainEventType::from_value(value) {
            Self::Chain(t)
        } else {
            Self::Custom(value.to_owned())
        }
    }

    /// 枚举值或扩展字符串（Python `getattr(event_type, "value", event_type)`）。
    #[must_use]
    pub fn value(&self) -> &str {
        match self {
            Self::Broadcast(t) => t.value(),
            Self::Chain(t) => t.value(),
            Self::Custom(s) => s,
        }
    }

    /// `Broadcast Event` 或 `Chain Event`（Python `Event.get_event_kind`，扩展字符串归为链式）。
    #[must_use]
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Broadcast(_) => "Broadcast Event",
            _ => "Chain Event",
        }
    }
}

impl From<EventType> for EventKind {
    fn from(value: EventType) -> Self {
        Self::Broadcast(value)
    }
}

impl From<ChainEventType> for EventKind {
    fn from(value: ChainEventType) -> Self {
        Self::Chain(value)
    }
}

impl fmt::Display for EventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Broadcast(t) => t.fmt(f),
            Self::Chain(t) => t.fmt(f),
            Self::Custom(s) => f.write_str(s),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_round_trip() {
        for t in EventType::ALL {
            assert_eq!(EventType::from_value(t.value()), Some(*t));
        }
        assert_eq!(
            EventKind::normalize("transfer.rename"),
            EventKind::Chain(ChainEventType::TransferRename)
        );
        assert_eq!(EventKind::normalize("x.y"), EventKind::Custom("x.y".into()));
        assert_eq!(EventType::SystemError.to_string(), "EventType.SystemError");
    }
}
