//! 插件变更的准入：同一时刻只做一个变更，忙时立即拒绝并说明正在做什么（Python `PluginMutationAdmission`）。

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::scope::lock;

/// 变更没有获准执行。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}，拒绝{operation}")]
pub struct Rejected {
    reason: String,
    operation: String,
}

#[derive(Clone)]
struct Holder {
    operation: String,
    plugin_id: Option<String>,
    hook: Option<&'static str>,
    started: Instant,
    hook_started: Instant,
}

#[derive(Default)]
struct State {
    sealed: bool,
    holder: Option<Holder>,
}

#[derive(Default)]
pub(crate) struct Admission {
    state: Mutex<State>,
    released: Notify,
}

/// 执行权，丢弃时释放。
pub(crate) struct Lease(Arc<Admission>);

impl fmt::Debug for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Lease")
    }
}

impl Lease {
    /// 记录正在处理的插件与步骤，供运行时摘要与拒绝说明使用。
    pub(crate) fn step(&self, plugin_id: &str, hook: &'static str) {
        if let Some(holder) = &mut lock(&self.0.state).holder {
            holder.plugin_id = Some(plugin_id.to_owned());
            holder.hook = Some(hook);
            holder.hook_started = Instant::now();
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        lock(&self.0.state).holder = None;
        self.0.released.notify_waiters();
    }
}

impl Admission {
    pub(crate) fn begin(self: &Arc<Self>, operation: &str) -> Result<Lease, Rejected> {
        let rejected = |reason: String| Rejected {
            reason,
            operation: operation.to_owned(),
        };
        let mut state = lock(&self.state);
        if state.sealed {
            return Err(rejected("插件运行时已进入停机阶段".to_owned()));
        }
        if let Some(holder) = &state.holder {
            return Err(rejected(format!(
                "插件变更正忙：{} {} 已执行 {:.2} 秒",
                holder.plugin_id.as_deref().unwrap_or(&holder.operation),
                holder.hook.unwrap_or(&holder.operation),
                holder.started.elapsed().as_secs_f64(),
            )));
        }
        let now = Instant::now();
        state.holder = Some(Holder {
            operation: operation.to_owned(),
            plugin_id: None,
            hook: None,
            started: now,
            hook_started: now,
        });
        Ok(Lease(Arc::clone(self)))
    }

    /// 等到可以执行；停机后返回错误。只给后台任务用，接口忙时直接拒绝。
    pub(crate) async fn wait(self: &Arc<Self>, operation: &str) -> Result<Lease, Rejected> {
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            match self.begin(operation) {
                Err(_) if !lock(&self.state).sealed => released.await,
                result => return result,
            }
        }
    }

    /// 不再接受新的变更，并最多等待 `timeout` 让正在做的结束。
    pub(crate) async fn seal(&self, timeout: Duration) -> bool {
        lock(&self.state).sealed = true;
        self.released.notify_waiters();
        tokio::time::timeout(timeout, self.idle()).await.is_ok()
    }

    /// 有没有正在做的变更。
    pub(crate) fn busy(&self) -> bool {
        lock(&self.state).holder.is_some()
    }

    /// 等到没有正在做的变更。
    pub(crate) async fn idle(&self) {
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if lock(&self.state).holder.is_none() {
                return;
            }
            released.await;
        }
    }

    /// 正在执行的变更，形状同 Python `PluginLifecycleActivity`。
    pub(crate) fn activity(&self) -> Value {
        let state = lock(&self.state);
        state.holder.as_ref().map_or(Value::Null, |holder| {
            json!({
                "operation": holder.operation,
                "plugin_id": holder.plugin_id,
                "hook": holder.hook,
                "elapsed_seconds": holder.started.elapsed().as_secs_f64(),
                "hook_elapsed_seconds": if holder.hook.is_some() {
                    holder.hook_started.elapsed().as_secs_f64()
                } else {
                    0.0
                },
            })
        })
    }
}
