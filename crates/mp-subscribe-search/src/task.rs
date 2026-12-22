//! 执行一条已认领的任务并收口（Python `SubscriptionSearchTaskRunner`）。
//!
//! 与 Python 的差异：租约已被别处接手时只停止自己，不改任务、不重置订阅状态；任务说明与日志里的错误隐去地址。

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt as _;
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use mp_search::ports::SiteBudget;
use mp_subscribe::metadata::CheckHost;
use mp_subscribe::model::SubscriptionSnapshot;
use mp_subscribe::round::ActivityService;
use mp_subscribe::scope::subscription_log_scope;
use mp_subscribe_queue::activity::RoundActivity;
use mp_subscribe_queue::admission::ExecutionLease;
use mp_subscribe_queue::budget::{BudgetHost, BudgetMetrics, BudgetOptions};
use mp_subscribe_queue::model::{TaskOutcome, TaskSnapshot};
use mp_subscribe_queue::observability::{
    ReturnedTask, RoundOutcome, SearchSummary, finish_returned_task,
};
use mp_subscribe_queue::queue::Deferral;
use mp_subscribe_queue::{QueueResult, SubscriptionSiteBudget, time};
use serde_json::{Map, Value, json};

use crate::consumer::SubscriptionSearch;
use crate::error::{SearchFailure, SearchOutcome};
use crate::execution::{EXECUTION_TTL_SECONDS, Execution, is_foreground};
use crate::process::{Round, update_fields};
use mp_subscribe::redact;

/// 新订阅的编辑时间（秒），过后才自动搜索。
const EDIT_SECONDS: f64 = 60.0;
/// 订阅正在处理时，手动搜索与新订阅搜索的重试间隔（秒）。
const FOREGROUND_RETRY_SECONDS: i64 = 5;
const BACKGROUND_RETRY_SECONDS: i64 = 10;

/// 新订阅开始自动搜索的时间；已过编辑时间、不是新订阅的搜索或添加时间无法识别时为 `None`。
pub(crate) fn recent_retry_at(
    subscribe: &SubscriptionSnapshot,
    source: &str,
    now: Timestamp,
    tz: &TimeZone,
) -> Option<String> {
    let date = subscribe.date.as_deref().filter(|date| !date.is_empty())?;
    if source != "new" {
        return None;
    }
    let created = DateTime::strptime("%Y-%m-%d %H:%M:%S", date)
        .ok()
        .and_then(|local| tz.to_timestamp(local).ok());
    let Some(created) = created else {
        tracing::warn!(
            "订阅《{}》的添加时间无法识别，将直接开始搜索",
            subscribe.name
        );
        return None;
    };
    let remaining = EDIT_SECONDS - now.duration_since(created).as_secs_f64();
    if remaining <= 0.0 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    let seconds = (remaining as i64 + 1).max(1);
    tracing::debug!(
        "新订阅《{}》将在约 {seconds} 秒后自动开始搜索",
        subscribe.name
    );
    Some(time::after(now, seconds))
}

const fn outcome_name(outcome: RoundOutcome) -> &'static str {
    match outcome {
        RoundOutcome::Completed => "completed",
        RoundOutcome::Skipped => "skipped",
        RoundOutcome::Failed => "failed",
        RoundOutcome::Cancelled => "cancelled",
        RoundOutcome::Requeued => "requeued",
    }
}

/// 任务在本轮中的次序。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Position {
    pub index: usize,
    pub total: usize,
}

/// 一条已认领任务的执行。
pub(crate) struct TaskRunner<'a> {
    pub service: &'a SubscriptionSearch,
    pub task: TaskSnapshot,
    /// 本批执行者，与任务标识组合为站点租约的持有者
    pub owner: &'a str,
    pub position: Position,
    pub host: &'a dyn CheckHost,
    pub summary: &'a mut SearchSummary,
}

