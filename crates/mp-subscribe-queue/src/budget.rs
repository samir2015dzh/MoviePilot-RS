//! 订阅搜索的站点预算：实现搜索核心的 [`SiteBudget`] 端口（Python `SubscriptionSiteBudget`）。

use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use mp_runtime::clock::Clock;
use mp_search::ports::{
    AcquireError, BudgetClaim, BudgetDeferral, BudgetUnavailable, Observation, SiteBudget,
    StopFlag, WaitReason,
};
use mp_site_access::SearchOutcome;
use mp_torrent::transport::BoxFuture;
use sqlx::PgPool;

use crate::queue::SearchQueue;
use crate::site::{SITE_LEASE_SECONDS, SiteStore};
use crate::time;

/// 站点预算所属的执行者：是否应当停止，以及向用户报告阶段。
pub trait BudgetHost: Send + Sync {
    /// 是否已取消、超时或正在停机；在认领站点之前检查。
    fn should_stop(&self) -> BoxFuture<'_, Result<bool, String>>;

    /// 报告进入某个阶段与正在访问的站点。
    fn report_phase<'a>(
        &'a self,
        phase: &'a str,
        site_id: Option<i64>,
    ) -> BoxFuture<'a, Result<(), String>>;
}

/// 以队列任务为执行者：取消看任务与批次的标记，阶段写回任务。
#[derive(Debug, Clone)]
pub struct QueueTask {
    /// 队列
    pub queue: SearchQueue,
    /// 任务
    pub task_id: String,
    /// 任务租约令牌
    pub lease_token: String,
}

impl BudgetHost for QueueTask {
    fn should_stop(&self) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async move {
            self.queue
                .is_cancel_requested(&self.task_id)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn report_phase<'a>(
        &'a self,
        phase: &'a str,
        site_id: Option<i64>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.queue
                .update_task_phase(&self.task_id, &self.lease_token, phase, site_id)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }
}

/// 一轮订阅搜索内的站点统计（Python `SubscriptionSiteBudgetMetricsSnapshot`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetricsSnapshot {
    /// 涉及的不同站点数
    pub site_count: usize,
    /// 发出的请求数
    pub request_count: usize,
    /// 返回的候选数
    pub candidate_count: usize,
    /// 没有成功的请求数，包括被站点限流推迟的
    pub failure_count: usize,
    /// 因占用或冷却没有发出的请求数
    pub cooldown_skip_count: usize,
    /// 租约释放失败的次数
    pub release_failure_count: usize,
    /// 本轮新增的冷却时长（秒，保留三位小数）
    pub cooldown_seconds: f64,
}

#[derive(Debug, Default)]
struct Counters {
    sites: HashSet<i64>,
    totals: MetricsSnapshot,
}

/// 站点统计的累加器，一轮内的多个任务共用。
#[derive(Debug, Default)]
pub struct BudgetMetrics(Mutex<Counters>);

