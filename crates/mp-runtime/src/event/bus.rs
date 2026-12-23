//! 进程内事件总线（Python `app/runtime/events.py` 的 `EventManager`，以及 `event/registry.py`、
//! `event/dispatch.py`、`event/errors.py`）。
//!
//! - 广播事件进入优先级队列（数值小的先出，同优先级先进先出），由一个后台消费者按订阅快照把每个
//!   处理器投递成独立任务，不等待结果；处理器拿到事件数据的独立副本（新事件 ID）。
//! - 链式事件在调用方按优先级串行执行，处理器可修改事件数据，返回处理后的事件；没有启用的处理器时返回 `None`。
//! - 处理器异常一律隔离：记录日志、按持久事件去重后通知并广播 `SystemError`；`SystemError` 处理器自身
//!   失败只记日志，处理期间再次产生的 `SystemError` 不再广播（防递归）。
//! - 严格派发（Outbox 恢复用）等待处理器完成并把错误返回给调用方，可限定单个处理器。
//! - 生命周期 `new → running → stopping → stopped`，`drain(seal)` 可在稳定空闲时封口为 `sealed`。

use std::cmp::Ordering as CmpOrdering;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{Instrument, debug, error, info, info_span, warn};

use super::model::Event;
use super::types::{ChainEventType, EventKind, EventType};

/// 异步处理器返回的 future。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 处理器执行结果。
pub type HandlerResult = Result<(), HandlerError>;

/// 处理器失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HandlerError(pub String);

impl HandlerError {
    /// 以任意可显示的错误构造。
    pub fn new(message: impl fmt::Display) -> Self {
        Self(message.to_string())
    }
}

type AsyncFn = Arc<dyn for<'a> Fn(&'a mut Event) -> BoxFuture<'a, HandlerResult> + Send + Sync>;
type BlockingFn = Arc<dyn Fn(&mut Event) -> HandlerResult + Send + Sync>;

#[derive(Clone)]
enum HandlerFn {
    Async(AsyncFn),
    Blocking(BlockingFn),
}

/// 事件处理器：稳定标识加可调用对象。
///
/// 标识对应 Python 的 `模块.限定名`（如 `app.plugins.autosignin.AutoSignIn.on_event`），用于去重、
/// 启停、持久投递冻结接收方和定向插件事件；类标识对应 Python `handler_class_identifier`。
#[derive(Clone)]
pub struct EventHandler {
    id: String,
    class_id: Option<String>,
    owner: String,
    func: HandlerFn,
}

impl fmt::Debug for EventHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventHandler")
            .field("id", &self.id)
            .field("class_id", &self.class_id)
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

impl EventHandler {
    /// 异步处理器（Python 协程处理器，在事件循环上执行）。
    pub fn asynchronous<F>(id: impl Into<String>, func: F) -> Self
    where
        F: for<'a> Fn(&'a mut Event) -> BoxFuture<'a, HandlerResult> + Send + Sync + 'static,
    {
        let id = id.into();
        Self {
            owner: id.clone(),
            id,
            class_id: None,
            func: HandlerFn::Async(Arc::new(func)),
        }
    }

    /// 阻塞处理器（Python 同步处理器，在线程池执行），由 `spawn_blocking` 承载。
    pub fn blocking<F>(id: impl Into<String>, func: F) -> Self
    where
        F: Fn(&mut Event) -> HandlerResult + Send + Sync + 'static,
    {
        let id = id.into();
        Self {
            owner: id.clone(),
            id,
            class_id: None,
            func: HandlerFn::Blocking(Arc::new(func)),
        }
    }

    /// 声明所属类标识（可按类整体禁用；类名用于插件实例日志与定向投递）。
    #[must_use]
    pub fn with_class(mut self, class_id: impl Into<String>) -> Self {
        self.class_id = Some(class_id.into());
        self
    }

    /// 声明责任域名称（Python `EventHandlerBinding.owner_name`，错误日志的来源名）。
    #[must_use]
    pub fn with_owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = owner.into();
        self
    }

    /// 稳定标识。
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// 所属类标识。
    #[must_use]
    pub fn class_id(&self) -> Option<&str> {
        self.class_id.as_deref()
    }

    fn class_name(&self) -> &str {
        self.class_id
            .as_deref()
            .and_then(|c| c.rsplit('.').next())
            .unwrap_or("")
    }

    fn method_name(&self) -> &str {
        self.id.rsplit('.').next().unwrap_or(&self.id)
    }

    fn is_async(&self) -> bool {
        matches!(self.func, HandlerFn::Async(_))
    }
}

