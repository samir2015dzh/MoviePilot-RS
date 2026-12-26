//! 整理结果通知的批次等待与静默窗口聚合（Python `TransferNotificationAggregator`）。
//!
//! 通知先在调用线程登记到分组缓冲；带批次标识的通知等待批次结束信号，其余通知在事件循环上按
//! 静默窗口合并（失败通知 30 秒，成功通知 3 分钟；窗口内同组的新通知会重置计时）；没有事件循环或循环不可用时立即发送。
//! 每次登记分配一个不复用的代号，过期的定时器或刷新请求不会发送新批次。关闭时取消定时器并同步发送
//! 全部已缓冲通知。

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// 静默窗口秒数（`NOTIFICATION_DEBOUNCE_SECONDS`）。
pub const NOTIFICATION_DEBOUNCE_SECONDS: u64 = 30;
/// 整理成功通知的静默窗口秒数：覆盖追剧时逐集种子陆续入库的间隔，同一季合并成一条。
pub const SUCCESS_NOTIFICATION_DEBOUNCE_SECONDS: u64 = 180;
/// 关闭后继续登记时的错误。
pub const AGGREGATOR_CLOSED: &str = "整理通知聚合器正在关闭，不能再接收通知";

/// 分组发送回调；返回错误时只记录日志。
pub type NotificationCallback<N> = Arc<dyn Fn(Vec<N>) -> Result<(), String> + Send + Sync>;
/// 投递到事件循环的任务（可重复调用：过期的定时器再次触发时不做任何事）。
pub type LoopTask = Arc<dyn Fn() + Send + Sync>;

/// 已登记的定时器。
pub trait TimerHandle: Send + Sync {
    /// 取消定时器（已触发时无效）。
    fn cancel(&self);
}

/// 承载静默窗口的事件循环（asyncio `call_soon_threadsafe` 与 `call_later`）。
pub trait DebounceLoop: Send + Sync {
    /// 尽快在循环上执行任务；循环不可用时返回错误。
    fn call_soon(&self, task: LoopTask) -> Result<(), String>;
    /// 延迟执行任务；循环不可用时返回错误。
    fn call_later(&self, delay: Duration, task: LoopTask) -> Result<Box<dyn TimerHandle>, String>;
}

/// 基于 tokio 运行时的事件循环。
#[derive(Debug, Clone)]
pub struct TokioDebounceLoop {
    handle: tokio::runtime::Handle,
}

impl TokioDebounceLoop {
    /// 绑定运行时句柄。
    #[must_use]
    pub fn new(handle: tokio::runtime::Handle) -> Self {
        Self { handle }
    }

    /// 绑定当前运行时；不在运行时内时为 `None`。
    #[must_use]
    pub fn current() -> Option<Self> {
        tokio::runtime::Handle::try_current().ok().map(Self::new)
    }
}

struct TokioTimer(tokio::task::AbortHandle);

impl TimerHandle for TokioTimer {
    fn cancel(&self) {
        self.0.abort();
    }
}

impl DebounceLoop for TokioDebounceLoop {
    fn call_soon(&self, task: LoopTask) -> Result<(), String> {
        self.handle.spawn(async move { task() });
        Ok(())
    }

    fn call_later(&self, delay: Duration, task: LoopTask) -> Result<Box<dyn TimerHandle>, String> {
        let join = self.handle.spawn(async move {
            tokio::time::sleep(delay).await;
            task();
        });
        Ok(Box::new(TokioTimer(join.abort_handle())))
    }
}

struct State<N> {
    /// 分组缓冲（保持登记顺序）。
    buffers: Vec<(String, Vec<N>)>,
    callbacks: HashMap<String, NotificationCallback<N>>,
    timers: Vec<(String, Box<dyn TimerHandle>)>,
    generations: HashMap<String, u64>,
    next_generation: u64,
    /// 等待中的批次（保持分组登记顺序）。
    waiting: Vec<(String, BTreeSet<String>)>,
    loops: HashMap<String, Arc<dyn DebounceLoop>>,
    closed: bool,
}

impl<N> State<N> {
    fn buffer_mut(&mut self, group: &str) -> Option<&mut Vec<N>> {
        self.buffers
            .iter_mut()
            .find(|(key, _)| key == group)
            .map(|(_, items)| items)
    }

    fn take_buffer(&mut self, group: &str) -> Vec<N> {
        match self.buffers.iter().position(|(key, _)| key == group) {
            Some(index) => self.buffers.remove(index).1,
            None => Vec::new(),
        }
    }

    fn take_timer(&mut self, group: &str) -> Option<Box<dyn TimerHandle>> {
        let index = self.timers.iter().position(|(key, _)| key == group)?;
        Some(self.timers.remove(index).1)
    }