impl BudgetMetrics {
    fn update(&self, change: impl FnOnce(&mut Counters)) {
        change(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// 因占用或冷却没有发出请求。
    pub fn record_unavailable(&self, site_id: i64) {
        self.update(|c| {
            c.sites.insert(site_id);
            c.totals.cooldown_skip_count += 1;
        });
    }

    /// 发出一次请求。
    pub fn record_request(&self, site_id: i64, candidates: usize) {
        self.update(|c| {
            c.sites.insert(site_id);
            c.totals.request_count += 1;
            c.totals.candidate_count += candidates;
        });
    }

    /// 一次认领的结果。
    pub fn record_finish(&self, outcome: SearchOutcome, delay: f64, released: bool) {
        self.update(|c| {
            if !matches!(outcome, SearchOutcome::Success | SearchOutcome::Skipped) {
                c.totals.failure_count += 1;
                c.totals.cooldown_seconds += delay.max(0.0);
            }
            if !released {
                c.totals.release_failure_count += 1;
            }
        });
    }

    /// 租约没有正常释放。
    pub fn record_release_failure(&self) {
        self.update(|c| c.totals.release_failure_count += 1);
    }

    /// 当前统计。
    #[must_use]
    pub fn snapshot(&self) -> MetricsSnapshot {
        let counters = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        MetricsSnapshot {
            site_count: counters.sites.len(),
            cooldown_seconds: (counters.totals.cooldown_seconds * 1000.0).round_ties_even()
                / 1000.0,
            ..counters.totals.clone()
        }
    }
}

/// 出错后的暂停时长：按连续失败次数翻倍，直到上限；成功与没有发出请求时立即可用。
#[must_use]
pub fn next_delay(outcome: SearchOutcome, consecutive_failures: i64) -> f64 {
    let (base, ceiling) = match outcome {
        SearchOutcome::Success | SearchOutcome::Skipped => return 0.0,
        SearchOutcome::RateLimited | SearchOutcome::Forbidden | SearchOutcome::LoginInvalid => {
            (900.0, 21600.0)
        }
        SearchOutcome::Timeout => (300.0, 7200.0),
        SearchOutcome::Error | SearchOutcome::Deferred => (180.0, 3600.0_f64),
    };
    let factor = f64::from(1_u32 << consecutive_failures.clamp(0, 5));
    ceiling.min(base * factor)
}

/// 预算的归属与可选依赖。
#[derive(Clone)]
pub struct BudgetOptions {
    /// 租约持有者的标识，写入 `lease_owner`
    pub owner: String,
    /// 执行者
    pub host: Arc<dyn BudgetHost>,
    /// 停机标志
    pub stop: StopFlag,
    /// 站点租约时长（秒）
    pub lease_seconds: i64,
    /// 恢复搜索时仍待查询的站点；首次搜索为 `None`
    pub pending_site_ids: Option<Vec<i64>>,
    /// 本轮统计
    pub metrics: Arc<BudgetMetrics>,
}

impl BudgetOptions {
    /// 为一个已认领的任务建立选项，租约时长取默认值。
    #[must_use]
    pub fn new(owner: String, host: Arc<dyn BudgetHost>) -> Self {
        Self {
            owner,
            host,
            stop: StopFlag::default(),
            lease_seconds: SITE_LEASE_SECONDS,
            pending_site_ids: None,
            metrics: Arc::default(),
        }
    }
}

impl fmt::Debug for BudgetOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BudgetOptions")
            .field("owner", &self.owner)
            .field("lease_seconds", &self.lease_seconds)
            .field("pending_site_ids", &self.pending_site_ids)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct Progress {
    successful: BTreeSet<i64>,
    /// 带最小间隔认领的租约；请求发出过才保留预留的间隔。
    paced: HashSet<String>,
}

#[derive(Debug)]
struct Inner {
    store: SiteStore,
    clock: ClockRef,
    options: BudgetOptions,
    progress: Mutex<Progress>,
}

struct ClockRef(Arc<dyn Clock>);

impl fmt::Debug for ClockRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Clock")
    }
}

/// 一次订阅搜索的站点预算。
#[derive(Debug, Clone)]
pub struct SubscriptionSiteBudget(Arc<Inner>);

/// 已取得但还没有交给调用方的租约；中途被丢弃时归还。
struct Claimed {
    inner: Arc<Inner>,
    claim: Option<BudgetClaim>,
}

impl Drop for Claimed {
    fn drop(&mut self) {
        if let Some(claim) = self.claim.take() {
            abandon(&self.inner, claim);
        }
    }
}

impl Inner {
    fn progress<T>(&self, read: impl FnOnce(&mut Progress) -> T) -> T {
        read(&mut self.progress.lock().unwrap_or_else(PoisonError::into_inner))
    }

