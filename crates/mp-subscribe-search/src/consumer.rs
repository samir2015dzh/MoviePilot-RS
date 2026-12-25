//! 搜索入口与队列消费（Python `_SubscribeSearchQueueCoordinator`、`_SubscribeSearchQueueOwner`）。
//!
//! 入队与执行分开：入口只把任务写进持久队列，随后由本进程的消费者逐个认领。进程退出、停机或租约过期的任务由
//! `subscribe_search_queue` 定时任务继续。同一进程只有一个消费者；多个进程由队列的认领保证每个任务只有一个执行者。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use mp_runtime::clock::Clock;
use mp_search::chain::SearchChain;
use mp_subscribe::chain::SubscribeChain;
use mp_subscribe::metadata::CheckHost;
use mp_subscribe::model::SubscriptionSnapshot;
use mp_subscribe::policy::states_for_search;
use mp_subscribe::query::subscription_search_due;
use mp_subscribe::repository::{self, SubscriptionFilter};
use mp_subscribe_queue::admission::ExecutionAdmission;
use mp_subscribe_queue::model::BatchSnapshot;
use mp_subscribe_queue::observability::{SearchSummary, batch_finished_count, batch_progress_text};
use mp_subscribe_queue::queue::{EnqueueRequest, EnqueueResult, SearchQueue, TASK_LEASE_SECONDS};
use mp_subscribe_queue::{SessionStore, time};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::error::SearchOutcome;
use crate::process::Monotonic;
use crate::task::{Position, TaskRunner};

/// 恢复一轮最多处理的任务数。
pub const RESUME_LIMIT: usize = 50;

/// 手动搜索的结果提示（Python `messagehelper.put(..., title="订阅搜索", role="system")`）。
pub trait SearchNotifier: Send + Sync {
    /// 发送一条提示；`warning` 为警告级别。
    fn notify(&self, message: &str, warning: bool);
}

/// 写日志的提示，用于没有消息服务的场合。
#[derive(Debug, Clone, Copy, Default)]
pub struct LogNotifier;

impl SearchNotifier for LogNotifier {
    fn notify(&self, message: &str, warning: bool) {
        if warning {
            tracing::warn!("【订阅搜索】{message}");
        } else {
            tracing::info!("【订阅搜索】{message}");
        }
    }
}

/// 一次搜索请求。
#[derive(Debug, Clone, Default)]
pub struct SearchRequest {
    /// 指定的一条订阅
    pub sid: Option<i64>,
    /// 指定的多条订阅，按给出的次序处理
    pub sids: Option<Vec<i64>>,
    /// 没有指定订阅时按状态选取：`N` 为新增，`R`、`P` 为订阅中与待定
    pub state: Option<String>,
    /// 用户手动发起
    pub manual: bool,
    /// 定时检查的系统间隔（小时）；只处理已到期的订阅
    pub scheduled_interval: Option<i64>,
}

impl SearchRequest {
    /// 来源与优先级。
    fn source(&self) -> (&'static str, i64) {
        if self.manual {
            let single = self.sid.is_some() || self.sids.as_ref().is_some_and(|s| s.len() == 1);
            ("manual", if single { 120 } else { 100 })
        } else if self.sid.is_some() || self.sids.is_some() {
            ("targeted", 80)
        } else if matches!(self.state.as_deref(), Some("R" | "P")) {
            ("fallback", 10)
        } else {
            ("new", 50)
        }
    }
}

/// 订阅搜索的入口与消费者。
#[derive(Clone)]
pub struct SubscriptionSearch {
    /// 订阅链，须接上媒体库与下载
    pub chain: SubscribeChain,
    /// 搜索链；它的停止标志也停止本消费者
    pub search: SearchChain,
    /// 时钟，与搜索链的一致
    pub clock: Arc<dyn Clock>,
    /// 单调时钟
    pub monotonic: Monotonic,
    /// 订阅执行权，与资源匹配共用
    pub admission: ExecutionAdmission,
    /// 本进程的消费权
    pub consumer: Arc<tokio::sync::Mutex<()>>,
    /// 手动搜索的结果提示
    pub notifier: Arc<dyn SearchNotifier>,
    /// 定时检查整批的随机推迟秒数（0 到 60）
    pub jitter: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl std::fmt::Debug for SubscriptionSearch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscriptionSearch").finish_non_exhaustive()
    }
}

/// 0 到 60 的随机秒数。
#[must_use]
pub fn random_jitter() -> i64 {
    let hex = mp_subscribe::activity::new_hex();
    let value = hex
        .get(..8)
        .and_then(|text| i64::from_str_radix(text, 16).ok());
    value.unwrap_or(0) % 61
}

/// 进程内的单调时钟。
#[must_use]
pub fn process_monotonic() -> Monotonic {
    let start = std::time::Instant::now();
    Arc::new(move || start.elapsed().as_secs_f64())
}

