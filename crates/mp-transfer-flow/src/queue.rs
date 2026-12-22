//! 整理队列（Python `app/chain/transfer/queue.py` 的 `put_to_queue`、`__enqueue_claimed_task`、
//! `__start_transfer` 执行线程与 `replay_pending` 的下游，以及 `app/application/transfer/workflow.py` 的
//! `TransferQueueService.put`）。
//!
//! 队列是进程内无界通道，`TRANSFER_THREADS` 个 tokio 任务消费；每个任务入队前已持久准入并持有租约，
//! 进程退出时内存队列丢失的任务由恢复调度（`mp-transfer` 的 [`RecoveryRuntime`]）按持久登记重新送回本队列。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use mp_transfer::error::TransferError;
use mp_transfer::planner::build_planning_input;
use mp_transfer::replay::{LegacyReplay, RecoveryRuntime, ReplaySink, TransferReplayer};
use mp_transfer::task::TransferTask;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::error::{FlowError, FlowResult};
use crate::files::{FileKey, display_name, path_text};
use crate::workflow::{FlowTask, TransferFlow, TransferRequest, normalized};

/// 队列项的准入租约：`(admission_task_id, lease_token)`。
type LeaseKey = (Option<String>, Option<String>);

/// 队列运行状态。
#[derive(Debug, Default)]
pub struct QueueState {
    sender: Mutex<Option<mpsc::UnboundedSender<FlowTask>>>,
    resident: Mutex<HashMap<FileKey, LeaseKey>>,
    closing: AtomicBool,
    workers: Mutex<Vec<JoinHandle<()>>>,
    recovery: Mutex<Option<RecoveryRuntime>>,
}

/// `_resident_task_key`：存储与规范化路径。
fn resident_key(task: &TransferTask) -> FileKey {
    let path = normalized(
        &path_text(&task.fileitem)
            .unwrap_or_default()
            .replace('\\', "/"),
    );
    let trimmed = path.trim_end_matches('/');
    (
        task.fileitem
            .storage
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "local".into()),
        if trimmed.is_empty() {
            "/".into()
        } else {
            trimmed.into()
        },
    )
}

fn lease_of(task: &TransferTask) -> LeaseKey {
    (
        task.admission_task_id().map(str::to_owned),
        task.lease_token().map(str::to_owned),
    )
}

impl TransferFlow {
    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `_enqueue_transfer_task`：送入通道并登记常驻任务与排队租约。
    fn enqueue(&self, task: FlowTask) -> FlowResult<()> {
        let key = resident_key(&task.task);
        let lease = lease_of(&task.task);
        let sender = Self::lock(&self.queue.sender).clone();
        let Some(sender) = sender else {
            return Err(FlowError::Runtime("整理队列尚未启动".into()));
        };
        sender
            .send(task)
            .map_err(|_| FlowError::Runtime("整理队列已关闭".into()))?;
        Self::lock(&self.queue.resident).insert(key, lease.clone());
        if let (Some(task_id), Some(token)) = lease {
            self.leases.mark_queued(&task_id, &token);
        }
        Ok(())
    }

    /// `_finish_queue_item`：只移除当前队列项的登记。
    fn finish_queue_item(&self, task: &TransferTask) {
        let key = resident_key(task);
        let lease = lease_of(task);
        let mut resident = Self::lock(&self.queue.resident);
        if resident.get(&key) == Some(&lease) {
            resident.remove(&key);
        }
        drop(resident);
        if let (Some(task_id), Some(token)) = lease {
            self.leases.unmark_queued(&task_id, &token);
        }
    }

    /// `__record_enqueue_failure`。
    async fn record_enqueue_failure(&self, task: &TransferTask, error: &FlowError) {
        if task.lease_token().is_some_and(|t| !t.is_empty()) {
            self.leases
                .release_task(task, Some(&error.to_string()))
                .await;
        } else if let Some(task_id) = task.admission_task_id().filter(|t| !t.is_empty())
            && let Err(record_error) = self
                .leases
                .admissions()
                .record_enqueue_failure(task_id, &error.to_string())
                .await
        {
            tracing::error!("记录整理任务入队失败原因异常：{task_id} - {record_error}");
        }
        self.wake_recovery();
    }