    async fn claim(
        self: Arc<Self>,
        site_id: i64,
        minimum_interval: f64,
    ) -> Result<Claimed, AcquireError> {
        let claim = self
            .store
            .claim_site(
                site_id,
                &self.options.owner,
                self.options.lease_seconds,
                minimum_interval,
            )
            .await
            .map_err(|e| AcquireError::Failed(e.to_string()))?;
        if !claim.acquired {
            self.options.metrics.record_unavailable(site_id);
            return Err(AcquireError::Unavailable(BudgetUnavailable {
                site_id,
                retry_at: claim.retry_at,
                wait_reason: claim.wait_reason,
                consecutive_failures: claim.consecutive_failures,
                last_error: claim.last_error,
            }));
        }
        if let Some(token) = claim.lease_token.clone().filter(|_| minimum_interval > 0.0) {
            self.progress(|p| p.paced.insert(token));
        }
        Ok(Claimed {
            inner: self,
            claim: Some(BudgetClaim {
                site_id,
                retry_at: claim.retry_at,
                consecutive_failures: claim.consecutive_failures,
                lease_token: claim.lease_token,
            }),
        })
    }
}

/// 不等待地归还租约。请求可能已经发出，预留的请求间隔照样生效；不计入站点失败。
fn abandon(inner: &Arc<Inner>, claim: BudgetClaim) {
    let Some(token) = claim.lease_token else {
        return;
    };
    let paced = inner.progress(|p| p.paced.remove(&token));
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        // 运行时已经退出：租约到期后自然可用
        inner.options.metrics.record_release_failure();
        return;
    };
    let inner = Arc::clone(inner);
    let task = async move {
        let mut next = time::text(inner.clock.0.now());
        if paced {
            next = next.max(claim.retry_at);
        }
        let result = inner
            .store
            .finish_site(
                claim.site_id,
                &token,
                SearchOutcome::Skipped.as_str(),
                &next,
                None,
            )
            .await;
        // 令牌不匹配说明正常收口已经提交，或租约过期后已换人，都不需要处理
        if let Err(error) = result {
            inner.options.metrics.record_release_failure();
            tracing::error!(site_id = claim.site_id, %error, "站点搜索预算归还失败，等租约到期");
        }
    };
    runtime.spawn(task);
}

impl SubscriptionSiteBudget {
    /// 以连接池、时钟和归属创建。
    #[must_use]
    pub fn new(pool: PgPool, clock: Arc<dyn Clock>, options: BudgetOptions) -> Self {
        Self(Arc::new(Inner {
            store: SiteStore::new(pool, Arc::clone(&clock)),
            clock: ClockRef(clock),
            options,
            progress: Mutex::default(),
        }))
    }
}

impl SiteBudget for SubscriptionSiteBudget {
    fn pending_site_ids(&self) -> Option<Vec<i64>> {
        self.0.options.pending_site_ids.clone()
    }

