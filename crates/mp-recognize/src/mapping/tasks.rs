//! 映射用的后台任务登记：请求断开不影响任务，停机时统一取消。

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::task::JoinSet;

/// 后台任务集合；停止后不再接受新任务。克隆共享同一集合。
#[derive(Debug, Clone)]
pub struct BackgroundTasks {
    tasks: Arc<Mutex<Option<JoinSet<()>>>>,
}

impl Default for BackgroundTasks {
    fn default() -> Self {
        Self {
            tasks: Arc::new(Mutex::new(Some(JoinSet::new()))),
        }
    }
}

impl BackgroundTasks {
    /// 登记并启动任务；已停止时丢弃任务并返回 `false`。须在 tokio 运行时内调用。
    pub fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) -> bool {
        let mut guard = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(tasks) = guard.as_mut() else {
            return false;
        };
        // 顺带回收已结束的任务，集合大小只取决于在途任务数。
        while tasks.try_join_next().is_some() {}
        tasks.spawn(task);
        true
    }

    /// 是否没有在途任务（已停止时为 `true`）。
    #[must_use]
    pub fn is_idle(&self) -> bool {
        let mut guard = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        guard.as_mut().is_none_or(|tasks| {
            while tasks.try_join_next().is_some() {}
            tasks.is_empty()
        })
    }

    /// 停止接受新任务并取消在途任务，不等待。
    pub fn close(&self) {
        let tasks = self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut tasks) = tasks {
            tasks.abort_all();
        }
    }
}
