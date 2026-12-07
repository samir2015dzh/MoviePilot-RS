//! 事件契约清单（Python `app/runtime/event/contracts.py`）。
//!
//! 每个事件的载荷模型名、分发模式、可见性、交付保证、错误传播、排序、快照模式与脱敏字段。
//! Python 版的载荷模型是 pydantic 类；这里只登记模型名，校验逻辑由后续工单通过
//! [`PayloadModels`](super::PayloadModels) 按模型名注册（未注册的模型不校验，见 crate 文档的差异说明）。

use super::types::{ChainEventType, EventKind, EventType};

/// 事件的交付保证。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventDelivery {
    /// 进程内即时交付，不保证重启后重放。
    Ephemeral,
    /// 发布前要求由持久化发件箱保障交付。
    DurableRequired,
}

/// 事件是否属于插件公开扩展面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventVisibility {
    /// 仅供宿主内部消费者使用。
    HostOnly,
    /// 允许插件订阅的公开事件。
    PluginPublic,
    /// 仅投递给指定插件实例。
    TargetPlugin,
}

/// 处理器异常后的传播规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventErrorBehavior {
    /// 隔离当前处理器异常，继续其他处理器。
    Isolate,
    /// 遇到处理器异常时中断当前调用链。
    StopChain,
    /// 将处理器失败交给通知策略处理。
    Notify,
}

/// 事件载荷是运行时对象还是稳定快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventPayloadMode {
    /// 保留进程内运行时对象语义。
    Runtime,
    /// 使用可稳定校验的载荷快照。
    Snapshot,
    /// 保留扩展方定义的载荷结构。
    Extension,
}

/// 契约校验失败后的兼容策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventValidationMode {
    /// 校验失败只记录诊断，保留兼容调用。
    Diagnostic,
    /// 校验失败即拒绝继续投递。
    Strict,
}

macro_rules! str_enum {
    ($name:ident { $($variant:ident => $value:literal,)* }) => {
        impl $name {
            /// Python `StrEnum` 的取值。
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $value,)*
                }
            }
        }
    };
}

str_enum!(EventDelivery { Ephemeral => "ephemeral", DurableRequired => "durable_required", });
str_enum!(EventVisibility { HostOnly => "host_only", PluginPublic => "plugin_public", TargetPlugin => "target_plugin", });
str_enum!(EventErrorBehavior { Isolate => "isolate", StopChain => "stop_chain", Notify => "notify", });
str_enum!(EventPayloadMode { Runtime => "runtime", Snapshot => "snapshot", Extension => "extension", });
str_enum!(EventValidationMode { Diagnostic => "diagnostic", Strict => "strict", });

/// 一个事件的载荷与运行语义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventContract {
    /// 事件注册名称：`EventType.X` 或 `ChainEventType.X`。
    pub event_name: String,
    /// 完整载荷的校验模型名；未声明时为 `None`。
    pub payload_model: Option<&'static str>,
    /// 面向消费者的载荷协议名（模型名或 `legacy_dict`）。
    pub payload_contract: &'static str,
    /// 分发模式：`broadcast` 或 `chain`。
    pub mode: &'static str,
    /// 可见范围。
    pub visibility: EventVisibility,
    /// 交付保证。
    pub delivery: EventDelivery,
    /// 处理器异常后的传播策略（Python 版只登记，未在分发时强制，见 [`EventBus`](super::EventBus)）。
    pub error_behavior: EventErrorBehavior,
    /// 处理器调用顺序：`priority_queue` 或 `priority_serial`。
    pub ordering: &'static str,
    /// 链式事件输入模型名；未声明时与载荷模型相同。
    pub input_model: Option<&'static str>,
    /// 链式事件输出模型名。
    pub output_model: Option<&'static str>,
    /// 载荷结构版本。
    pub schema_version: u32,
    /// 载荷保存模式。
    pub payload_mode: EventPayloadMode,
    /// 校验失败策略。
    pub validation_mode: EventValidationMode,
    /// 诊断输出需要脱敏的字段。
    pub sensitive_fields: &'static [&'static str],
    /// 保留历史契约的原因。
    pub legacy_reason: Option<&'static str>,
}

