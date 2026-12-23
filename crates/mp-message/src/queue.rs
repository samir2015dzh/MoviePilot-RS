//! 发送队列（Python `MessageQueueManager`）。
//!
//! 一个后台任务按次序发送：立即发送的消息（自带接收人，或正处于发送时段）先发，时段外的消息留在内存里，到了时段再逐条
//! 发送，每条之前都重新核对时段。触发通知的业务只负责入队，不等待渠道。
//!
//! 有持久记录的通知（订阅新增、订阅完成）例外：调用方要等到渠道处理完才把记录标为完成，见 [`MessageQueue::submit_tracked`]。
//!
//! 停止时先把已决定立即发送的消息发完（限时），时段外的消息随进程结束丢弃并在日志里写明数量，这一点同 Python。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use jiff::tz::TimeZone;
use mp_runtime::clock::Clock;
use mp_runtime::event::BoxFuture;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;

use crate::message::Message;
use crate::route::Delivery;
use crate::schedule::Schedule;

/// 检查发送时段的间隔。
const CHECK_INTERVAL: Duration = Duration::from_secs(10);
/// 停止时等待在途消息的上限。
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// 实际发送一条消息；失败由实现自行记录。
pub trait Sender: Send + Sync + 'static {
    /// 发送。
    fn send(&self, message: Message) -> BoxFuture<'_, ()>;
}

#[derive(Default)]
struct State {
    schedule: Schedule,
    /// 不等时段的消息，与等它处理完的一方。
    ready: VecDeque<(Message, Option<oneshot::Sender<()>>)>,
    /// 时段外排队的消息。
    held: VecDeque<Message>,
    /// 正在发送。
    busy: bool,
    stopping: bool,
}

struct Inner {
    clock: Arc<dyn Clock>,
    tz: TimeZone,
    state: Mutex<State>,
    changed: Notify,
    idle: Notify,
    task: Mutex<Option<JoinHandle<()>>>,
}

/// 发送队列；克隆共享同一队列。
#[derive(Clone)]
pub struct MessageQueue {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for MessageQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageQueue").finish_non_exhaustive()
    }
}

impl MessageQueue {
    /// 尚未启动的队列；`schedule` 为当前的发送时段。
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>, tz: TimeZone, schedule: Schedule) -> Self {
        Self {
            inner: Arc::new(Inner {
                clock,
                tz,
                state: Mutex::new(State {
                    schedule,
                    ..State::default()
                }),
                changed: Notify::new(),
                idle: Notify::new(),
                task: Mutex::default(),
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn allowed(&self, state: &State) -> bool {
        let now = self
            .inner
            .clock
            .now()
            .to_zoned_datetime(self.inner.tz.clone());
        state.schedule.allows(now.time())
    }

    /// 启动后台任务；重复调用不会再启动一个。
    pub fn start(&self, sender: Arc<dyn Sender>) {
        let mut task = self
            .inner
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if task.is_none() {
            *task = Some(tokio::spawn(self.clone().run(sender)));
        }
    }

    /// 替换发送时段，立即按新的时段检查排队的消息。
    pub fn set_schedule(&self, schedule: Schedule) {
        self.state().schedule = schedule;
        self.inner.changed.notify_one();
    }

    /// 放入一次投递；停止之后的投递不再接收。
    pub fn submit(&self, delivery: Delivery) {
        let _ = self.push(delivery, false);
    }

    /// 放入一次投递，并给出渠道处理完（不论成败）的回执；留在时段外的队列里、或者没有任务在发送时没有回执。
    #[must_use]
    pub fn submit_tracked(&self, delivery: Delivery) -> Option<oneshot::Receiver<()>> {
        let running = self
            .inner
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        self.push(delivery, running)
    }

    fn push(&self, delivery: Delivery, tracked: bool) -> Option<oneshot::Receiver<()>> {
        let mut receipt = None;
        let mut state = self.state();
        if state.stopping {
            drop(state);
            tracing::warn!("消息队列已停止，通知未发送");
            return None;
        }
        if delivery.immediately || self.allowed(&state) {
            let done = tracked.then(|| {
                let (done, waiting) = oneshot::channel();
                receipt = Some(waiting);
                done
            });
            state.ready.push_back((delivery.message, done));
        } else {
            state.held.push_back(delivery.message);
            tracing::info!("消息已加入队列，当前队列长度：{}", state.held.len());
        }
        drop(state);
        self.inner.changed.notify_one();
        receipt
    }

    /// 时段外排队的消息数。
    #[must_use]
    pub fn held(&self) -> usize {
        self.state().held.len()
    }

    /// 取下一条可以发送的消息与等它的一方；第三个值表示它来自时段外的队列。
    fn next(&self) -> Option<(Message, Option<oneshot::Sender<()>>, bool)> {
        let mut state = self.state();
        let next = if let Some((message, done)) = state.ready.pop_front() {
            Some((message, done, false))
        } else if !state.stopping && !state.held.is_empty() && self.allowed(&state) {
            state.held.pop_front().map(|message| (message, None, true))
        } else {
            None
        };
        state.busy = next.is_some();
        next
    }

    async fn run(self, sender: Arc<dyn Sender>) {
        loop {
            while let Some((message, done, held)) = self.next() {
                sender.send(message).await;
                if let Some(done) = done {
                    // 对方可能已经不等了
                    let _ = done.send(());
                }
                if held {
                    tracing::info!("队列剩余消息：{}", self.held());
                }
            }
            self.inner.idle.notify_waiters();
            if self.state().stopping {
                return;
            }
            tokio::select! {
                () = self.inner.changed.notified() => {}
                () = tokio::time::sleep(CHECK_INTERVAL) => {}
            }
        }
    }

    /// 等到没有立即发送的消息在途。
    pub async fn settle(&self) {
        loop {
            let idle = self.inner.idle.notified();
            let mut idle = std::pin::pin!(idle);
            idle.as_mut().enable();
            {
                let state = self.state();
                if state.ready.is_empty() && !state.busy {
                    return;
                }
            }
            idle.await;
        }
    }

    /// 停止：不再接收新消息，限时发完已决定立即发送的消息；返回是否在时限内停止。
    pub async fn stop(&self, timeout: Duration) -> bool {
        tracing::info!("正在停止消息队列...");
        let task = {
            self.state().stopping = true;
            self.inner.changed.notify_one();
            self.inner
                .task
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        };
        let mut finished = true;
        if let Some(mut task) = task
            && tokio::time::timeout(timeout, &mut task).await.is_err()
        {
            task.abort();
            finished = false;
        }
        let (ready, held) = {
            let mut state = self.state();
            (
                std::mem::take(&mut state.ready).len(),
                std::mem::take(&mut state.held).len(),
            )
        };
        if ready + held > 0 {
            tracing::warn!("消息队列停止时丢弃 {} 条未发送的通知", ready + held);
        }
        if finished {
            tracing::info!("消息队列已停止");
        } else {
            tracing::error!("消息队列在 {} 秒内未停止", timeout.as_secs());
        }
        finished
    }
}
