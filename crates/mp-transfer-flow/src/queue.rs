//! 整理队列（Python `app/chain/transfer/queue.py` 的 `put_to_queue`、`__enqueue_claimed_task`、
//! `__start_transfer` 执行线程与 `replay_pending` 的下游，以及 `app/application/transfer/workflow.py` 的
//! `TransferQueueService.put`）。
//!
//! 队列是进程内的先进先出列表，`TRANSFER_THREADS` 个 tokio 任务消费；每个任务入队前已持久准入并持有租约，
//! 进程退出时内存队列丢失的任务由恢复调度（`mp-transfer` 的 [`RecoveryRuntime`]）按持久登记重新送回本队列。
//!
//! 等待中的任务、常驻登记与取消世代由同一把锁保护：任务要么还在等待（可以直接撤下），要么已被 worker 取走
//! （只能发停止信号）。停止整个队列（[`TransferFlow::clear_queue`]）时世代加一，正在扫描、入队或回放的批次
//! 发现世代变化后中止。

use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::FutureExt as _;
use mp_transfer::error::TransferError;
use mp_transfer::planner::build_planning_input;
use mp_transfer::replay::{LegacyReplay, RecoveryRuntime, ReplaySink, TransferReplayer};
use mp_transfer::task::TransferTask;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::error::{FlowError, FlowResult};
use crate::files::{FileKey, display_name, path_text};
use crate::workflow::{FlowTask, TransferFlow, TransferRequest, normalized};

/// 队列项的准入租约：`(admission_task_id, lease_token)`。
type LeaseKey = (Option<String>, Option<String>);

/// 已入队、尚未处理完的任务登记。
#[derive(Debug)]
struct Resident {
    lease: LeaseKey,
    /// 已被 worker 取走。
    running: bool,
    /// 源文件路径（登记停止请求用）。
    path: Option<String>,
}

/// 等待中的任务与常驻登记。
#[derive(Debug, Default)]
struct Slots {
    /// 队列已启动且未关闭。
    open: bool,
    /// 用户停止整个队列的次数（`_cancel_all_epoch`）。
    epoch: u64,
    waiting: VecDeque<FlowTask>,
    resident: HashMap<FileKey, Resident>,
}

/// 停止整个队列的结果（`clear_queue`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClearedQueue {
    /// 已取消的未开始任务数。
    pub cancelled: usize,
    /// 已发停止信号的运行中任务数。
    pub stopping: usize,
}

/// 队列运行状态。
#[derive(Debug, Default)]
pub struct QueueState {
    slots: Mutex<Slots>,
    ready: Notify,
    closing: AtomicBool,
    workers: Mutex<Vec<JoinHandle<()>>>,
    recovery: Mutex<Option<RecoveryRuntime>>,
}