    fn waiting_for(&self, group: &str) -> bool {
        self.waiting
            .iter()
            .any(|(key, batches)| key == group && !batches.is_empty())
    }
}

struct Inner<N> {
    state: Mutex<State<N>>,
    debounce: Duration,
}

/// 线程安全的整理通知聚合器；克隆共享同一缓冲。
pub struct TransferNotificationAggregator<N> {
    inner: Arc<Inner<N>>,
}

impl<N> Clone for TransferNotificationAggregator<N> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<N> fmt::Debug for TransferNotificationAggregator<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransferNotificationAggregator")
            .field("debounce", &self.inner.debounce)
            .finish_non_exhaustive()
    }
}

impl<N: Send + 'static> Default for TransferNotificationAggregator<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<N: Send + 'static> TransferNotificationAggregator<N> {
    /// 使用 30 秒静默窗口。
    #[must_use]
    pub fn new() -> Self {
        Self::with_debounce(Duration::from_secs(NOTIFICATION_DEBOUNCE_SECONDS))
    }

    /// 指定静默窗口。
    #[must_use]
    pub fn with_debounce(debounce: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    buffers: Vec::new(),
                    callbacks: HashMap::new(),
                    timers: Vec::new(),
                    generations: HashMap::new(),
                    next_generation: 0,
                    waiting: Vec::new(),
                    loops: HashMap::new(),
                    closed: false,
                }),
                debounce,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State<N>> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// 登记一条通知（`schedule`）：带 `defer_until` 时等待该批次结束，否则重置静默窗口。
    ///
    /// # Errors
    ///
    /// 聚合器已关闭时返回 [`AGGREGATOR_CLOSED`]。
    pub fn schedule(
        &self,
        group_key: &str,
        notification: N,
        callback: &NotificationCallback<N>,
        debounce_loop: Option<&Arc<dyn DebounceLoop>>,
        defer_until: Option<&str>,
    ) -> Result<(), &'static str> {
        let generation = {
            let mut state = self.lock();
            if state.closed {
                return Err(AGGREGATOR_CLOSED);
            }
            match state.buffer_mut(group_key) {
                Some(items) => items.push(notification),
                None => state
                    .buffers
                    .push((group_key.to_owned(), vec![notification])),
            }
            state
                .callbacks
                .insert(group_key.to_owned(), Arc::clone(callback));
            // 分组刷新后也不复用代号，避免旧回调命中新创建的同名分组。
            state.next_generation += 1;
            let generation = state.next_generation;
            state.generations.insert(group_key.to_owned(), generation);
            if let Some(batch) = defer_until.filter(|b| !b.is_empty()) {
                match state.waiting.iter_mut().find(|(key, _)| key == group_key) {
                    Some((_, batches)) => {
                        batches.insert(batch.to_owned());
                    }
                    None => state
                        .waiting
                        .push((group_key.to_owned(), BTreeSet::from([batch.to_owned()]))),
                }
            }
            if let Some(debounce_loop) = debounce_loop {
                state
                    .loops
                    .insert(group_key.to_owned(), Arc::clone(debounce_loop));
            }
            generation
        };
        if defer_until.is_some_and(|b| !b.is_empty()) {
            return Ok(());
        }
        self.schedule_flush(group_key, generation, callback, debounce_loop);
        Ok(())
    }

    fn schedule_flush(
        &self,
        group_key: &str,
        generation: u64,
        callback: &NotificationCallback<N>,
        debounce_loop: Option<&Arc<dyn DebounceLoop>>,
    ) {
        let Some(debounce_loop) = debounce_loop else {
            self.flush(group_key, generation, callback);
            return;
        };
        let this = self.clone();
        let key = group_key.to_owned();
        let task_loop = Arc::clone(debounce_loop);
        let task_callback = Arc::clone(callback);
        let scheduled = debounce_loop.call_soon(Arc::new(move || {
            this.schedule_on_loop(&key, generation, &task_callback, &task_loop);
        }));
        if let Err(error) = scheduled {
            tracing::error!("创建整理通知聚合定时器失败，将立即发送 (group={group_key}): {error}");
            self.flush(group_key, generation, callback);
        }
    }

    fn schedule_on_loop(
        &self,
        group_key: &str,
        generation: u64,
        callback: &NotificationCallback<N>,
        debounce_loop: &Arc<dyn DebounceLoop>,
    ) {
        let schedule_error = {
            let mut state = self.lock();
            if state.closed
                || state.buffer_mut(group_key).is_none()
                || state.generations.get(group_key) != Some(&generation)
                || state.waiting_for(group_key)
            {
                return;
            }
            if let Some(timer) = state.take_timer(group_key) {
                timer.cancel();
            }
            let this = self.clone();
            let key = group_key.to_owned();
            let timer_callback = Arc::clone(callback);
            match debounce_loop.call_later(
                self.inner.debounce,
                Arc::new(move || this.flush(&key, generation, &timer_callback)),
            ) {
                Ok(timer) => {
                    state.timers.push((group_key.to_owned(), timer));
                    None
                }
                Err(error) => Some(error),
            }
        };
        if let Some(error) = schedule_error {
            tracing::error!("创建整理通知聚合定时器失败，将立即发送 (group={group_key}): {error}");
            self.flush(group_key, generation, callback);
        }
    }

    /// 发送一个分组内的聚合结果并释放缓冲（`flush`）；代号已过期或仍在等待批次时不做任何事。
    pub fn flush(&self, group_key: &str, generation: u64, callback: &NotificationCallback<N>) {
        let (notifications, timer) = {
            let mut state = self.lock();
            // 新通知已登记但定时器重置尚未执行时，旧代不得提前发送新批次。
            if state.generations.get(group_key) != Some(&generation) || state.waiting_for(group_key)
            {
                return;
            }
            let notifications = state.take_buffer(group_key);
            state.callbacks.remove(group_key);
            let timer = state.take_timer(group_key);
            state.generations.remove(group_key);
            state.waiting.retain(|(key, _)| key != group_key);
            state.loops.remove(group_key);
            (notifications, timer)
        };
        if let Some(timer) = timer {
            timer.cancel();
        }
        if notifications.is_empty() {
            return;
        }
        Self::deliver(group_key, notifications, callback);
    }

    /// 批次终结后释放等待（`release_batch`）；传入循环时合并后续文件，同组仍须等待其他批次。
    pub fn release_batch(&self, batch_id: &str, debounce_loop: Option<&Arc<dyn DebounceLoop>>) {
        let ready = {
            let mut state = self.lock();
            let mut ready = Vec::new();
            let groups: Vec<String> = state
                .waiting
                .iter()
                .filter(|(_, batches)| batches.contains(batch_id))
                .map(|(key, _)| key.clone())
                .collect();
            for group_key in groups {
                let empty = state
                    .waiting
                    .iter_mut()
                    .find(|(key, _)| *key == group_key)
                    .is_some_and(|(_, batches)| {
                        batches.remove(batch_id);
                        batches.is_empty()
                    });
                if let Some(debounce_loop) = debounce_loop {
                    state
                        .loops
                        .insert(group_key.clone(), Arc::clone(debounce_loop));
                }
                if empty {
                    let generation = state.generations.get(&group_key).copied();
                    let callback = state.callbacks.get(&group_key).cloned();
                    if let (Some(generation), Some(callback)) = (generation, callback) {
                        let group_loop = state.loops.get(&group_key).cloned();
                        ready.push((group_key, generation, callback, group_loop));
                    }
                }
            }
            ready
        };
        for (group_key, generation, callback, group_loop) in ready {
            self.schedule_flush(&group_key, generation, &callback, group_loop.as_ref());
        }
    }

    fn deliver(group_key: &str, notifications: Vec<N>, callback: &NotificationCallback<N>) {
        if let Err(error) = callback(notifications) {
            tracing::error!("发送整理聚合通知失败 (group={group_key}): {error}");
        }
    }

    /// 停止接收新通知，取消定时器并同步发送全部已缓冲通知（`close`）。
    pub fn close(&self) {
        let (timers, pending, orphaned) = {
            let mut state = self.lock();
            if state.closed && state.buffers.is_empty() && state.timers.is_empty() {
                return;
            }
            state.closed = true;
            let timers: Vec<Box<dyn TimerHandle>> =
                state.timers.drain(..).map(|(_, timer)| timer).collect();
            let mut pending = Vec::new();
            let mut orphaned = Vec::new();
            let buffers = std::mem::take(&mut state.buffers);
            for (group_key, notifications) in buffers {
                match state.callbacks.get(&group_key) {
                    Some(callback) => {
                        pending.push((group_key, notifications, Arc::clone(callback)));
                    }
                    None => orphaned.push((group_key, notifications.len())),
                }
            }
            state.generations.clear();
            state.callbacks.clear();
            state.waiting.clear();
            state.loops.clear();
            (timers, pending, orphaned)
        };
        for timer in timers {
            timer.cancel();
        }
        for (group_key, count) in orphaned {
            tracing::error!(
                "整理通知聚合缓冲缺少发送回调，无法刷新 (group={group_key}, count={count})"
            );
        }
        for (group_key, notifications, callback) in pending {
            Self::deliver(&group_key, notifications, &callback);
        }
    }
}