    /// `put_to_queue`：持久准入并取得租约后入队；已带租约的恢复任务直接入队。
    ///
    /// 返回新任务入队（或相同恢复租约已被接收）时为真；关闭或作业视图中已有同一源文件时为假。
    ///
    /// # Errors
    ///
    /// 准入冲突、数据库错误或入队失败。
    pub async fn put_to_queue(&self, mut task: FlowTask) -> FlowResult<bool> {
        if self.queue.closing.load(Ordering::SeqCst) {
            tracing::warn!("文件整理链已关闭，拒绝新的队列任务");
            return Ok(false);
        }
        if let Some(probe) = &self.deps.queue_probe {
            return Ok(probe(&task));
        }
        if task.task.lease_token().is_some_and(|t| !t.is_empty()) {
            return Box::pin(self.enqueue_claimed(task)).await;
        }
        if !self.put_to_jobview(&mut task) {
            return Ok(false);
        }
        if let Err(error) = self
            .leases
            .admit_transfer(&mut task.task, None, |t| build_planning_input(t, None))
            .await
        {
            if matches!(error, TransferError::LeaseLost(_))
                && self.claimed_by_own_recovery(&task.task).await
            {
                return Ok(true);
            }
            self.jobs.remove_task(&task.task.fileitem, false);
            return Err(error.into());
        }
        let snapshot = task.clone();
        self.register_batch_task(&task);
        if let Err(error) = self.enqueue(task) {
            self.record_enqueue_failure(&snapshot.task, &error).await;
            self.finish_batch_task(&snapshot);
            self.jobs.remove_task(&snapshot.task.fileitem, false);
            return Err(error);
        }
        Ok(true)
    }

    /// 准入与认领之间，本进程的恢复调度已认领刚登记的任务（两步之间未租用的登记对恢复扫描可见）。
    ///
    /// 有意差异：Python 此时返回“未能加入整理队列”，但任务仍由恢复调度送入同一队列执行；这里视为已接收，
    /// 作业视图登记保留给恢复入队复用。其他进程认领时仍按失败处理。
    async fn claimed_by_own_recovery(&self, task: &TransferTask) -> bool {
        let Some(task_id) = task.admission_task_id().filter(|id| !id.is_empty()) else {
            return false;
        };
        match self.leases.admissions().get_row(task_id).await {
            Ok(Some(row)) => {
                let own = row.lease_owner.as_deref() == Some(self.leases.owner_id());
                if own {
                    tracing::info!("整理任务已由本进程恢复调度接管入队：{task_id}");
                }
                own
            }
            Ok(None) => false,
            Err(error) => {
                tracing::warn!("读取整理登记失败：{task_id} - {error}");
                false
            }
        }
    }

    /// `__enqueue_claimed_task`：复用持有相同租约的常驻任务，否则重新登记并入队。
    async fn enqueue_claimed(&self, mut task: FlowTask) -> FlowResult<bool> {
        self.leases.assert_owned(&task.task)?;
        let key = resident_key(&task.task);
        if let Some(resident) = Self::lock(&self.queue.resident).get(&key).cloned() {
            return Ok(resident == lease_of(&task.task));
        }
        if !self.put_to_jobview(&mut task) {
            self.jobs.remove_task(&task.task.fileitem, false);
            if !self.put_to_jobview(&mut task) {
                return Ok(false);
            }
        }
        let snapshot = task.clone();
        self.register_batch_task(&task);
        if let Err(error) = self.enqueue(task) {
            self.record_enqueue_failure(&snapshot.task, &error).await;
            self.finish_batch_task(&snapshot);
            self.jobs.remove_task(&snapshot.task.fileitem, false);
            return Err(error);
        }
        Ok(true)
    }

    /// `remove_from_queue`：从作业视图移除源文件。
    pub fn remove_from_queue(&self, item: &mp_storage::FileItem) {
        self.jobs.remove_task(item, false);
    }

