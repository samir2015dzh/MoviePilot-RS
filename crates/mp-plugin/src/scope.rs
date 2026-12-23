//! 一个插件实例的任务范围：它的全部代码都在这里执行，停用后不会留下还在运行的任务。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{Notify, watch};
use tokio::task::{AbortHandle, JoinHandle};
use tracing::{Instrument, Span, error, info_span};

use crate::plugin::{PluginError, PluginResult};

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Tasks {
    closed: bool,
    next: u64,
    /// 句柄在任务启动后才填上。
    running: HashMap<u64, Option<AbortHandle>>,
}

pub(crate) struct TaskScope {
    instance_id: String,
    stopping: watch::Sender<bool>,
    tasks: Mutex<Tasks>,
    idle: Notify,
    /// 同名的延迟任务排队执行。
    queues: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// 任务结束、出错或被取消时都会登记完成。
struct Finished {
    scope: Arc<TaskScope>,
    id: u64,
}

impl Drop for Finished {
    fn drop(&mut self) {
        lock(&self.scope.tasks).running.remove(&self.id);
        self.scope.idle.notify_waiters();
    }
}

/// 等待方放弃时取消任务，例如定时任务超时或停机。
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl TaskScope {
    pub(crate) fn new(instance_id: &str) -> Arc<Self> {
        Arc::new(Self {
            instance_id: instance_id.to_owned(),
            stopping: watch::channel(false).0,
            tasks: Mutex::default(),
            idle: Notify::new(),
            queues: Mutex::default(),
        })
    }

    /// 插件日志的归属：写进 `plugins/<小写标识>.log`，级别按实例。
    pub(crate) fn span(&self) -> Span {
        plugin_span(&self.instance_id)
    }

    pub(crate) fn stop_signal(&self) -> watch::Receiver<bool> {
        self.stopping.subscribe()
    }

    pub(crate) fn queue(&self, name: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(lock(&self.queues).entry(name.to_owned()).or_default())
    }

    /// 启动一个任务；实例已停止时返回 `None`。
    pub(crate) fn spawn<T, F>(self: &Arc<Self>, future: F) -> Option<JoinHandle<T>>
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        let id = {
            let mut tasks = lock(&self.tasks);
            if tasks.closed {
                return None;
            }
            tasks.next += 1;
            let id = tasks.next;
            tasks.running.insert(id, None);
            id
        };
        let finished = Finished {
            scope: Arc::clone(self),
            id,
        };
        let handle = tokio::spawn(
            async move {
                let _finished = finished;
                future.await
            }
            .instrument(self.span()),
        );
        if let Some(slot) = lock(&self.tasks).running.get_mut(&id) {
            *slot = Some(handle.abort_handle());
        }
        Some(handle)
    }

    /// 执行插件的一段代码并等待结果；崩溃转成错误，不会传给调用方。
    pub(crate) async fn call<T, F>(self: &Arc<Self>, what: &str, future: F) -> PluginResult<T>
    where
        T: Send + 'static,
        F: Future<Output = PluginResult<T>> + Send + 'static,
    {
        let Some(handle) = self.spawn(future) else {
            return Err(PluginError::new("插件已停止"));
        };
        let mut handle = AbortOnDrop(handle);
        match (&mut handle.0).await {
            Ok(result) => result,
            Err(join) if join.is_cancelled() => Err(PluginError::new("插件已停止")),
            // 崩溃信息可能带着插件正在处理的内容，不写进日志与应答。
            Err(_) => {
                self.span()
                    .in_scope(|| error!("插件 {} {what}时发生内部错误", self.instance_id));
                Err(PluginError::new("内部错误"))
            }
        }
    }

    /// 发出停止信号，最多等待 `grace` 让任务收尾，然后取消剩下的。
    pub(crate) async fn close(&self, grace: Duration) {
        lock(&self.tasks).closed = true;
        self.stopping.send_replace(true);
        if tokio::time::timeout(grace, self.wait_idle()).await.is_ok() {
            return;
        }
        for task in lock(&self.tasks).running.values().flatten() {
            task.abort();
        }
        // 取消在下一个等待点生效；占着线程不让出的任务只能等它自己结束。
        let _ = tokio::time::timeout(Duration::from_secs(1), self.wait_idle()).await;
    }

    async fn wait_idle(&self) {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if lock(&self.tasks).running.is_empty() {
                return;
            }
            notified.await;
        }
    }
}

pub(crate) fn plugin_span(instance_id: &str) -> Span {
    let file = instance_id.to_lowercase();
    info_span!(
        "plugin",
        plugin = file.as_str(),
        plugin_instance = instance_id
    )
}