/// 未收敛为稳定模型的事件的说明（Python `legacy_reason`）。
pub const LEGACY_REASON: &str = "现有插件 payload 尚未收敛为稳定 model，保留原始 dict ABI";

fn payload_model(kind: &EventKind) -> Option<&'static str> {
    use ChainEventType as C;
    use EventType as E;
    Some(match kind {
        EventKind::Broadcast(t) => match t {
            E::ConfigChanged => "ConfigChangeEventData",
            E::PluginReload => "PluginReloadEventData",
            E::PluginAction => "PluginActionEventData",
            E::PluginTriggered => "PluginTriggeredEventData",
            E::CommandExcute => "CommandExecuteEventData",
            E::SiteDeleted | E::SiteUpdated | E::SiteRefreshed => "SiteEventData",
            E::SubscribeAdded => "SubscribeAddedEventData",
            E::SubscribeDeleted => "SubscribeDeletedEventData",
            E::SubscribeModified => "SubscribeModifiedEventData",
            E::DownloadAdded => "DownloadAddedContractData",
            E::TransferComplete
            | E::TransferFailed
            | E::SubtitleTransferComplete
            | E::SubtitleTransferFailed
            | E::AudioTransferComplete
            | E::AudioTransferFailed => "TransferResultContractData",
            E::HistoryDeleted => "HistoryDeletedEventData",
            E::DownloadFileDeleted => "DownloadFileDeletedEventData",
            E::DownloadDeleted => "DownloadDeletedEventData",
            E::UserMessage => "UserMessageEventData",
            E::WebhookMessage => "WebhookEventInfo",
            E::NoticeMessage => "NoticeMessageEventData",
            E::SubscribeComplete => "SubscribeCompleteEventData",
            E::SystemError => "SystemErrorEventData",
            E::MetadataScrape => "MetadataScrapeContractData",
            E::ModuleReload => "EmptyEventData",
            E::MessageAction => "MessageActionEventData",
        },
        EventKind::Chain(t) => match t {
            C::PluginDataReset => "PluginDataResetEventData",
            C::AuthVerification => "AuthCredentials",
            C::AuthIntercept => "AuthInterceptCredentials",
            C::CommandRegister => "CommandRegisterEventData",
            C::TransferRename => "TransferRenameEventData",
            C::TransferRenameBuild => "TransferRenameBuildEventData",
            C::TransferIntercept => "TransferInterceptEventData",
            C::TransferOverwriteCheck => "TransferOverwriteCheckEventData",
            C::ResourceSelection => "ResourceSelectionContractData",
            C::ResourceDownload => "ResourceDownloadContractData",
            C::ResourceSubmit => "ResourceSubmitContractData",
            C::MediaRecognizeConvert => "MediaRecognizeConvertEventData",
            C::StorageOperSelection => "StorageOperSelectionEventData",
            C::SubscribeEpisodesRefresh => "SubscribeEpisodesRefreshEventData",
            C::SubscribeCompletionCheck => "SubscribeCompletionCheckContractData",
            C::NameRecognize => "NameRecognizeEventData",
            C::MediaRecognize => "MediaRecognizeEventData",
        },
        EventKind::Custom(_) => return None,
    })
}

fn input_override(kind: &EventKind) -> Option<&'static str> {
    match kind {
        EventKind::Chain(ChainEventType::ResourceSelection) => {
            Some("ResourceSelectionInputContractData")
        }
        EventKind::Chain(ChainEventType::ResourceDownload) => {
            Some("ResourceDownloadInputContractData")
        }
        EventKind::Chain(ChainEventType::ResourceSubmit) => Some("ResourceSubmitInputContractData"),
        EventKind::Chain(ChainEventType::SubscribeCompletionCheck) => {
            Some("SubscribeCompletionCheckInputContractData")
        }
        _ => None,
    }
}

fn output_model(kind: &EventKind) -> Option<&'static str> {
    match kind {
        EventKind::Chain(ChainEventType::ResourceSelection) => {
            Some("ResourceSelectionOutputContractData")
        }
        EventKind::Chain(ChainEventType::ResourceDownload) => {
            Some("ResourceDownloadOutputContractData")
        }
        EventKind::Chain(ChainEventType::ResourceSubmit) => {
            Some("ResourceSubmitOutputContractData")
        }
        EventKind::Chain(ChainEventType::SubscribeCompletionCheck) => {
            Some("SubscribeCompletionCheckOutputContractData")
        }
        _ => None,
    }
}

