//! 一次任务执行的所有权：取消、时限、任务租约与提交前核验（Python `SubscriptionExecutionContext`）。
//!
//! 执行期间 [`Execution::watch`] 定期续租并读取取消标记。租约一旦不属于本执行者（进程被挂起超过租约时长后任务已由
//! 别处接手），后续不再请求站点、写检查点、提交下载或收口任务。
//!
//! 与 Python 的差异：Python 不续租，超过 900 秒的搜索会被别处重复认领；提交下载前也不核对租约与订阅的当前状态。

use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use mp_download::submission::{BoxFuture, DownloadContext, SubscriptionGovernance};
use mp_search::ports::StopFlag;
use mp_subscribe::model::SubscriptionSnapshot;
use mp_subscribe::policy::candidate_contract_changed;
use mp_subscribe::repository;
use mp_subscribe::round::{ActivityResource, ActivityRun};
use mp_subscribe_queue::admission::ExecutionLease;
use mp_subscribe_queue::budget::BudgetHost;
use mp_subscribe_queue::model::TaskSnapshot;
use mp_subscribe_queue::observability::{DownloadProgress, StopCause};
use mp_subscribe_queue::queue::{SearchQueue, TASK_LEASE_SECONDS};
use mp_subscribe_queue::session::SessionSnapshot;
use mp_subscribe_queue::{QueueResult, SessionStore};
use sqlx::PgPool;

use crate::error::{SearchFailure, SearchOutcome};

/// 订阅执行权的有效秒数，超过后在下一个安全点停止。
pub(crate) const EXECUTION_TTL_SECONDS: f64 = 7200.0;
/// 读取取消标记的间隔。
const WATCH_INTERVAL: Duration = Duration::from_secs(5);
/// 检查停止标志的间隔。
const HALT_POLL: Duration = Duration::from_millis(200);
/// 每隔几次读取续租一次；远小于租约时长，偶尔失败也来得及重试。
const RENEW_EVERY: u32 = 12;

/// 用户发起或指定目标的搜索，允许对暂停的订阅执行一次。
pub(crate) fn is_foreground(source: &str) -> bool {
    matches!(source, "manual" | "targeted")
}

/// 一次任务执行。
pub(crate) struct Execution {
    pool: PgPool,
    queue: SearchQueue,
    sessions: SessionStore,
    task: TaskSnapshot,
    lease_token: String,
    admission: ExecutionLease,
    stop: StopFlag,
    /// 租约已不属于本执行者
    lost: AtomicBool,
    /// 最近一次读到的停止条件，供不能等待的检查使用
    halted: AtomicBool,
    progress: Mutex<DownloadProgress>,
    result_message: Mutex<Option<String>>,
}

impl std::fmt::Debug for Execution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Execution")
            .field("task_id", &self.task.task_id)
            .field("lost", &self.lost)
            .finish_non_exhaustive()
    }
}

impl Execution {
    /// 为已认领的任务建立执行。
    pub(crate) fn new(
        pool: PgPool,
        (queue, sessions): (SearchQueue, SessionStore),
        (task, lease_token): (TaskSnapshot, String),
        admission: ExecutionLease,
        stop: StopFlag,
    ) -> Self {
        Self {
            pool,
            queue,
            sessions,
            task,
            lease_token,
            admission,
            stop,
            lost: AtomicBool::new(false),
            halted: AtomicBool::new(false),
            progress: Mutex::default(),
            result_message: Mutex::default(),
        }
    }

    pub(crate) fn lease_token(&self) -> &str {
        &self.lease_token
    }

    pub(crate) const fn task(&self) -> &TaskSnapshot {
        &self.task
    }

    /// 是否允许为暂停的订阅搜索并提交下载。
    pub(crate) fn allow_paused(&self) -> bool {
        is_foreground(&self.task.source)
    }

    pub(crate) fn is_lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    pub(crate) fn is_expired(&self) -> bool {
        self.admission.is_expired()
    }

    /// 释放订阅执行权；已释放过时为 `false`。
    pub(crate) fn release_admission(&self) -> bool {
        self.admission.release()
    }

    fn mark_lost(&self) {
        if !self.lost.swap(true, Ordering::SeqCst) {
            tracing::warn!("本轮搜索任务已由其他执行者接手，停止处理");
        }
    }