/// `_resident_task_key`：存储与规范化路径。
fn resident_key(item: &mp_storage::FileItem) -> FileKey {
    let path = normalized(&path_text(item).unwrap_or_default().replace('\\', "/"));
    let trimmed = path.trim_end_matches('/');
    (
        item.storage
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

    /// `_enqueue_transfer_task`：登记常驻任务与排队租约后送入通道。
    ///
    /// 登记在先、处理完才撤销：worker 可能立刻取走任务，恢复扫描随后核对时仍要认得它，否则会释放正在用的租约。
    /// `epoch` 之后用户停止过队列时拒绝入队（[`FlowError::Interrupted`]）。
    fn enqueue(&self, task: FlowTask, epoch: u64) -> FlowResult<()> {
        let key = resident_key(&task.task.fileitem);
        let lease = lease_of(&task.task);
        {
            let mut slots = Self::lock(&self.queue.slots);
            if !slots.open {
                return Err(FlowError::Runtime("整理队列尚未启动".into()));
            }
            if slots.epoch != epoch {
                return Err(FlowError::Interrupted);
            }
            let resident = Resident {
                lease: lease.clone(),
                running: false,
                path: path_text(&task.task.fileitem),
            };
            slots.resident.insert(key, resident);
            if let (Some(task_id), Some(token)) = lease {
                self.leases.mark_queued(&task_id, &token);
            }
            slots.waiting.push_back(task);
        }
        self.queue.ready.notify_one();
        Ok(())
    }

    /// 取下一个等待中的任务并登记为运行中；队列关闭且取空后返回 `None`。
    async fn next_task(&self) -> Option<FlowTask> {
        loop {
            // 先登记等待再查看队列，两步之间入队的任务才不会漏掉通知。
            let mut ready = std::pin::pin!(self.queue.ready.notified());
            ready.as_mut().enable();
            {
                let mut slots = Self::lock(&self.queue.slots);
                if let Some(task) = slots.waiting.pop_front() {
                    let key = resident_key(&task.task.fileitem);
                    if let Some(resident) = slots.resident.get_mut(&key) {
                        resident.running = true;
                    }
                    return Some(task);
                }
                if !slots.open {
                    return None;
                }
            }
            ready.await;
        }
    }

    /// `_finish_queue_item`：只移除当前队列项的登记。
    ///
    /// 没有用上的停止请求一并清掉：任务已经结束，留着会让同一文件下次整理一开始就被取消。
    fn finish_queue_item(&self, task: &TransferTask) {
        let key = resident_key(&task.fileitem);
        let lease = lease_of(task);
        let mut slots = Self::lock(&self.queue.slots);
        let finished = if slots.resident.get(&key).is_some_and(|r| r.lease == lease) {
            slots.resident.remove(&key)
        } else {
            None
        };
        drop(slots);
        if let Some(path) = finished.filter(|r| r.running).and_then(|r| r.path) {
            self.deps.storage.stops().clear(path.as_ref());
        }
        if let (Some(task_id), Some(token)) = lease {
            self.leases.unmark_queued(&task_id, &token);
        }
    }

    /// 当前取消世代。
    pub(crate) fn cancel_epoch(&self) -> u64 {
        Self::lock(&self.queue.slots).epoch
    }

    /// 收口从队列撤下的任务：放弃租约镜像、移出作业视图并结束批次登记。
    fn discard_queued(&self, task: &FlowTask) {
        if let (Some(task_id), Some(token)) = lease_of(&task.task) {
            self.leases.forget(&task_id, &token);
        }
        self.jobs.remove_task(&task.task.fileitem, false);
        self.finish_batch_task(task);
    }

    /// 放弃已删除登记的租约镜像：对应任务若还在准备入队或刚开始执行，会因租约失效而停下。
    fn forget_cancelled(&self, cancelled: &[(String, Option<String>)]) {
        for (task_id, token) in cancelled {
            if let Some(token) = token {
                self.leases.forget(task_id, token);
            }
        }
    }

    /// `_cancel_unstarted_admission_by_key`：删除源文件的未开始登记，失败只记日志。
    async fn cancel_admission(&self, item: &mp_storage::FileItem) {
        let (storage, path) = resident_key(item);
        match self
            .leases
            .admissions()
            .cancel_unstarted_by_identity(&storage, &path, self.leases.owner_id())
            .await
        {
            Ok(cancelled) => self.forget_cancelled(&cancelled),
            Err(error) => tracing::error!("取消持久待整理任务失败：{storage}:{path} - {error}"),
        }
    }

    /// 入队前用户停止了队列：撤销刚做的登记。
    async fn withdraw(&self, task: &FlowTask) {
        self.discard_queued(task);
        self.cancel_admission(&task.task.fileitem).await;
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
    pub async fn put_to_queue(&self, task: FlowTask) -> FlowResult<bool> {
        let epoch = self.cancel_epoch();
        Box::pin(self.put_to_queue_at(task, epoch)).await
    }

    /// [`Self::put_to_queue`]；`epoch` 是整理请求开始时的取消世代，之后用户停止过队列时返回
    /// [`FlowError::Interrupted`]。
    pub(crate) async fn put_to_queue_at(&self, mut task: FlowTask, epoch: u64) -> FlowResult<bool> {
        if self.queue.closing.load(Ordering::SeqCst) {
            tracing::warn!("文件整理链已关闭，拒绝新的队列任务");
            return Ok(false);
        }
        if let Some(probe) = &self.deps.queue_probe {
            return Ok(probe(&task));
        }
        if task.task.lease_token().is_some_and(|t| !t.is_empty()) {
            return Box::pin(self.enqueue_claimed(task, epoch)).await;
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
        if let Err(error) = self.enqueue(task, epoch) {
            if matches!(error, FlowError::Interrupted) {
                self.withdraw(&snapshot).await;
                return Err(error);
            }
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
    async fn enqueue_claimed(&self, mut task: FlowTask, epoch: u64) -> FlowResult<bool> {
        self.leases.assert_owned(&task.task)?;
        let key = resident_key(&task.task.fileitem);
        if let Some(resident) = Self::lock(&self.queue.slots).resident.get(&key) {
            return Ok(resident.lease == lease_of(&task.task));
        }
        if !self.put_to_jobview(&mut task) {
            self.jobs.remove_task(&task.task.fileitem, false);
            if !self.put_to_jobview(&mut task) {
                return Ok(false);
            }
        }
        let snapshot = task.clone();
        self.register_batch_task(&task);
        if let Err(error) = self.enqueue(task, epoch) {
            if matches!(error, FlowError::Interrupted) {
                self.withdraw(&snapshot).await;
                return Err(error);
            }
            self.record_enqueue_failure(&snapshot.task, &error).await;
            self.finish_batch_task(&snapshot);
            self.jobs.remove_task(&snapshot.task.fileitem, false);
            return Err(error);
        }
        Ok(true)
    }

    /// `remove_from_queue`：从作业视图移除源文件，撤下还在等待的任务并删除未开始的持久登记。
    ///
    /// 正在执行的任务另发停止请求；没在执行的不发，否则没人取走，同一文件下次整理一开始就会被取消。
    ///
    /// 返回任务是否在开始之前就已撤下。
    pub async fn remove_from_queue(&self, item: &mp_storage::FileItem) -> bool {
        let shown = self.jobs.remove_task(item, false);
        let mut running = shown.is_some_and(|task| task.state == "running");
        if path_text(item).is_none_or(|path| path.is_empty()) {
            return false;
        }
        let key = resident_key(item);
        let waiting = {
            let mut slots = Self::lock(&self.queue.slots);
            let position = slots
                .waiting
                .iter()
                .position(|task| resident_key(&task.task.fileitem) == key);
            let task = position.and_then(|position| slots.waiting.remove(position));
            if task.is_some() {
                slots.resident.remove(&key);
            }
            running |= slots.resident.get(&key).is_some_and(|r| r.running);
            if running && let Some(path) = &item.path {
                self.deps.storage.stops().stop_transfer(path);
            }
            task
        };
        if let Some(task) = &waiting {
            self.discard_queued(task);
        }
        self.cancel_admission(item).await;
        waiting.is_some()
    }

    /// `clear_queue`：停止整个整理队列。
    ///
    /// - 世代加一，正在扫描、入队或回放的批次随即中止；
    /// - 撤下全部等待中的任务，并删除数据库里还没开始的登记（包括重启后等待恢复的）；
    /// - 向 worker 正在处理的任务发停止信号。
    ///
    /// 已进入执行步骤、等待结算或人工复核的登记保留：它们可能已经动过文件，需要继续收尾或由人判断。
    ///
    /// 有意差异：正在处理、但还没进入执行步骤的任务，登记同样被删除，只计入 `stopping`；Python 会在两个数里
    /// 各算一次。
    ///
    /// # Errors
    ///
    /// 数据库错误；此时内存队列已经清空，停止信号也已发出。
    pub async fn clear_queue(&self) -> FlowResult<ClearedQueue> {
        let (drained, running) = {
            let mut slots = Self::lock(&self.queue.slots);
            slots.epoch += 1;
            let drained = std::mem::take(&mut slots.waiting);
            slots.resident.retain(|_, resident| resident.running);
            // 在锁内登记停止请求：任务结束时先撤登记再清理请求，不会留下多余的。
            for path in slots.resident.values().filter_map(|r| r.path.as_ref()) {
                self.deps.storage.stops().stop_transfer(path);
            }
            let running: HashMap<FileKey, LeaseKey> = slots
                .resident
                .iter()
                .map(|(key, resident)| (key.clone(), resident.lease.clone()))
                .collect();
            (drained, running)
        };
        let removed = self
            .jobs
            .clear_non_running_tasks(|item| running.contains_key(&resident_key(item)));
        for task in &drained {
            self.discard_queued(task);
        }
        let deleted = self
            .leases
            .admissions()
            .cancel_all_unstarted(self.leases.owner_id())
            .await?;
        self.forget_cancelled(&deleted);
        // 撤下与删除登记之间又入队的任务，登记已经没有了，一并撤下。
        let late: Vec<FlowTask> = {
            let mut slots = Self::lock(&self.queue.slots);
            let (late, kept) = std::mem::take(&mut slots.waiting)
                .into_iter()
                .partition(|task| {
                    deleted
                        .iter()
                        .any(|(id, _)| lease_of(&task.task).0.as_ref() == Some(id))
                });
            slots.waiting = kept;
            for task in &late {
                slots.resident.remove(&resident_key(&task.task.fileitem));
            }
            Vec::from(late)
        };
        for task in &late {
            self.discard_queued(task);
        }
        let deleted = deleted
            .iter()
            .filter(|(id, _)| {
                !running
                    .values()
                    .any(|(task_id, _)| task_id.as_ref() == Some(id))
            })
            .count();
        let cleared = ClearedQueue {
            cancelled: drained.len().max(deleted).max(removed),
            stopping: running.len(),
        };
        tracing::info!(
            "已停止整理队列：取消 {} 个待整理任务，向 {} 个运行中任务发送停止信号",
            cleared.cancelled,
            cleared.stopping
        );
        Ok(cleared)
    }

    /// `count_unclaimed_pending_tasks`：数据库里还没载入内存队列的未开始任务数，查询失败时为 0。
    pub async fn unclaimed_pending(&self) -> i64 {
        match self.leases.admissions().count_unclaimed_unstarted().await {
            Ok(count) => count,
            Err(error) => {
                tracing::debug!("统计未认领持久待整理任务失败：{error}");
                0
            }
        }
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
    async fn process(&self, task: &mut FlowTask) {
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
            self.finish_batch_task(task);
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
                self.finish_batch_task(task);
                self.finish_queue_item(&task.task);
                return;
            }
        };
        tracing::info!("正在整理 {} ...", display_name(&task.task.fileitem));
        let (status, message, _, _, _) = Box::pin(self.run_one(&env, task)).await;
        if status {
            tracing::info!("{} 整理完成", display_name(&task.task.fileitem));
        } else {
            tracing::info!("{} 整理失败：{message}", display_name(&task.task.fileitem));
        }
        self.finish_queue_item(&task.task);
    }

    /// 处理途中程序异常（panic）后的收口：释放租约并暂缓恢复，其余任务照常处理，稍后由恢复调度再试这一个。
    async fn recover_from_panic(&self, task: &FlowTask, panic: &(dyn Any + Send)) {
        let reason = panic
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("未知原因");
        tracing::error!(
            "整理 {} 时程序异常，稍后重试，其余文件继续整理：{reason}",
            display_name(&task.task.fileitem)
        );
        if let Some(task_id) = task.task.admission_task_id() {
            self.leases.postpone(task_id);
        }
        self.leases
            .release_task(&task.task, Some(&format!("整理时程序异常：{reason}")))
            .await;
        self.jobs.finish_execution(&task.task.fileitem);
        self.jobs.remove_task(&task.task.fileitem, false);
        self.finish_batch_task(task);
        self.finish_queue_item(&task.task);
    }

    /// `__start_transfer`：领取并处理队列项，直到通道关闭。
    async fn worker_loop(&self) {
        while let Some(mut task) = self.next_task().await {
            if self.queue.closing.load(Ordering::SeqCst) || self.stopped.load(Ordering::SeqCst) {
                // 关闭时不再领取：释放租约、保留持久登记，下次启动由恢复调度重新入队。
                self.leases.release_task(&task.task, None).await;
                self.jobs.remove_task(&task.task.fileitem, false);
                self.finish_queue_item(&task.task);
                continue;
            }
            // 一个文件触发的程序异常不能让 worker 退出，否则之后的任务一直排队却没人处理。
            let work = AssertUnwindSafe(Box::pin(self.process(&mut task))).catch_unwind();
            if let Err(panic) = work.await {
                self.recover_from_panic(&task, panic.as_ref()).await;
            }
        }
    }

    /// 启动 `threads` 个队列 worker 与恢复调度（`__init` 与 `replay_pending` 的启动部分）。须在 tokio 运行时内调用。
    pub fn start(self: &Arc<Self>, threads: usize) {
        Self::lock(&self.queue.slots).open = true;
        self.queue.closing.store(false, Ordering::SeqCst);
        let mut workers = Self::lock(&self.queue.workers);
        for _ in 0..threads.max(1) {
            let flow = Arc::clone(self);
            let handle = tokio::runtime::Handle::current();
            // 执行 future 不保证 `Send`（见 [`crate::detach`]），worker 在独立阻塞线程上驱动。
            workers.push(tokio::task::spawn_blocking(move || {
                handle.block_on(flow.worker_loop());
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
        Self::lock(&self.queue.slots).open = false;
        self.queue.ready.notify_waiters();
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
        Self::lock(&self.queue.slots).resident.len()
    }
}

/// 恢复回放的下游：已规划或可重新规划的任务送回整理队列，无上下文的旧任务走整理入口。
#[derive(Debug, Clone)]
pub struct QueueSink(pub Arc<TransferFlow>);

impl ReplaySink for QueueSink {
    fn cancel_epoch(&self) -> u64 {
        self.0.cancel_epoch()
    }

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