    fn acquire(
        &self,
        site_id: i64,
        minimum_interval: f64,
    ) -> BoxFuture<'_, Result<BudgetClaim, AcquireError>> {
        Box::pin(async move {
            let options = &self.0.options;
            if options.stop.is_stopped()
                || options
                    .host
                    .should_stop()
                    .await
                    .map_err(AcquireError::Failed)?
            {
                return Err(AcquireError::Cancelled);
            }
            // 认领放在独立任务里：调用方中途取消时，提交可能已经生效，由任务的返回值负责归还。
            let mut claimed = tokio::spawn(Arc::clone(&self.0).claim(site_id, minimum_interval))
                .await
                .map_err(|e| AcquireError::Failed(e.to_string()))??;
            options
                .host
                .report_phase("searching", Some(site_id))
                .await
                .map_err(AcquireError::Failed)?;
            claimed
                .claim
                .take()
                .ok_or_else(|| AcquireError::Failed("站点租约已归还".to_owned()))
        })
    }

    fn record_request(&self, site_id: i64, candidates: usize) {
        self.0.options.metrics.record_request(site_id, candidates);
    }

    fn record_success(&self, site_id: i64) {
        self.0.progress(|p| p.successful.insert(site_id));
    }

    fn has_successful_site(&self) -> bool {
        self.0.progress(|p| !p.successful.is_empty())
    }

    fn finish<'a>(
        &'a self,
        claim: &'a BudgetClaim,
        observation: &'a Observation,
        deferral_seconds: f64,
    ) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            let inner = &self.0;
            let Some(token) = &claim.lease_token else {
                self.record_release_failure();
                return Ok(false);
            };
            let (outcome, delay) = match observation.outcome {
                // 本地流控拒绝，没有发出请求：只写入剩余的等待时间，供其他订阅共用
                SearchOutcome::Deferred => (SearchOutcome::Deferred, deferral_seconds.max(0.0)),
                outcome if observation.attempted => {
                    (outcome, next_delay(outcome, claim.consecutive_failures))
                }
                _ => (SearchOutcome::Skipped, 0.0),
            };
            let mut next = time::after_secs_f64(inner.clock.0.now(), delay);
            if observation.attempted && inner.progress(|p| p.paced.contains(token)) {
                next = next.max(claim.retry_at.clone());
            }
            // 错误说明存进数据库，隐去其中的地址
            let error = observation.error.as_deref().map(mp_subscribe::redact);
            let released = inner
                .store
                .finish_site(
                    claim.site_id,
                    token,
                    outcome.as_str(),
                    &next,
                    error.as_deref(),
                )
                .await
                .map_err(|e| e.to_string())?;
            inner.progress(|p| p.paced.remove(token));
            inner
                .options
                .metrics
                .record_finish(outcome, delay, released);
            Ok(released)
        })
    }

    fn record_release_failure(&self) {
        self.0.options.metrics.record_release_failure();
    }

    fn abandon(&self, claim: BudgetClaim) {
        abandon(&self.0, claim);
    }
}

/// 因站点暂时不可用而推迟的搜索（Python `SubscriptionSearchDeferred`）；不是失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchDeferred {
    /// 最早继续的时间
    pub retry_at: String,
    /// 仍待查询的站点
    pub site_ids: Vec<i64>,
    /// 等待原因
    pub wait_reason: Option<WaitReason>,
    /// 给用户看的说明
    pub message: String,
}

impl SearchDeferred {
    /// 建立推迟信息；没有给出说明时按原因取默认文案。
    #[must_use]
    pub fn new(
        retry_at: String,
        site_ids: Vec<i64>,
        wait_reason: Option<WaitReason>,
        message: Option<String>,
    ) -> Self {
        let message = message.filter(|text| !text.is_empty()).unwrap_or_else(|| {
            match wait_reason {
                Some(WaitReason::RateLimit) => "站点设置的访问次数已用完，到时自动继续",
                Some(WaitReason::Busy) => "站点正在被其他订阅搜索，稍等自动继续",
                _ => "正在搜索",
            }
            .to_owned()
        });
        Self {
            retry_at,
            site_ids,
            wait_reason,
            message,
        }
    }

    /// 汇总本轮的站点等待：在最先恢复的站点可用时继续，并以它说明原因。
    ///
    /// 没有等待，或已开始提交下载且不是逐页搜索（`can_resume` 为 `false`）时为 `None`，
    /// 后一种情况重新排队会重复下载。
    #[must_use]
    pub fn from_deferrals(deferrals: &[BudgetDeferral], can_resume: bool) -> Option<Self> {
        let earliest = deferrals
            .iter()
            .filter(|_| can_resume)
            .min_by(|a, b| a.retry_at.cmp(&b.retry_at))?;
        let mut seen = HashSet::new();
        let site_ids = deferrals
            .iter()
            .map(|item| item.site_id)
            .filter(|id| seen.insert(*id))
            .collect();
        Some(Self::new(
            earliest.retry_at.clone(),
            site_ids,
            Some(earliest.wait_reason.unwrap_or(WaitReason::Busy)),
            None,
        ))
    }
}

/// 全部搜索源都没有成功时的失败说明；没有失败为 `None`。
#[must_use]
pub fn site_failures(failures: &[String]) -> Option<String> {
    (!failures.is_empty()).then(|| failures.join("；"))
}