/// 事件错误通知回调：标题与正文（Python `EventErrorNotifier`）。
pub type EventErrorNotifier = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// 事件总线错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EventBusError {
    /// 总线不在运行状态。
    #[error("事件处理处于 {0} 状态")]
    NotRunning(BusState),
    /// 指定的处理器尚未注册（持久投递保留消息等待重载）。
    #[error("事件处理器尚未注册：{0}")]
    HandlerNotRegistered(String),
    /// 处理器执行失败。
    #[error("{0}")]
    Handler(#[from] HandlerError),
}

/// 总线生命周期。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusState {
    /// 尚未启动（广播可入队，但不会被消费）。
    New,
    /// 运行中。
    Running,
    /// 已封口：拒绝新的广播，等待停止。
    Sealed,
    /// 停止中。
    Stopping,
    /// 已停止。
    Stopped,
}

impl fmt::Display for BusState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::New => "new",
            Self::Running => "running",
            Self::Sealed => "sealed",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
        })
    }
}

/// 处理器登记信息（Python `visualize_handlers` 的一项）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HandlerInfo {
    /// 事件类型值。
    pub event_type: String,
    /// 处理器标识。
    pub handler_identifier: String,
    /// `enabled` 或 `disabled`。
    pub status: &'static str,
    /// 链式事件的优先级；广播事件没有该字段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i64>,
}