impl TaskRunner<'_> {
    /// 执行并收口；返回实际处理过的订阅。
    ///
    /// # Errors
    ///
    /// 任务状态无法写入。任务留在运行中，租约过期后由别的执行者接手。
    pub(crate) async fn execute(mut self) -> SearchOutcome<Option<i64>> {
        let (id, source, task_id) = (
            self.task.subscription_id,
            self.task.source.clone(),
            self.task.task_id.clone(),
        );
        let work = async {
            tracing::info!(scope_only = true, "开始处理订阅搜索任务");
            self.run().await
        };
        Box::pin(subscription_log_scope(id, &source, Some(&task_id), work)).await
    }

    async fn run(&mut self) -> SearchOutcome<Option<i64>> {
        let queue = &self.service.queue();
        let Some(token) = self.task.lease_token.clone() else {
            tracing::error!("这次订阅搜索暂时无法开始，系统稍后会重新处理");
            self.summary
                .record(RoundOutcome::Failed, Some("missing_lease"));
            return Ok(None);
        };
        let task_id = self.task.task_id.clone();
        if queue.is_cancel_requested(&task_id).await? {
            queue.release_task(&task_id, &token, true).await?;
            self.summary
                .record(RoundOutcome::Cancelled, Some("cancelled"));
            tracing::info!(scope_only = true, "本轮搜索已取消");
            return Ok(None);
        }
        let Some(subscribe) = self.runnable(&token).await? else {
            return Ok(None);
        };
        self.report_progress(&subscribe, false);
        let now = self.service.now();
        let tz = self.service.search.deps().clock.tz();
        if let Some(retry_at) = recent_retry_at(&subscribe, &self.task.source, now, &tz) {
            let deferral = Deferral {
                available_at: &retry_at,
                phase: "scheduled",
                message: Some("订阅刚刚创建，保存好设置后会自动开始搜索"),
                pending_site_ids: None,
            };
            queue.defer_task(&task_id, &token, &deferral).await?;
            self.summary
                .record(RoundOutcome::Requeued, Some("recent_subscription"));
            tracing::info!(
                scope_only = true,
                "订阅刚刚创建，搜索已安排在 {retry_at} 继续"
            );
            return Ok(None);
        }
        let lease =
            self.service
                .admission
                .try_acquire(subscribe.id, "search", EXECUTION_TTL_SECONDS);
        let Some(lease) = lease else {
            self.wait_for_subscription(&subscribe, &token).await?;
            return Ok(None);
        };
        self.run_owned(subscribe, token, lease).await
    }

    /// 当前订阅；已删除或自动搜索遇到暂停时收口任务并返回 `None`。
    async fn runnable(&mut self, token: &str) -> SearchOutcome<Option<SubscriptionSnapshot>> {
        let queue = self.service.queue();
        let current = self.service.chain.current(self.task.subscription_id);
        let Some(subscribe) = current.await? else {
            let reason = Some("订阅已删除");
            queue
                .finish_task(&self.task.task_id, token, TaskOutcome::Cancelled, reason)
                .await?;
            self.summary
                .record(RoundOutcome::Cancelled, Some("missing_subscription"));
            return Ok(None);
        };
        if subscribe.state != "S" || is_foreground(&self.task.source) {
            return Ok(Some(subscribe));
        }
        self.skip(token, "订阅已暂停，这次没有自动搜索", "paused")
            .await?;
        tracing::info!(scope_only = true, "订阅已暂停，本轮不执行自动搜索");
        Ok(None)
    }

    async fn skip(&mut self, token: &str, message: &str, reason: &str) -> QueueResult<()> {
        let queue = self.service.queue();
        let outcome = TaskOutcome::Skipped;
        queue
            .finish_task(&self.task.task_id, token, outcome, Some(message))
            .await?;
        self.summary.record(RoundOutcome::Skipped, Some(reason));
        Ok(())
    }

    /// 订阅正在处理：用户发起与新订阅的搜索稍后重试，定时检查跳过。
    async fn wait_for_subscription(
        &mut self,
        subscribe: &SubscriptionSnapshot,
        token: &str,
    ) -> QueueResult<()> {
        let source = self.task.source.as_str();
        let retry = if is_foreground(source) {
            FOREGROUND_RETRY_SECONDS
        } else if source == "new" {
            BACKGROUND_RETRY_SECONDS
        } else {
            let message = "这个订阅正在处理，本次自动检查无需重复执行";
            self.skip(token, message, "admission_conflict").await?;
            tracing::info!(scope_only = true, "订阅正在处理，本轮自动检查无需重复执行");
            return Ok(());
        };
        let deferral = Deferral {
            available_at: &time::after(self.service.now(), retry),
            phase: "waiting_subscription",
            message: Some("这个订阅正在处理，结束后会自动继续搜索"),
            pending_site_ids: None,
        };
        self.service
            .queue()
            .defer_task(&self.task.task_id, token, &deferral)
            .await?;
        self.summary
            .record(RoundOutcome::Requeued, Some("admission_conflict"));
        tracing::debug!("订阅《{}》正在处理，搜索会在结束后自动继续", subscribe.name);
        Ok(())
    }

    /// 持有订阅执行权时完成搜索、收口与资源释放。
    async fn run_owned(
        &mut self,
        subscribe: SubscriptionSnapshot,
        token: String,
        lease: ExecutionLease,
    ) -> SearchOutcome<Option<i64>> {
        let execution = Arc::new(Execution::new(
            self.service.pool().clone(),
            (self.service.queue(), self.service.sessions()),
            (self.task.clone(), token.clone()),
            lease,
            self.service.search.deps().stop.clone(),
        ));
        // 取得执行权之前订阅可能已被处理过，重新读取
        let result = match self.runnable(&token).await {
            Ok(Some(current)) => {
                let round = self.round(&execution, current).await;
                self.close(&execution, &subscribe, round).await
            }
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        };
        if !execution.is_lost() {
            self.reset_new(&subscribe).await;
        }
        if !execution.release_admission() {
            self.summary.release_failures += 1;
            tracing::error!(
                "订阅《{}》的搜索状态没有正常恢复，系统稍后会继续处理",
                subscribe.name
            );
        }
        self.report_progress(&subscribe, true);
        result
    }

    /// 搜索一轮；同时续租并读取取消标记。
    async fn round(
        &self,
        execution: &Arc<Execution>,
        current: SubscriptionSnapshot,
    ) -> SearchOutcome<()> {
        let work = AssertUnwindSafe(self.search(execution, current)).catch_unwind();
        tokio::select! {
            result = Box::pin(work) => result.unwrap_or_else(|_| {
                Err(SearchFailure::Sites("搜索过程意外中断".to_owned()))
            }),
            never = execution.watch() => match never {},
        }
    }

    async fn search(
        &self,
        execution: &Arc<Execution>,
        current: SubscriptionSnapshot,
    ) -> SearchOutcome<()> {
        let service = self.service;
        let host: Arc<dyn BudgetHost> = Arc::clone(execution) as Arc<dyn BudgetHost>;
        let owner = format!("{}:{}", self.owner, self.task.task_id);
        let options = BudgetOptions {
            stop: service.search.deps().stop.clone(),
            pending_site_ids: self.task.pending_site_ids.clone(),
            metrics: Arc::<BudgetMetrics>::clone(&self.summary.site_metrics),
            ..BudgetOptions::new(owner, host)
        };
        let budget: Arc<dyn SiteBudget> = Arc::new(SubscriptionSiteBudget::new(
            service.pool().clone(),
            Arc::clone(&service.clock),
            options,
        ));
        let activity = ActivityService::new(service.pool().clone(), Arc::clone(&service.clock));
        let source = Some(self.task.source.as_str()).filter(|source| !source.is_empty());
        let source = source.unwrap_or("automatic");
        let subscribe = current.clone();
        let task_id = Some(self.task.task_id.as_str());
        activity
            .scope(&subscribe, "search", source, task_id, |run| {
                let search = service.search.clone();
                let activity = Arc::new(RoundActivity(Arc::clone(&run)));
                let round = Round {
                    chain: &service.chain,
                    search: search.with_activity(activity),
                    budget,
                    execution,
                    run,
                    monotonic: Arc::clone(&service.monotonic),
                };
                async move { round.process(current).await }
            })
            .await?;
        Ok(())
    }

    /// 按结束原因收口任务。
    async fn close(
        &mut self,
        execution: &Execution,
        subscribe: &SubscriptionSnapshot,
        round: SearchOutcome<()>,
    ) -> SearchOutcome<Option<i64>> {
        let closed = match round {
            Ok(()) => self.close_returned(execution).await,
            Err(error) => Err(error),
        };
        let error = match closed {
            Ok(id) => return Ok(id),
            Err(error) => error,
        };
        let queue = self.service.queue();
        let (task_id, token) = (&self.task.task_id, execution.lease_token());
        match error {
            _ if execution.is_lost() => {
                self.summary
                    .record(RoundOutcome::Requeued, Some("lost_lease"));
            }
            SearchFailure::Cancelled | SearchFailure::Expired => {
                tracing::info!(
                    scope_only = true,
                    "本轮搜索已停止，将根据取消、超时或系统关闭状态收尾"
                );
                let stopped = self.service.search.deps().stop.is_stopped();
                if execution.is_expired() && !stopped && !execution.is_cancel_requested().await? {
                    let message = Some("这次搜索用时过长，已停止，可稍后重试");
                    queue
                        .finish_task(task_id, token, TaskOutcome::Failed, message)
                        .await?;
                    self.summary
                        .record(RoundOutcome::Failed, Some("ttl_timeout"));
                    return Ok(None);
                }
                queue.release_task(task_id, token, !stopped).await?;
                let (outcome, reason) = if stopped {
                    (RoundOutcome::Requeued, "system_stop")
                } else {
                    (RoundOutcome::Cancelled, "cancelled")
                };
                self.summary.record(outcome, Some(reason));
            }
            SearchFailure::Deferred(deferred) => {
                tracing::info!(
                    scope_only = true,
                    "站点暂时忙，本轮搜索延后继续：{}",
                    deferred.message
                );
                if queue.defer_for_sites(task_id, token, &deferred).await? {
                    self.summary
                        .record(RoundOutcome::Requeued, Some("site_budget_deferred"));
                }
            }
            error => {
                let message = redact(&error.to_string());
                tracing::error!("订阅《{}》搜索失败：{message}", subscribe.name);
                queue
                    .finish_task(task_id, token, TaskOutcome::Failed, Some(&message))
                    .await?;
                self.summary.record(RoundOutcome::Failed, Some("error"));
            }
        }
        Ok(None)
    }

    async fn close_returned(&mut self, execution: &Execution) -> SearchOutcome<Option<i64>> {
        let stop = execution.stop_cause().await?;
        let message = execution.result_message();
        let returned = ReturnedTask {
            task_id: &self.task.task_id,
            lease_token: execution.lease_token(),
            download: execution.progress(),
            stop,
            result_message: message.as_deref(),
        };
        let outcome = finish_returned_task(&self.service.queue(), &returned).await?;
        let reason = stop.map(mp_subscribe_queue::observability::StopCause::as_str);
        self.summary.record(outcome, reason);
        tracing::info!(
            scope_only = true,
            "本轮搜索任务结束：{}，原因：{}；订阅是否完成以缺失内容检查为准",
            outcome_name(outcome),
            reason.unwrap_or("正常结束")
        );
        Ok((outcome == RoundOutcome::Completed).then_some(self.task.subscription_id))
    }

    /// 新订阅搜索过一轮后转为订阅中；重读状态，不撤销用户的暂停。
    async fn reset_new(&self, subscribe: &SubscriptionSnapshot) {
        let chain = &self.service.chain;
        let reset = async {
            if let Some(current) = chain.current(subscribe.id).await?
                && current.state == "N"
            {
                let fields = Map::from_iter([("state".to_owned(), json!("R"))]);
                update_fields(chain, current, "search_reset", fields).await?;
            }
            Ok::<_, SearchFailure>(())
        };
        if let Err(error) = reset.await {
            tracing::error!(
                "订阅《{}》搜索结束后未能恢复正常状态：{error}",
                subscribe.name
            );
        }
    }

    fn report_progress(&self, subscribe: &SubscriptionSnapshot, finished: bool) {
        let Position { index, total } = self.position;
        let done = if finished { index } else { index - 1 };
        let mut data: Map<String, Value> = Map::new();
        data.insert("total".into(), total.into());
        data.insert("finished".into(), done.into());
        let text = if finished {
            format!("订阅搜索（{index}/{total}）处理完成")
        } else {
            data.insert("current".into(), subscribe.id.into());
            format!("正在搜索订阅（{index}/{total}）{} ...", subscribe.name)
        };
        #[allow(clippy::cast_precision_loss)]
        let value = if total == 0 {
            100.0
        } else {
            done as f64 / total as f64 * 100.0
        };
        self.host.progress(value, &text, Some(data));
    }
}