    /// `__expire_stale_transfer_tasks`：清理外部接管后失去状态心跳的运行中任务（超时按分钟，0 禁用）。
    pub fn expire_stale_tasks(&self, timeout_minutes: i64) {
        let timeout = timeout_minutes.max(0).saturating_mul(60);
        for (item, inactive) in self.jobs.expire_stale_running_tasks(timeout) {
            tracing::error!(
                "整理任务 {} 已连续 {} 分钟无状态心跳，已标记失败并从整理队列视图清理",
                crate::files::path_text(&item).unwrap_or_default(),
                inactive / 60
            );
        }
    }

    /// `TransferQueueService.list_page`：先处理失活任务，再返回受限队列窗口与总数。
    ///
    /// # Errors
    ///
    /// 页码或数量不是正数时返回提示。
    pub fn queue_page(
        &self,
        page: i64,
        count: i64,
        timeout_minutes: i64,
    ) -> Result<(Vec<serde_json::Value>, i64), String> {
        if page < 1 || count < 1 {
            return Err("队列分页参数必须为正数".into());
        }
        self.expire_stale_tasks(timeout_minutes);
        self.jobs.list_jobs_page(page, count)
    }

    /// `TransferQueueService.list`：先处理失活任务，再返回完整作业视图（完整 `GET /transfer/queue`，#51）。
    #[must_use]
    pub fn queue_list(&self, timeout_minutes: i64) -> Vec<crate::jobs::Job> {
        self.expire_stale_tasks(timeout_minutes);
        self.jobs.list_jobs()
    }

    /// 唤醒恢复调度（`__ensure_recovery_scheduler(immediate=False)`）。
    pub fn wake_recovery(&self) {
        if let Some(runtime) = Self::lock(&self.queue.recovery).as_ref() {
            runtime.wake();
        }
    }

    /// 处理一个队列项（`__start_transfer` 的循环体）。
    async fn process(&self, mut task: FlowTask) {
        if let (Some(task_id), Some(token)) = lease_of(&task.task) {
            self.leases.unmark_queued(&task_id, &token);
        }
        if let Err(error) = self
            .leases
            .claim_for_execution(&mut task.task, None, |t| build_planning_input(t, None))
            .await
        {
            if matches!(error, TransferError::LeaseLost(_)) {
                tracing::info!("跳过未取得执行租约的整理任务：{error}");
                self.leases
                    .release_task(&task.task, Some(&error.to_string()))
                    .await;
            } else {
                tracing::error!("整理任务 claim 失败，保留 durable admission：{error}");
                self.wake_recovery();
            }
            self.jobs.remove_task(&task.task.fileitem, false);
            self.finish_batch_task(&task);
            self.finish_queue_item(&task.task);
            return;
        }
        let env = match self.load_env().await {
            Ok(env) => env,
            Err(error) => {
                tracing::error!("整理队列读取配置失败：{error}");
                self.leases
                    .release_task(&task.task, Some(&error.to_string()))
                    .await;
                self.jobs.remove_task(&task.task.fileitem, false);
                self.finish_batch_task(&task);
                self.finish_queue_item(&task.task);
                return;
            }
        };
        tracing::info!("正在整理 {} ...", display_name(&task.task.fileitem));
        let (status, message, _, _, _) = Box::pin(self.run_one(&env, &mut task)).await;
        if status {
            tracing::info!("{} 整理完成", display_name(&task.task.fileitem));
        } else {
            tracing::info!("{} 整理失败：{message}", display_name(&task.task.fileitem));
        }
        self.finish_queue_item(&task.task);
    }

    /// `__start_transfer`：领取并处理队列项，直到通道关闭。
    async fn worker_loop(&self, receiver: &tokio::sync::Mutex<mpsc::UnboundedReceiver<FlowTask>>) {
        loop {
            let next = receiver.lock().await.recv().await;
            let Some(task) = next else {
                break;
            };
            if self.queue.closing.load(Ordering::SeqCst) || self.stopped.load(Ordering::SeqCst) {
                // 关闭时不再领取：释放租约、保留持久登记，下次启动由恢复调度重新入队。
                self.leases.release_task(&task.task, None).await;
                self.jobs.remove_task(&task.task.fileitem, false);
                self.finish_queue_item(&task.task);
                continue;
            }
            Box::pin(self.process(task)).await;
        }
    }

