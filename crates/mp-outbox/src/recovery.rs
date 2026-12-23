//! 恢复执行者（Python `OutboxRecovery`、`dispatch_pending_outbox`）：同主题串行、跨主题有界并行。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use jiff::SignedDuration;
use mp_runtime::event::BoxFuture;
use mp_runtime::scheduler::{
    CatalogEntry, JobFailure, JobFn, JobRecoveryPolicy, JobSchedule, JobSpec,
};
use tokio::sync::Notify;
use tracing::error;

use crate::credentials::CredentialCleanup;
use crate::dispatcher::OutboxDispatcher;
use crate::model::{ClaimedOutboxMessage, OUTBOX_MAX_INFLIGHT_TOPICS, OutboxError};

/// 调度任务 ID。
pub const OUTBOX_DISPATCH_JOB_ID: &str = "outbox_dispatch";
/// 调度任务名称。
pub const OUTBOX_DISPATCH_JOB_NAME: &str = "重试未完成的后台处理";
/// 调度间隔（秒）。
pub const OUTBOX_DISPATCH_INTERVAL_SECONDS: i64 = 30;
/// 每轮最多接收的主题数，也是每个主题最多连续处理的条数。
pub const OUTBOX_DISPATCH_LIMIT: usize = 20;

/// 现在可以派发吗；可以等一小会儿再回答。
pub type ReadyCheck = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

#[derive(Default)]
struct State {
    active: HashMap<String, ClaimedOutboxMessage>,
    stopping: bool,
}

struct Inner {
    dispatcher: OutboxDispatcher,
    cleanup: CredentialCleanup,
    max_inflight: usize,
    state: Mutex<State>,
    /// 串行化 `dispatch` 与各主题“认领下一条”，对应 Python 的 `Condition` 锁。
    gate: tokio::sync::Mutex<()>,
    idle: Notify,
}

/// 恢复执行者；克隆后共享。
#[derive(Clone)]
pub struct OutboxRecovery {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for OutboxRecovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboxRecovery")
            .field("active_topics", &self.active_topics())
            .finish_non_exhaustive()
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 主题执行结束时撤销持有者（含 panic）。
struct FlightGuard {
    inner: Arc<Inner>,
    topic: String,
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        lock(&self.inner.state).active.remove(&self.topic);
        self.inner.idle.notify_waiters();
    }
}

impl OutboxRecovery {
    /// 以默认并行上限（20 个主题）创建。
    #[must_use]
    pub fn new(dispatcher: OutboxDispatcher) -> Self {
        Self::with_max_inflight(dispatcher, OUTBOX_MAX_INFLIGHT_TOPICS)
    }

