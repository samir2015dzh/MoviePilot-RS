//! 事件骨架：事件类型与契约、事件对象与快照、进程内事件总线。
//!
//! 对应 Python `app/runtime/event/*` 与 `app/runtime/events.py`，差异见 crate 文档。

mod bus;
mod contracts;
mod model;
mod types;

pub use bus::{
    BoxFuture, BusState, EventBus, EventBusError, EventErrorNotifier, EventHandler, HandlerError,
    HandlerInfo, HandlerResult, is_handling_system_error, should_dispatch_to_target_plugin,
};
pub use contracts::{
    DURABLE_REQUIRED_EVENTS, EventContract, EventDelivery, EventErrorBehavior, EventPayloadMode,
    EventValidationMode, EventVisibility, LEGACY_REASON, all_event_kinds, event_contract,
};
pub use model::{
    DEFAULT_EVENT_PRIORITY, Event, EventPayloadSnapshot, PayloadModels, PayloadValidator,
    snapshot_event_data, uuid4, validate_event_payload,
};
pub use types::{ChainEventType, EventKind, EventType};