    /// 启动 `threads` 个队列 worker 与恢复调度（`__init` 与 `replay_pending` 的启动部分）。须在 tokio 运行时内调用。
    pub fn start(self: &Arc<Self>, threads: usize) {
        let (sender, receiver) = mpsc::unbounded_channel::<FlowTask>();
        *Self::lock(&self.queue.sender) = Some(sender);
        self.queue.closing.store(false, Ordering::SeqCst);
        let receiver = Arc::new(tokio::sync::Mutex::new(receiver));
        let mut workers = Self::lock(&self.queue.workers);
        for _ in 0..threads.max(1) {
            let flow = Arc::clone(self);
            let receiver = Arc::clone(&receiver);
            let handle = tokio::runtime::Handle::current();
            // 执行 future 不保证 `Send`（见 [`crate::detach`]），worker 在独立阻塞线程上驱动。
            workers.push(tokio::task::spawn_blocking(move || {
                handle.block_on(flow.worker_loop(&receiver));
            }));
        }
        drop(workers);
        let replayer = Arc::new(TransferReplayer::new(
            self.leases.clone(),
            QueueSink(Arc::clone(self)),
            threads.max(1),
        ));
        *Self::lock(&self.queue.recovery) = Some(RecoveryRuntime::spawn(replayer));
    }

    /// 停止队列：拒绝新任务、等待 worker 处理完已领取的任务、停止恢复调度并释放剩余租约（`close_workers`），
    /// 丢弃未结束的整理批次。
    pub async fn close(&self) {
        self.queue.closing.store(true, Ordering::SeqCst);
        self.stopped.store(true, Ordering::SeqCst);
        drop(Self::lock(&self.queue.sender).take());
        let workers: Vec<JoinHandle<()>> = Self::lock(&self.queue.workers).drain(..).collect();
        for worker in workers {
            if let Err(error) = worker.await {
                tracing::error!("整理队列 worker 异常结束：{error}");
            }
        }
        let recovery = Self::lock(&self.queue.recovery).take();
        if let Some(recovery) = recovery {
            recovery.close().await;
        }
        self.discard_batches();
    }

    /// 队列中尚未结束的常驻任务数。
    #[must_use]
    pub fn queued_count(&self) -> usize {
        Self::lock(&self.queue.resident).len()
    }
}

/// 恢复回放的下游：已规划或可重新规划的任务送回整理队列，无上下文的旧任务走整理入口。
#[derive(Debug, Clone)]
pub struct QueueSink(pub Arc<TransferFlow>);

impl ReplaySink for QueueSink {
    async fn queue(&self, task: TransferTask) -> bool {
        let task = FlowTask {
            task,
            download_history: None,
            transfer_batch_id: None,
            meta_restored: true,
            terminal_settled: false,
        };
        match Box::pin(self.0.put_to_queue(task)).await {
            Ok(queued) => queued,
            Err(error) => {
                tracing::error!("恢复任务加入整理队列失败：{error}");
                false
            }
        }
    }

    async fn legacy(&self, request: LegacyReplay) {
        let kwargs = request.kwargs;
        let mut transfer = TransferRequest::new(request.fileitem);
        transfer.mtype = kwargs.mtype;
        transfer.media_source = kwargs.media_source;
        transfer.media_id = kwargs.media_id;
        transfer.target_directory = kwargs.target_directory;
        transfer.target_storage = kwargs.target_storage;
        transfer.target_path = kwargs.target_path;
        transfer.transfer_type = kwargs.transfer_type;
        transfer.scrape = kwargs.scrape;
        transfer.library_type_folder = kwargs.library_type_folder;
        transfer.library_category_folder = kwargs.library_category_folder;
        transfer.downloader = kwargs.downloader;
        transfer.download_hash = kwargs.download_hash;
        transfer.manual = kwargs.manual;
        transfer.cleanup_dest_fileitem = kwargs.cleanup_dest_fileitem;
        transfer.recovery_admission = Some(request.admission);
        if let Err(error) = self.0.do_transfer(transfer, None).await {
            tracing::error!("恢复旧整理任务失败：{error}");
        }
    }
}