    pub(crate) fn progress(&self) -> DownloadProgress {
        *self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn update_progress(&self, change: impl FnOnce(&mut DownloadProgress)) {
        change(&mut self.progress.lock().unwrap_or_else(PoisonError::into_inner));
    }

    pub(crate) fn result_message(&self) -> Option<String> {
        let message = self.result_message.lock();
        message.unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub(crate) fn set_result_message(&self, message: Option<String>) {
        *self
            .result_message
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = message;
    }

    async fn subscription(&self) -> SearchOutcome<Option<SubscriptionSnapshot>> {
        let mut conn = self.pool.acquire().await?;
        Ok(repository::get(&mut conn, self.task.subscription_id).await?)
    }

    /// 是否已取消、停机，或自动搜索的订阅已暂停、删除；先核对任务仍由本执行者持有。
    pub(crate) async fn is_cancel_requested(&self) -> SearchOutcome<bool> {
        if self.is_lost() {
            return Err(SearchFailure::LostLease);
        }
        let cancelled = self.stop.is_stopped()
            || self.queue.is_cancel_requested(&self.task.task_id).await?
            || (!self.allow_paused()
                && self
                    .subscription()
                    .await?
                    .is_none_or(|current| current.state == "S"));
        let held = self.queue.get_task(&self.task.task_id).await?;
        if held.is_none_or(|task| task.lease_token.as_ref() != Some(&self.lease_token)) {
            self.mark_lost();
            return Err(SearchFailure::LostLease);
        }
        self.halted.store(cancelled, Ordering::SeqCst);
        Ok(cancelled)
    }

    /// 是否应在安全边界停止，包括超过执行时限。
    pub(crate) async fn should_stop(&self) -> SearchOutcome<bool> {
        Ok(self.is_cancel_requested().await? || self.is_expired())
    }

    /// 等到服务开始停机。
    pub(crate) async fn halted(&self) {
        while !self.stop.is_stopped() {
            tokio::time::sleep(HALT_POLL).await;
        }
    }

    /// 仍可继续；取消先于超时。
    pub(crate) async fn ensure_active(&self) -> SearchOutcome<()> {
        if self.is_cancel_requested().await? {
            return Err(SearchFailure::Cancelled);
        }
        if self.is_expired() {
            return Err(SearchFailure::Expired);
        }
        Ok(())
    }

    /// 正常返回后遇到的停止条件。
    pub(crate) async fn stop_cause(&self) -> SearchOutcome<Option<StopCause>> {
        let stopped = self.stop.is_stopped();
        let cancelled = self.is_cancel_requested().await?;
        Ok(StopCause::decide(
            self.is_expired(),
            stopped,
            cancelled && !stopped,
        ))
    }

    /// 报告用户可见的阶段；失败只记日志。
    pub(crate) async fn report_phase(&self, phase: &str, site_id: Option<i64>) {
        tracing::debug!(
            "执行阶段：{phase}，当前站点：{}",
            site_id.map_or_else(|| "-".to_owned(), |id| id.to_string())
        );
        let update =
            self.queue
                .update_task_phase(&self.task.task_id, &self.lease_token, phase, site_id);
        match update.await {
            Ok(true) => {}
            Ok(false) => self.mark_lost(),
            Err(error) => tracing::warn!("搜索阶段更新失败：{error}"),
        }
    }

    /// 续租；任务已不属于本执行者时为 `false`。
    async fn renew(&self) -> QueueResult<bool> {
        let renewed = self
            .queue
            .renew_task(&self.task.task_id, &self.lease_token, TASK_LEASE_SECONDS)
            .await?;
        if !renewed {
            self.mark_lost();
        }
        Ok(renewed)
    }

    /// 与搜索并行，定期续租和读取取消标记；不会返回。数据库暂时出错时保留原结论，下次再试。
    pub(crate) async fn watch(&self) -> Infallible {
        let mut round = 0_u32;
        loop {
            tokio::time::sleep(WATCH_INTERVAL).await;
            round = round.wrapping_add(1);
            if self.is_lost() {
                continue;
            }
            if round.is_multiple_of(RENEW_EVERY)
                && let Err(error) = self.renew().await
            {
                tracing::warn!("搜索任务续租失败，稍后重试：{error}");
            }
            if let Err(error @ SearchFailure::Queue(_)) = self.is_cancel_requested().await {
                tracing::debug!("搜索取消标记读取失败，稍后重试：{error}");
            }
        }
    }

    /// 已保存的检查点。
    pub(crate) async fn load_session(&self) -> SearchOutcome<Option<SessionSnapshot>> {
        Ok(self.sessions.get(&self.task.task_id).await?)
    }

    async fn write_session(
        &self,
        current: Option<&SessionSnapshot>,
        payload: &str,
    ) -> QueueResult<Option<SessionSnapshot>> {
        let lease = Some(self.lease_token.as_str());
        match current {
            Some(current) => self.sessions.save(current, payload, lease).await,
            None => {
                let task_id = &self.task.task_id;
                self.sessions.create(task_id, payload, lease).await
            }
        }
    }

    /// 写入检查点。
    ///
    /// 被拒绝时分清原因：已请求取消为 [`SearchFailure::Cancelled`]；租约只是过期而没有被别人认领时续租后再写一次；
    /// 其余为 [`SearchFailure::LostLease`]。
    pub(crate) async fn save_session(
        &self,
        current: Option<&SessionSnapshot>,
        payload: &str,
    ) -> SearchOutcome<SessionSnapshot> {
        if self.is_lost() {
            return Err(SearchFailure::LostLease);
        }
        if let Some(saved) = self.write_session(current, payload).await? {
            return Ok(saved);
        }
        if self.queue.is_cancel_requested(&self.task.task_id).await? {
            return Err(SearchFailure::Cancelled);
        }
        if self.renew().await?
            && let Some(saved) = self.write_session(current, payload).await?
        {
            return Ok(saved);
        }
        self.mark_lost();
        Err(SearchFailure::LostLease)
    }

    /// 本轮结束后删除检查点；租约已失效时保留给接手者。
    pub(crate) async fn clear_session(&self, current: &SessionSnapshot) -> SearchOutcome<()> {
        self.sessions
            .delete(current, Some(self.lease_token.as_str()))
            .await?;
        Ok(())
    }

    /// 添加下载前的最后一次核验：续租成功、没有取消或超时，订阅仍在且没有被暂停或修改。
    async fn may_submit(&self, prepared: &SubscriptionSnapshot) -> SearchOutcome<bool> {
        if !self.renew().await? {
            return Err(SearchFailure::LostLease);
        }
        self.ensure_active().await?;
        let Some(current) = self.subscription().await? else {
            tracing::info!("订阅 {} 已删除，不再提交下载", prepared.id);
            return Ok(false);
        };
        if current.state == "S" && !self.allow_paused() {
            tracing::info!("订阅 {} 已暂停，不再提交下载", current.name);
            return Ok(false);
        }
        if candidate_contract_changed(prepared, &current) {
            tracing::info!(
                "订阅 {} 的筛选或媒体身份已变化，不再提交旧候选",
                current.name
            );
            return Ok(false);
        }
        Ok(true)
    }
}

impl BudgetHost for Execution {
    fn should_stop(&self) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async move {
            match self.should_stop().await {
                Ok(stop) => Ok(stop),
                Err(SearchFailure::LostLease) => Ok(true),
                Err(error) => Err(error.to_string()),
            }
        })
    }