    /// 指定并行上限。
    #[must_use]
    pub fn with_max_inflight(dispatcher: OutboxDispatcher, max_inflight: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                cleanup: CredentialCleanup::new(dispatcher.store().clone()),
                dispatcher,
                max_inflight: max_inflight.max(1),
                state: Mutex::new(State::default()),
                gate: tokio::sync::Mutex::new(()),
                idle: Notify::new(),
            }),
        }
    }

    /// 派发器。
    #[must_use]
    pub fn dispatcher(&self) -> &OutboxDispatcher {
        &self.inner.dispatcher
    }

    /// 正在执行的主题。
    #[must_use]
    pub fn active_topics(&self) -> Vec<String> {
        let mut topics: Vec<String> = lock(&self.inner.state).active.keys().cloned().collect();
        topics.sort();
        topics
    }

    /// 续租在途消息并启动空闲主题；返回本轮接收的主题数，每个主题最多连续处理 `limit` 条。
    pub async fn dispatch(&self, limit: usize) -> Result<usize, OutboxError> {
        let _gate = self.inner.gate.lock().await;
        let in_flight: Vec<ClaimedOutboxMessage> = {
            let state = lock(&self.inner.state);
            if state.stopping {
                return Ok(0);
            }
            state.active.values().cloned().collect()
        };
        for message in &in_flight {
            self.inner.dispatcher.renew(message).await?;
        }
        let mut accepted = 0;
        while accepted < limit {
            let exclude: Vec<String> = {
                let state = lock(&self.inner.state);
                if state.active.len() >= self.inner.max_inflight {
                    break;
                }
                state.active.keys().cloned().collect()
            };
            let Some(message) = self.inner.dispatcher.claim_one(None, &exclude).await? else {
                break;
            };
            let topic = message.topic.clone();
            lock(&self.inner.state)
                .active
                .insert(topic.clone(), message.clone());
            let guard = FlightGuard {
                inner: self.inner.clone(),
                topic,
            };
            tokio::spawn(Self::run(self.inner.clone(), guard, message, limit));
            accepted += 1;
        }
        Ok(accepted)
    }

    /// 同一任务顺序处理一个主题；租约即使到期也不启动第二个执行者。
    async fn run(inner: Arc<Inner>, guard: FlightGuard, first: ClaimedOutboxMessage, limit: usize) {
        let mut message = first;
        for index in 0..limit {
            if let Err(err) = inner.dispatcher.dispatch_claimed(&message).await {
                error!("Outbox {} 后台派发未完成：{err}", message.message_id);
                break;
            }
            let _gate = inner.gate.lock().await;
            if lock(&inner.state).stopping || index + 1 >= limit {
                break;
            }
            match inner.dispatcher.claim_one(Some(&guard.topic), &[]).await {
                Ok(Some(next)) => {
                    lock(&inner.state)
                        .active
                        .insert(guard.topic.clone(), next.clone());
                    message = next;
                }
                Ok(None) => break,
                Err(err) => {
                    error!("Outbox {} 后台派发未完成：{err}", message.message_id);
                    break;
                }
            }
        }
        drop(guard);
    }

    /// 停止接收新任务并有限等待在途主题结束；超时返回 `false`。
    pub async fn stop(&self, timeout: Duration) -> bool {
        lock(&self.inner.state).stopping = true;
        let wait = async {
            loop {
                let notified = self.inner.idle.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if lock(&self.inner.state).active.is_empty() {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(timeout, wait).await.is_ok()
    }

    /// 任务的一轮：派发，再补清一批以前完成的记录里的凭据（[`CredentialCleanup`]，看完全部记录后不再查询）。
    ///
    /// # Errors
    ///
    /// 派发失败；补清失败只记录日志，下一轮再试。
    pub async fn tick(&self) -> Result<(), OutboxError> {
        let dispatched = self.dispatch(OUTBOX_DISPATCH_LIMIT).await;
        self.inner.cleanup.run_logged().await;
        dispatched.map(|_| ())
    }

    /// 先等 `ready` 再做一轮；它返回假时这一轮什么也不派发，返回假。父事件只展开一次，处理器还没有登记齐就展开会漏掉它们。
    ///
    /// # Errors
    ///
    /// 同 [`Self::tick`]。
    pub async fn tick_when(&self, ready: &ReadyCheck) -> Result<bool, OutboxError> {
        if !ready().await {
            tracing::debug!("插件正在加载或变更，这一轮不派发");
            return Ok(false);
        }
        self.tick().await.map(|()| true)
    }

    /// 调度目录条目：每 30 秒执行一次、启动时立即执行（Python `outbox_dispatch` 任务），每一轮先等 `ready`。
    #[must_use]
    pub fn catalog_entry(&self, ready: ReadyCheck) -> CatalogEntry {
        let recovery = self.clone();
        let func = JobFn::asynchronous(move |_ctx| {
            let (recovery, ready) = (recovery.clone(), Arc::clone(&ready));
            async move {
                let done = recovery.tick_when(&ready).await;
                done.map(|_| ()).map_err(JobFailure::error)
            }
        });
        CatalogEntry::scheduled(
            JobSpec::new(
                OUTBOX_DISPATCH_JOB_ID,
                OUTBOX_DISPATCH_JOB_NAME,
                func,
                "outbox",
            )
            .with_recovery(JobRecoveryPolicy::DurableQueue),
            JobSchedule::Interval {
                every: SignedDuration::from_secs(OUTBOX_DISPATCH_INTERVAL_SECONDS),
                run_now: true,
            },
        )
    }
}