/// 必须经持久化发件箱交付的广播事件（Python `_DURABLE_REQUIRED`）。
pub const DURABLE_REQUIRED_EVENTS: &[EventType] = &[
    EventType::SubscribeAdded,
    EventType::SubscribeModified,
    EventType::SubscribeDeleted,
    EventType::SubscribeComplete,
    EventType::DownloadAdded,
    EventType::TransferComplete,
    EventType::TransferFailed,
    EventType::SubtitleTransferComplete,
    EventType::SubtitleTransferFailed,
    EventType::AudioTransferComplete,
    EventType::AudioTransferFailed,
];

fn is_snapshot(kind: &EventKind) -> bool {
    use ChainEventType as C;
    use EventType as E;
    matches!(
        kind,
        EventKind::Broadcast(
            E::DownloadAdded
                | E::TransferComplete
                | E::TransferFailed
                | E::SubtitleTransferComplete
                | E::SubtitleTransferFailed
                | E::AudioTransferComplete
                | E::AudioTransferFailed
                | E::MetadataScrape
        ) | EventKind::Chain(
            C::ResourceSelection
                | C::ResourceDownload
                | C::ResourceSubmit
                | C::SubscribeCompletionCheck
        )
    )
}

fn sensitive_fields(kind: &EventKind) -> &'static [&'static str] {
    match kind {
        EventKind::Chain(ChainEventType::AuthVerification) => &["password", "token", "mfa_code"],
        EventKind::Chain(ChainEventType::AuthIntercept) => &["token"],
        _ => &[],
    }
}

/// 已登记事件的契约；扩展字符串事件没有契约（Python `get_event_contract` 抛 `KeyError`）。
#[must_use]
pub fn event_contract(kind: &EventKind) -> Option<EventContract> {
    let (class, name, is_chain) = match kind {
        EventKind::Broadcast(t) => (EventType::CLASS_NAME, t.name(), false),
        EventKind::Chain(t) => (ChainEventType::CLASS_NAME, t.name(), true),
        EventKind::Custom(_) => return None,
    };
    let model = payload_model(kind);
    let visibility = match kind {
        EventKind::Broadcast(EventType::PluginAction | EventType::PluginTriggered) => {
            EventVisibility::TargetPlugin
        }
        EventKind::Broadcast(
            EventType::SystemError | EventType::ConfigChanged | EventType::ModuleReload,
        ) => EventVisibility::HostOnly,
        _ => EventVisibility::PluginPublic,
    };
    let durable = matches!(kind, EventKind::Broadcast(t) if DURABLE_REQUIRED_EVENTS.contains(t));
    Some(EventContract {
        event_name: format!("{class}.{name}"),
        payload_model: model,
        payload_contract: model.unwrap_or("legacy_dict"),
        mode: if is_chain { "chain" } else { "broadcast" },
        visibility,
        delivery: if durable {
            EventDelivery::DurableRequired
        } else {
            EventDelivery::Ephemeral
        },
        error_behavior: if is_chain {
            EventErrorBehavior::StopChain
        } else {
            EventErrorBehavior::Notify
        },
        ordering: if is_chain {
            "priority_serial"
        } else {
            "priority_queue"
        },
        input_model: input_override(kind).or(model),
        output_model: output_model(kind),
        schema_version: 1,
        payload_mode: if is_snapshot(kind) {
            EventPayloadMode::Snapshot
        } else {
            EventPayloadMode::Runtime
        },
        validation_mode: EventValidationMode::Diagnostic,
        sensitive_fields: sensitive_fields(kind),
        legacy_reason: if model.is_some() {
            None
        } else {
            Some(LEGACY_REASON)
        },
    })
}

/// 全部已登记事件（广播在前、链式在后，各按枚举定义顺序）。
#[must_use]
pub fn all_event_kinds() -> Vec<EventKind> {
    EventType::ALL
        .iter()
        .map(|t| EventKind::Broadcast(*t))
        .chain(ChainEventType::ALL.iter().map(|t| EventKind::Chain(*t)))
        .collect()
}