struct Queued {
    priority: i64,
    seq: u64,
    event: Event,
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority && self.seq == other.seq
    }
}
impl Eq for Queued {}
impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}
impl Ord for Queued {
    /// 最大堆：优先级数值小、序号小的排在前面。
    fn cmp(&self, other: &Self) -> CmpOrdering {
        other
            .priority
            .cmp(&self.priority)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

#[derive(Default)]
struct Registry {
    broadcast: HashMap<EventType, IndexMap<String, EventHandler>>,
    broadcast_order: Vec<EventType>,
    chain: HashMap<ChainEventType, IndexMap<String, (i64, EventHandler)>>,
    chain_order: Vec<ChainEventType>,
    disabled_handlers: HashSet<String>,
    disabled_classes: HashSet<String>,
}

impl Registry {
    fn is_enabled(&self, handler: &EventHandler) -> bool {
        !(self.disabled_handlers.contains(&handler.id)
            || handler
                .class_id
                .as_ref()
                .is_some_and(|c| self.disabled_classes.contains(c)))
    }
}

struct HandleEntry {
    is_async: bool,
    abort: Option<tokio::task::AbortHandle>,
}

struct Lifecycle {
    state: BusState,
    queue: BinaryHeap<Queued>,
    seq: u64,
    /// 已入队但尚未分发完成的事件数（Python `unfinished_tasks`）。
    unfinished: usize,
    handles: HashMap<u64, HandleEntry>,
    consumer: Option<JoinHandle<()>>,
}

/// 持久事件错误提示的去重上限（Python `_MAX_REPORTED_ERRORS`）。
const MAX_REPORTED_ERRORS: usize = 4096;

struct Inner {
    registry: Mutex<Registry>,
    lifecycle: Mutex<Lifecycle>,
    wake: Notify,
    idle: Notify,
    notifier: Mutex<Option<EventErrorNotifier>>,
    reported: Mutex<ReportedErrors>,
    next_owner: AtomicU64,
}

/// 已上报的错误键（去重集合与先进先出队列）。
type ErrorKey = (String, String, String, String);
type ReportedErrors = (HashSet<ErrorKey>, VecDeque<ErrorKey>);

tokio::task_local! {
    static HANDLING_SYSTEM_ERROR: bool;
    static CURRENT_OWNER: u64;
}

thread_local! {
    static BLOCKING_SYSTEM_ERROR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static BLOCKING_OWNER: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// 当前调用栈是否源自 `SystemError` 处理器（Python `is_handling_system_error`）。
#[must_use]
pub fn is_handling_system_error() -> bool {
    HANDLING_SYSTEM_ERROR.try_with(|v| *v).unwrap_or(false)
        || BLOCKING_SYSTEM_ERROR.with(std::cell::Cell::get)
}

fn current_owner() -> u64 {
    CURRENT_OWNER
        .try_with(|v| *v)
        .unwrap_or_else(|_| BLOCKING_OWNER.with(std::cell::Cell::get))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 进程内事件总线，克隆后共享同一实例。
#[derive(Clone)]
pub struct EventBus {
    inner: Arc<Inner>,
}

impl fmt::Debug for EventBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventBus")
            .field("state", &self.state())
            .finish()
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    /// 新建总线（状态 `new`）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                registry: Mutex::default(),
                lifecycle: Mutex::new(Lifecycle {
                    state: BusState::New,
                    queue: BinaryHeap::new(),
                    seq: 0,
                    unfinished: 0,
                    handles: HashMap::new(),
                    consumer: None,
                }),
                wake: Notify::new(),
                idle: Notify::new(),
                notifier: Mutex::new(None),
                reported: Mutex::default(),
                next_owner: AtomicU64::new(1),
            }),
        }
    }

    /// 当前生命周期状态。
    #[must_use]
    pub fn state(&self) -> BusState {
        lock(&self.inner.lifecycle).state
    }

    // ------------------------------------------------------------------
    // 注册表
    // ------------------------------------------------------------------

    /// 注册处理器（Python `add_event_listener`）。同一标识重复注册时替换并移到末尾；链式事件按优先级稳定排序。
    pub fn add_listener(
        &self,
        event_type: impl Into<EventKind>,
        handler: EventHandler,
        priority: Option<i64>,
    ) {
        let priority = priority.unwrap_or(super::model::DEFAULT_EVENT_PRIORITY);
        let mut registry = lock(&self.inner.registry);
        match event_type.into() {
            EventKind::Chain(t) => {
                if !registry.chain.contains_key(&t) {
                    registry.chain_order.push(t);
                }
                let handlers = registry.chain.entry(t).or_default();
                let existed = handlers.shift_remove(&handler.id).is_some();
                if !existed {
                    debug!(
                        "Subscribed to chain event: {}, Priority: {} - {}",
                        t.value(),
                        priority,
                        handler.id
                    );
                }
                handlers.insert(handler.id.clone(), (priority, handler));
                handlers.sort_by(|_, a, _, b| a.0.cmp(&b.0));
            }
            EventKind::Broadcast(t) => {
                if !registry.broadcast.contains_key(&t) {
                    registry.broadcast_order.push(t);
                }
                let handlers = registry.broadcast.entry(t).or_default();
                let existed = handlers.shift_remove(&handler.id).is_some();
                if !existed {
                    debug!(
                        "Subscribed to broadcast event: {} - {}",
                        t.value(),
                        handler.id
                    );
                }
                handlers.insert(handler.id.clone(), handler);
            }
            EventKind::Custom(value) => warn!("无效的事件类型: {value}"),
        }
    }

    /// 注册到全部广播事件或全部链式事件（Python `register(EventType)`）。
    pub fn add_listener_all_broadcast(&self, handler: &EventHandler) {
        for t in EventType::ALL {
            self.add_listener(*t, handler.clone(), None);
        }
    }

    /// 移除处理器（Python `remove_event_listener`）。
    pub fn remove_listener(&self, event_type: impl Into<EventKind>, handler_id: &str) {
        let mut registry = lock(&self.inner.registry);
        match event_type.into() {
            EventKind::Chain(t) => {
                if let Some(handlers) = registry.chain.get_mut(&t) {
                    handlers.shift_remove(handler_id);
                }
                debug!(
                    "Unsubscribed from chain event: {} - {}",
                    t.value(),
                    handler_id
                );
            }
            EventKind::Broadcast(t) => {
                if let Some(handlers) = registry.broadcast.get_mut(&t) {
                    handlers.shift_remove(handler_id);
                }
                debug!(
                    "Unsubscribed from broadcast event: {} - {}",
                    t.value(),
                    handler_id
                );
            }
            EventKind::Custom(_) => {}
        }
    }

    /// 禁用单个处理器。
    pub fn disable_handler(&self, handler_id: &str) {
        lock(&self.inner.registry)
            .disabled_handlers
            .insert(handler_id.to_owned());
        debug!("Disabled event handler - {handler_id}");
    }

    /// 重新启用单个处理器。
    pub fn enable_handler(&self, handler_id: &str) {
        lock(&self.inner.registry)
            .disabled_handlers
            .remove(handler_id);
        debug!("Enabled event handler - {handler_id}");
    }

    /// 禁用整个处理器类。
    pub fn disable_class(&self, class_id: &str) {
        lock(&self.inner.registry)
            .disabled_classes
            .insert(class_id.to_owned());
        debug!("Disabled event handler class - {class_id}");
    }

    /// 重新启用整个处理器类。
    pub fn enable_class(&self, class_id: &str) {
        lock(&self.inner.registry).disabled_classes.remove(class_id);
        debug!("Enabled event handler class - {class_id}");
    }

    /// 是否存在启用的处理器（Python `check`）。
    #[must_use]
    pub fn check(&self, event_type: impl Into<EventKind>) -> bool {
        let registry = lock(&self.inner.registry);
        match event_type.into() {
            EventKind::Chain(t) => registry
                .chain
                .get(&t)
                .is_some_and(|h| h.values().any(|(_, h)| registry.is_enabled(h))),
            EventKind::Broadcast(t) => registry
                .broadcast
                .get(&t)
                .is_some_and(|h| h.values().any(|h| registry.is_enabled(h))),
            EventKind::Custom(_) => false,
        }
    }

    /// 全部处理器及启停状态（Python `visualize_handlers`）：先广播后链式，各按首次注册顺序。
    #[must_use]
    pub fn visualize_handlers(&self) -> Vec<HandlerInfo> {
        let registry = lock(&self.inner.registry);
        let mut out = Vec::new();
        for t in &registry.broadcast_order {
            for (id, handler) in &registry.broadcast[t] {
                out.push(HandlerInfo {
                    event_type: t.value().to_owned(),
                    handler_identifier: id.clone(),
                    status: if registry.is_enabled(handler) {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    priority: None,
                });
            }
        }
        for t in &registry.chain_order {
            for (id, (priority, handler)) in &registry.chain[t] {
                out.push(HandlerInfo {
                    event_type: t.value().to_owned(),
                    handler_identifier: id.clone(),
                    status: if registry.is_enabled(handler) {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    priority: Some(*priority),
                });
            }
        }
        out
    }

    /// 已启用广播处理器的标识快照，供持久投递冻结接收方（Python `broadcast_handler_ids`）。
    pub fn broadcast_handler_ids(
        &self,
        event_type: EventType,
    ) -> Result<Vec<String>, EventBusError> {
        self.require_running()?;
        let registry = lock(&self.inner.registry);
        Ok(registry
            .broadcast
            .get(&event_type)
            .map(|h| {
                h.values()
                    .filter(|h| registry.is_enabled(h))
                    .map(|h| h.id.clone())
                    .collect()
            })
            .unwrap_or_default())
    }

    fn broadcast_snapshot(&self, event_type: EventType) -> Vec<EventHandler> {
        lock(&self.inner.registry)
            .broadcast
            .get(&event_type)
            .map(|h| h.values().cloned().collect())
            .unwrap_or_default()
    }

    fn is_enabled(&self, handler: &EventHandler) -> bool {
        lock(&self.inner.registry).is_enabled(handler)
    }

    /// 设置事件处理异常的外部通知回调。
    pub fn set_error_notifier(&self, notifier: Option<EventErrorNotifier>) {
        *lock(&self.inner.notifier) = notifier;
    }

    // ------------------------------------------------------------------
    // 生命周期
    // ------------------------------------------------------------------

    /// 启动广播消费者（Python `start`）；需要在 tokio 运行时内调用。
    pub fn start(&self) {
        let mut lifecycle = lock(&self.inner.lifecycle);
        match lifecycle.state {
            BusState::Running => return,
            BusState::Stopping => {
                warn!("事件处理仍在停止，忽略重复启动");
                return;
            }
            BusState::Sealed => {
                warn!("事件处理已封口，忽略重复启动");
                return;
            }
            BusState::New | BusState::Stopped => {}
        }
        lifecycle.state = BusState::Running;
        let bus = self.clone();
        lifecycle.consumer = Some(tokio::spawn(async move { bus.consumer_loop().await }));
        drop(lifecycle);
        self.inner.wake.notify_one();
    }

    /// 停止：结束消费者（未消费的事件保留在队列），取消异步处理器并等待阻塞处理器结束（Python `stop_async`）。
    pub async fn stop(&self) {
        info!("正在停止事件处理...");
        let consumer = {
            let mut lifecycle = lock(&self.inner.lifecycle);
            lifecycle.state = BusState::Stopping;
            lifecycle.consumer.take()
        };
        self.inner.wake.notify_waiters();
        self.inner.wake.notify_one();
        if let Some(consumer) = consumer {
            let _ = consumer.await;
        }
        let me = current_owner();
        {
            let lifecycle = lock(&self.inner.lifecycle);
            for (owner, entry) in &lifecycle.handles {
                if *owner != me
                    && entry.is_async
                    && let Some(abort) = &entry.abort
                {
                    abort.abort();
                }
            }
        }
        loop {
            let notified = self.inner.idle.notified();
            {
                let lifecycle = lock(&self.inner.lifecycle);
                if lifecycle.handles.keys().all(|owner| *owner == me) {
                    break;
                }
            }
            notified.await;
        }
        lock(&self.inner.lifecycle).state = BusState::Stopped;
        info!("事件处理停止完成");
    }

    /// 等待已接纳的广播事件及其派生事件结算（Python `drain_async`）。
    ///
    /// `seal` 为真时在确认空闲的同一临界区封口；处理器内部调用、超时或状态不对时返回 `false`。
    pub async fn drain(&self, timeout: Option<Duration>, seal: bool) -> bool {
        if current_owner() != 0 {
            warn!("事件处理器内部不能建立事件投递屏障");
            return false;
        }
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            {
                let mut lifecycle = lock(&self.inner.lifecycle);
                if !matches!(lifecycle.state, BusState::Running | BusState::Sealed) {
                    return false;
                }
                if lifecycle.unfinished == 0 && lifecycle.handles.is_empty() {
                    if seal {
                        lifecycle.state = BusState::Sealed;
                    }
                    return true;
                }
            }
            let step = Duration::from_millis(10);
            match deadline {
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return false;
                    }
                    tokio::time::sleep(step.min(deadline - now)).await;
                }
                None => tokio::time::sleep(step).await,
            }
        }
    }

    fn require_running(&self) -> Result<(), EventBusError> {
        let state = self.state();
        if state == BusState::Running {
            Ok(())
        } else {
            Err(EventBusError::NotRunning(state))
        }
    }

    async fn consumer_loop(&self) {
        loop {
            let notified = self.inner.wake.notified();
            let next = {
                let mut lifecycle = lock(&self.inner.lifecycle);
                if lifecycle.state != BusState::Running && lifecycle.state != BusState::Sealed {
                    break;
                }
                lifecycle.queue.pop()
            };
            match next {
                Some(item) => {
                    self.dispatch_broadcast(&item.event);
                    let mut lifecycle = lock(&self.inner.lifecycle);
                    lifecycle.unfinished = lifecycle.unfinished.saturating_sub(1);
                }
                None => notified.await,
            }
        }
    }

    // ------------------------------------------------------------------
    // 发送
    // ------------------------------------------------------------------

    /// 发送事件（Python `async_send_event`）：广播入队后返回 `None`，链式事件串行执行后返回处理后的事件
    /// （没有启用的处理器时返回 `None`）；扩展字符串事件记录错误。
    pub async fn send_event(
        &self,
        event_type: impl Into<EventKind>,
        data: Option<Value>,
        priority: Option<i64>,
    ) -> Option<Event> {
        let kind = event_type.into();
        let event = Event::new(kind.clone(), data, priority);
        match kind {
            EventKind::Broadcast(_) => {
                self.trigger_broadcast(event);
                None
            }
            EventKind::Chain(_) => {
                debug!("Triggering asynchronous chain event: {event}");
                self.dispatch_chain(event).await
            }
            EventKind::Custom(value) => {
                error!("Unknown event type: {value}");
                None
            }
        }
    }

    /// 发送广播事件（不需要等待，可在同步上下文调用）。
    pub fn post(&self, event_type: EventType, data: Option<Value>, priority: Option<i64>) {
        self.trigger_broadcast(Event::new(event_type, data, priority));
    }

    /// 同 [`Self::post`]；总线正在停止、没有收下时返回假。
    #[must_use]
    pub fn try_post(
        &self,
        event_type: EventType,
        data: Option<Value>,
        priority: Option<i64>,
    ) -> bool {
        self.trigger_broadcast(Event::new(event_type, data, priority))
    }

    fn trigger_broadcast(&self, event: Event) -> bool {
        debug!("Triggering broadcast event: {event}");
        if event.event_type == EventKind::Broadcast(EventType::SystemError)
            && is_handling_system_error()
        {
            let error = event
                .event_data
                .get("error")
                .map_or_else(|| "None".into(), py_str);
            warn!("SystemError 处理期间再次产生系统错误，仅记录日志并停止递归广播：{error}");
            return false;
        }
        {
            let mut lifecycle = lock(&self.inner.lifecycle);
            if matches!(
                lifecycle.state,
                BusState::Sealed | BusState::Stopping | BusState::Stopped
            ) {
                warn!(
                    "事件处理处于 {} 状态，拒绝广播事件 {}",
                    lifecycle.state, event.event_type
                );
                return false;
            }
            lifecycle.seq += 1;
            let seq = lifecycle.seq;
            lifecycle.unfinished += 1;
            lifecycle.queue.push(Queued {
                priority: event.priority,
                seq,
                event,
            });
        }
        self.inner.wake.notify_one();
        true
    }

    /// 同步等待指定或全部广播处理器完成，失败返回错误（Python `send_event_strict`）。
    ///
    /// 指定的处理器未注册时返回 [`EventBusError::HandlerNotRegistered`]，持久消息保留等待重试。
    pub async fn send_event_strict(
        &self,
        event_type: EventType,
        data: Option<Value>,
        priority: Option<i64>,
        handler_id: Option<&str>,
    ) -> Result<Event, EventBusError> {
        let event = Event::new(event_type, data, priority);
        self.require_running()?;
        let mut handlers = self.broadcast_snapshot(event_type);
        if let Some(id) = handler_id {
            handlers.retain(|h| h.id == id);
            if handlers.is_empty() {
                return Err(EventBusError::HandlerNotRegistered(id.to_owned()));
            }
        }
        self.dispatch_strict(&event, handlers).await?;
        Ok(event)
    }

    /// 与 [`send_event_strict`](Self::send_event_strict) 相同，但指定的处理器不存在时直接返回
    /// （Python `async_send_event_strict`，供配置重载、定向模块恢复使用）。
    pub async fn send_event_strict_skip_missing(
        &self,
        event_type: EventType,
        data: Option<Value>,
        priority: Option<i64>,
        handler_id: Option<&str>,
    ) -> Result<Event, EventBusError> {
        let event = Event::new(event_type, data, priority);
        self.require_running()?;
        let mut handlers = self.broadcast_snapshot(event_type);
        if let Some(id) = handler_id {
            handlers.retain(|h| h.id == id);
            if handlers.is_empty() {
                return Ok(event);
            }
        }
        self.dispatch_strict(&event, handlers).await?;
        Ok(event)
    }

    async fn dispatch_strict(
        &self,
        event: &Event,
        handlers: Vec<EventHandler>,
    ) -> Result<(), EventBusError> {
        let target = target_plugin_id(event);
        for handler in handlers {
            if !self.is_enabled(&handler) {
                continue;
            }
            if let Some(target) = &target
                && !should_dispatch_to_target_plugin(&handler, &handler.id, target)
            {
                continue;
            }
            let mut isolated = isolate(event);
            if let Err(error) = self.invoke(&handler, &mut isolated).await {
                self.handle_error(&isolated, &handler, &error);
                return Err(error.into());
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // 分发
    // ------------------------------------------------------------------

    async fn dispatch_chain(&self, mut event: Event) -> Option<Event> {
        let EventKind::Chain(t) = event.event_type else {
            return None;
        };
        let enabled: Vec<(i64, EventHandler)> = {
            let registry = lock(&self.inner.registry);
            registry
                .chain
                .get(&t)
                .map(|h| {
                    h.values()
                        .filter(|(_, h)| registry.is_enabled(h))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        };
        if enabled.is_empty() {
            debug!("No enabled handlers found for chain event: {event}");
            return None;
        }
        debug!("Started - {event}");
        for (priority, handler) in enabled {
            let started = Instant::now();
            if let Err(error) = self.invoke(&handler, &mut event).await {
                self.handle_error(&event, &handler, &error);
            }
            debug!(
                "{} (Priority: {}), completed in {:.3}s for event: {}",
                handler.id,
                priority,
                started.elapsed().as_secs_f64(),
                event
            );
        }
        debug!("Completed - {event}");
        Some(event)
    }

    fn dispatch_broadcast(&self, event: &Event) {
        let EventKind::Broadcast(t) = event.event_type else {
            return;
        };
        let handlers = self.broadcast_snapshot(t);
        if handlers.is_empty() {
            debug!("No handlers found for broadcast event: {event}");
            return;
        }
        let target = target_plugin_id(event);
        for handler in handlers {
            if let Some(target) = &target
                && !should_dispatch_to_target_plugin(&handler, &handler.id, target)
            {
                continue;
            }
            self.spawn_handler(handler, isolate(event));
        }
    }

    fn spawn_handler(&self, handler: EventHandler, mut event: Event) {
        let is_async = handler.is_async();
        let mut lifecycle = lock(&self.inner.lifecycle);
        if lifecycle.state != BusState::Running {
            warn!(
                "事件处理处于 {} 状态，拒绝{}广播处理器",
                lifecycle.state,
                if is_async { "异步" } else { "同步" }
            );
            return;
        }
        let owner = self.inner.next_owner.fetch_add(1, Ordering::Relaxed);
        let bus = self.clone();
        let task = tokio::spawn(CURRENT_OWNER.scope(owner, async move {
            if bus.is_enabled(&handler)
                && let Err(error) = bus.invoke(&handler, &mut event).await
            {
                bus.handle_error(&event, &handler, &error);
            }
            bus.remove_handle(owner);
        }));
        let abort = task.abort_handle();
        lifecycle.handles.insert(
            owner,
            HandleEntry {
                is_async,
                abort: Some(abort),
            },
        );
        drop(lifecycle);
        // 被取消的异步处理器不会执行到收尾，由独立的监视任务摘除句柄。
        let bus = self.clone();
        tokio::spawn(async move {
            let _ = task.await;
            bus.remove_handle(owner);
        });
    }

    fn remove_handle(&self, owner: u64) {
        let removed = lock(&self.inner.lifecycle).handles.remove(&owner).is_some();
        if removed {
            self.inner.idle.notify_waiters();
        }
    }

    async fn invoke(&self, handler: &EventHandler, event: &mut Event) -> HandlerResult {
        let system_error = event.event_type == EventKind::Broadcast(EventType::SystemError);
        let flag = system_error || is_handling_system_error();
        let owner = current_owner();
        let class_name = handler.class_name().to_owned();
        let span = if class_name.is_empty() {
            info_span!(
                "event_handler",
                correlation_id = event.correlation_id.as_deref()
            )
        } else {
            info_span!(
                "event_handler",
                correlation_id = event.correlation_id.as_deref(),
                plugin_instance = class_name.as_str()
            )
        };
        match &handler.func {
            HandlerFn::Async(func) => {
                let func = func.clone();
                HANDLING_SYSTEM_ERROR
                    .scope(flag, async move { func(event).await })
                    .instrument(span)
                    .await
            }
            HandlerFn::Blocking(func) => {
                let func = func.clone();
                let copied = event.clone();
                let joined = tokio::task::spawn_blocking(move || {
                    let _entered = span.enter();
                    BLOCKING_SYSTEM_ERROR.with(|c| c.set(flag));
                    BLOCKING_OWNER.with(|c| c.set(owner));
                    let mut copied = copied;
                    let result = func(&mut copied);
                    BLOCKING_SYSTEM_ERROR.with(|c| c.set(false));
                    BLOCKING_OWNER.with(|c| c.set(0));
                    (copied, result)
                })
                .await;
                match joined {
                    Ok((copied, result)) => {
                        *event = copied;
                        result
                    }
                    Err(join) => Err(HandlerError::new(format!("处理器异常退出：{join}"))),
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // 错误策略（Python `EventErrorPolicy`）
    // ------------------------------------------------------------------

    fn handle_error(&self, event: &Event, handler: &EventHandler, error: &HandlerError) {
        let module_name = &handler.owner;
        let class_name = handler.class_name();
        let method_name = handler.method_name();
        error!("{module_name} 事件处理出错：{error}");
        if event.event_type == EventKind::Broadcast(EventType::SystemError) {
            error!(
                "SystemError 处理器再次失败，仅记录日志并停止错误通知及递归广播：{class_name}.{method_name}"
            );
            return;
        }
        if self.is_repeated_error(
            event,
            &format!("{module_name}.{class_name}.{method_name}"),
            error,
        ) {
            return;
        }
        let notifier = lock(&self.inner.notifier).clone();
        if let Some(notifier) = notifier {
            notifier(
                &format!("{module_name} 处理事件 {} 时出错", event.event_type),
                &format!("{class_name}.{method_name}：{error}"),
            );
        }
        let mut payload = Map::new();
        payload.insert("type".into(), json!("event"));
        payload.insert("event_type".into(), json!(event.event_type.value()));
        payload.insert(
            "event_handle".into(),
            json!(format!("{class_name}.{method_name}")),
        );
        payload.insert("error".into(), json!(error.0));
        payload.insert("traceback".into(), json!(""));
        self.post(EventType::SystemError, Some(Value::Object(payload)), None);
    }

    fn is_repeated_error(&self, event: &Event, handler: &str, error: &HandlerError) -> bool {
        let Some(key) = event.idempotency_key() else {
            return false;
        };
        let entry = (
            event.event_type.value().to_owned(),
            key.to_owned(),
            handler.to_owned(),
            error.0.clone(),
        );
        let mut reported = lock(&self.inner.reported);
        let (set, order) = &mut *reported;
        if set.contains(&entry) {
            if let Some(index) = order.iter().position(|e| *e == entry) {
                let moved = order.remove(index);
                order.extend(moved);
            }
            return true;
        }
        set.insert(entry.clone());
        order.push_back(entry);
        if order.len() > MAX_REPORTED_ERRORS
            && let Some(oldest) = order.pop_front()
        {
            set.remove(&oldest);
        }
        false
    }
}

/// 广播处理器拿到的独立事件：复制数据并去掉定向投递标记，生成新的事件 ID。
fn isolate(event: &Event) -> Event {
    let mut data = event.event_data.clone();
    if let Value::Object(map) = &mut data {
        map.shift_remove("__mp_target_plugin_id");
    }
    Event::with_correlation(
        event.event_type.clone(),
        Some(data),
        Some(event.priority),
        event.correlation_id.clone(),
    )
}

fn target_plugin_id(event: &Event) -> Option<String> {
    if event.event_type != EventKind::Broadcast(EventType::MessageAction) {
        return None;
    }
    event
        .event_data
        .get("__mp_target_plugin_id")
        .filter(|v| crate::progress::truthy(v))
        .map(py_str)
}

/// Python `str(value)` 的近似：字符串原样，其余按 JSON 文本。
fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

/// 定向输入事件只投递给标识与声明都匹配的目标插件（Python `should_dispatch_to_target_plugin`）。
///
/// 插件实例身份编码在标识的模块段（`app.plugins.<实例ID>.类.方法`），按不区分大小写比较；
/// 非插件处理器回落到类名比较。
#[must_use]
pub fn should_dispatch_to_target_plugin(
    handler: &EventHandler,
    handler_identifier: &str,
    target: &str,
) -> bool {
    let class_name = handler.class_name();
    let method_name = handler.method_name();
    let parts: Vec<&str> = handler_identifier.split('.').collect();
    if parts.len() < 2 || parts[parts.len() - 2..] != [class_name, method_name] {
        return false;
    }
    let module_path = parts[..parts.len() - 2].join(".");
    if let Some(rest) = module_path.strip_prefix("app.plugins.") {
        let owner_id = rest.split('.').next().unwrap_or("");
        return owner_id.to_lowercase() == target.to_lowercase();
    }
    class_name == target
}