fn count(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// 去重并保留次序。
fn unique(ids: &[i64]) -> Vec<i64> {
    let mut seen = HashSet::new();
    ids.iter().copied().filter(|id| seen.insert(*id)).collect()
}

impl SubscriptionSearch {
    pub(crate) const fn pool(&self) -> &PgPool {
        self.chain.service.pool()
    }

    /// 持久队列。
    pub(crate) fn queue(&self) -> SearchQueue {
        SearchQueue::new(self.pool().clone(), Arc::clone(&self.clock))
    }

    pub(crate) fn sessions(&self) -> SessionStore {
        SessionStore::new(self.pool().clone(), Arc::clone(&self.clock))
    }

    pub(crate) fn now(&self) -> Timestamp {
        self.clock.now()
    }

    fn stopped(&self) -> bool {
        self.search.deps().stop.is_stopped()
    }

    /// 请求涉及的订阅：指定的允许暂停状态，其余只按状态选取。
    async fn load(
        &self,
        request: &SearchRequest,
        interval: Option<i64>,
    ) -> SearchOutcome<Vec<SubscriptionSnapshot>> {
        let mut conn = self.pool().acquire().await?;
        let ids = match (request.sid.filter(|id| *id != 0), &request.sids) {
            (Some(id), _) => Some(vec![id]),
            (None, Some(ids)) => Some(ids.clone()),
            (None, None) => None,
        };
        if let Some(ids) = ids {
            let mut found = Vec::new();
            for id in ids {
                found.extend(repository::get(&mut conn, id).await?);
            }
            found.retain(|item| !repository::is_music(item));
            return Ok(found);
        }
        let state = request.state.as_deref().filter(|state| !state.is_empty());
        let filter = SubscriptionFilter {
            state: Some(states_for_search(state.unwrap_or("N"))),
            ..SubscriptionFilter::default()
        };
        let mut found = repository::list(&mut conn, &filter, None, None).await?;
        found.retain(|item| !repository::is_music(item));
        if let Some(interval) = interval {
            let (now, tz) = (self.now(), self.search.deps().clock.tz());
            found.retain(|item| subscription_search_due(item, interval, now, &tz));
        }
        Ok(found)
    }

    async fn enqueue(&self, request: &SearchRequest, ids: &[i64]) -> SearchOutcome<EnqueueResult> {
        let (source, priority) = request.source();
        // 整批只推迟一次；请求节奏由站点限流控制，不随订阅数累计
        let delay = if source == "fallback" {
            (self.jitter)()
        } else {
            0
        };
        let at = time::after(self.now(), delay);
        let available_at: HashMap<i64, String> = ids.iter().map(|id| (*id, at.clone())).collect();
        Ok(self
            .queue()
            .enqueue(&EnqueueRequest {
                subscription_ids: ids,
                source,
                priority,
                available_at,
                refresh_pending: request.scheduled_interval.is_some(),
            })
            .await?)
    }

    /// 入队并消费本批数量的任务，返回批次；定时检查没有到期订阅时为 `None`（Python `search`）。
    ///
    /// # Errors
    ///
    /// 订阅或队列读写失败；单个订阅搜索失败只记在它的任务上。
    pub async fn run(
        &self,
        request: &SearchRequest,
        host: &dyn CheckHost,
    ) -> SearchOutcome<Option<String>> {
        let interval = request.scheduled_interval.filter(|_| !request.manual);
        let subscribes = self.load(request, interval).await?;
        if request.scheduled_interval.is_some() && subscribes.is_empty() {
            host.progress(100.0, "暂无到期订阅，无需搜索", None);
            return Ok(None);
        }
        let started = (self.monotonic)();
        let ids: Vec<i64> = subscribes.iter().map(|item| item.id).collect();
        let enqueued = self.enqueue(request, &ids).await?;
        let mut summary = SearchSummary::new(request.source().0, subscribes.len());
        summary.coalesced = enqueued.coalesced_count;
        tracing::info!("{}", summary.start_log());
        let mut batch = None;
        let result = self
            .run_batch(
                request,
                &subscribes,
                &enqueued,
                host,
                &mut summary,
                &mut batch,
            )
            .await;
        summary.round_failed = result.is_err();
        tracing::info!(
            "{}",
            summary.finish_log(batch.as_ref(), self.since(started))
        );
        result.map(|()| Some(enqueued.batch.batch_id))
    }

    async fn run_batch(
        &self,
        request: &SearchRequest,
        subscribes: &[SubscriptionSnapshot],
        enqueued: &EnqueueResult,
        host: &dyn CheckHost,
        summary: &mut SearchSummary,
        batch: &mut Option<BatchSnapshot>,
    ) -> SearchOutcome<()> {
        let total = subscribes.len();
        let data = |finished: i64| -> Map<String, Value> {
            Map::from_iter([
                ("batch_id".to_owned(), json!(enqueued.batch.batch_id)),
                ("total".to_owned(), json!(total)),
                ("finished".to_owned(), json!(finished)),
                ("coalesced".to_owned(), json!(enqueued.coalesced_count)),
            ])
        };
        let text = format!("开始订阅搜索，共 {total} 个订阅 ...");
        host.progress(0.0, &text, Some(data(0)));
        let limit = (enqueued.created_count + enqueued.coalesced_count).max(1);
        let processed = self.drain(limit, host, summary).await?;
        let done: Vec<&SubscriptionSnapshot> = subscribes
            .iter()
            .filter(|item| processed.contains(&item.id))
            .collect();
        if request.manual {
            self.notify(request, subscribes, &done);
        }
        *batch = self.queue().get_batch(&enqueued.batch.batch_id).await?;
        let finished = batch_finished_count(batch.as_ref(), count(done.len()));
        host.progress(
            100.0,
            batch_progress_text(batch.as_ref()),
            Some(data(finished)),
        );
        Ok(())
    }

    fn since(&self, started: f64) -> Duration {
        Duration::try_from_secs_f64((self.monotonic)() - started).unwrap_or_default()
    }

    /// 逐个认领并执行任务，最多 `limit` 个，返回处理过的订阅；停机时不再认领。
    async fn drain(
        &self,
        limit: usize,
        host: &dyn CheckHost,
        summary: &mut SearchSummary,
    ) -> SearchOutcome<HashSet<i64>> {
        let mut processed = HashSet::new();
        let Ok(_consumer) = self.consumer.try_lock() else {
            tracing::debug!("订阅搜索已经在后台进行，本次安排会接着处理");
            summary.consumer_conflicts += 1;
            return Ok(processed);
        };
        let owner = format!("subscribe-search:{}", mp_subscribe::activity::new_hex());
        let queue = self.queue();
        for index in 1..=limit {
            if self.stopped() {
                summary.stopped = true;
                break;
            }
            let Some(task) = queue.claim_next(&owner, TASK_LEASE_SECONDS).await? else {
                break;
            };
            let runner = TaskRunner {
                service: self,
                task,
                owner: &owner,
                position: Position {
                    index,
                    total: limit,
                },
                host,
                summary,
            };
            processed.extend(runner.execute().await?);
        }
        Ok(processed)
    }

    /// 继续等待中的任务；给出 `manual_ids` 时作为手动搜索的执行者反馈结果（Python `resume_search_queue`）。
    ///
    /// # Errors
    ///
    /// 队列读写失败。
    pub async fn resume(
        &self,
        limit: usize,
        manual_ids: &[i64],
        host: &dyn CheckHost,
    ) -> SearchOutcome<()> {
        let started = (self.monotonic)();
        let manual_ids = unique(manual_ids);
        let request = SearchRequest {
            sid: (manual_ids.len() == 1).then(|| manual_ids[0]),
            sids: Some(manual_ids.clone()),
            manual: true,
            ..SearchRequest::default()
        };
        let manual = !manual_ids.is_empty();
        let subscribes = if manual {
            self.load(&request, None).await?
        } else {
            Vec::new()
        };
        let mut summary = if manual {
            SearchSummary::new("manual", manual_ids.len())
        } else {
            SearchSummary::new("resume", limit.max(1))
        };
        if manual {
            tracing::info!("{}", summary.start_log());
        }
        let limit = limit.max(manual_ids.len()).max(1);
        let result = self.drain(limit, host, &mut summary).await;
        summary.round_failed = result.is_err();
        if let Ok(processed) = &result
            && manual
        {
            let done: Vec<&SubscriptionSnapshot> = subscribes
                .iter()
                .filter(|item| processed.contains(&item.id))
                .collect();
            self.notify(&request, &subscribes, &done);
        }
        if !manual && summary.processed() > 0 {
            summary.requested = summary.processed();
        }
        if manual || summary.processed() > 0 || summary.round_failed {
            tracing::info!("{}", summary.finish_log(None, self.since(started)));
        }
        result.map(|_| ())
    }

    fn notify(
        &self,
        request: &SearchRequest,
        subscribes: &[SubscriptionSnapshot],
        processed: &[&SubscriptionSnapshot],
    ) {
        let Some(first) = subscribes.first() else {
            self.notifier.notify("没有找到订阅！", true);
            return;
        };
        if request.sid.is_some() {
            let message = if processed.is_empty() {
                format!("{} 已安排搜索，系统会自动继续处理。", first.name)
            } else {
                format!("{} 搜索完成！", first.name)
            };
            self.notifier.notify(&message, false);
        } else if request.sids.is_some() {
            for item in processed {
                self.notifier
                    .notify(&format!("{} 搜索完成！", item.name), false);
            }
        } else if processed.len() == subscribes.len() {
            self.notifier.notify("所有订阅搜索完成！", false);
        } else {
            self.notifier
                .notify("订阅搜索已安排，暂未完成的项目会自动继续处理。", false);
        }
    }
}