    fn report_phase<'a>(
        &'a self,
        phase: &'a str,
        site_id: Option<i64>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.report_phase(phase, site_id).await;
            Ok(())
        })
    }
}

/// 一批提交的治理：把结论写入活动，并在添加下载前核验。
pub(crate) struct Submission<'a> {
    pub execution: &'a Execution,
    pub run: &'a ActivityRun,
    /// 准备候选时的订阅
    pub prepared: &'a SubscriptionSnapshot,
    /// 核验没有通过，本批其余候选也不再提交
    refused: AtomicBool,
}

impl<'a> Submission<'a> {
    pub(crate) const fn new(
        execution: &'a Execution,
        run: &'a ActivityRun,
        prepared: &'a SubscriptionSnapshot,
    ) -> Self {
        Self {
            execution,
            run,
            prepared,
            refused: AtomicBool::new(false),
        }
    }
}

/// 把一个候选的结论写入活动。
pub(crate) fn record(
    run: &ActivityRun,
    context: &DownloadContext,
    decision: &str,
    reason: Option<&str>,
) {
    let Some(torrent) = &context.torrent else {
        return;
    };
    let mut resource = ActivityResource::from(torrent);
    resource.download.clone_from(&context.subscription_download);
    run.resource(&resource, decision, reason);
}

impl SubscriptionGovernance for Submission<'_> {
    fn report(&self, context: &DownloadContext, decision: &str, reason: Option<&str>) {
        let reason = reason.map(mp_subscribe::redact);
        record(self.run, context, decision, reason.as_deref());
    }

    fn cancelled(&self) -> bool {
        self.refused.load(Ordering::SeqCst)
            || self.execution.is_lost()
            || self.execution.halted.load(Ordering::SeqCst)
            || self.execution.stop.is_stopped()
            || self.execution.is_expired()
    }

    fn authorize(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let allowed = self.execution.may_submit(self.prepared).await;
            let allowed = allowed.unwrap_or_else(|error| {
                tracing::info!("本轮不再提交下载：{error}");
                false
            });
            if allowed {
                self.execution.report_phase("submitting", None).await;
            } else {
                self.refused.store(true, Ordering::SeqCst);
            }
            allowed
        })
    }

    fn mark_started(&self) {
        self.execution
            .update_progress(|progress| progress.started = true);
    }
}
