//! 一轮订阅匹配（Python `app/chain/subscribe/match.py` 的 `match`、`_run_match` 与 `_check_match_subscription`）。
//!
//! 预识别共享候选后逐条检查订阅中与待定的订阅。每条订阅先取得进程内执行准入（与搜索共用，见 [`MatchShared`]），
//! 重新读取当前状态，再在自己的日志作用域与活动里匹配；一条失败不影响其他订阅。

use std::sync::Arc;
use std::time::{Duration, Instant};

use mp_rss::torrents::CacheKind;
use mp_subscribe::activity::{activity_time, new_hex};
use mp_subscribe::candidates::{CandidateGroups, CandidateIndex, recognition_candidates};
use mp_subscribe::matching::{MatchOutcome, MatchRequest};
use mp_subscribe::metadata::{CheckHost, FreshFacts};
use mp_subscribe::missing::MissingError;
use mp_subscribe::round::ActivityService;
use mp_subscribe::scope::subscription_log_scope;
use mp_subscribe::{SubscribeChain, SubscribeResult, SubscriptionSnapshot, redact};
use mp_subscribe_queue::admission::{ExecutionAdmission, ExecutionLease};
use mp_subscribe_queue::observability::{MatchSummary, RoundOutcome};
use serde_json::{Value, json};

use crate::ports::RefreshSites;

/// 单条订阅的执行时限，也是等待上一轮匹配的上限。
const EXECUTION_TTL: Duration = Duration::from_hours(2);

/// 全进程共用一份的互斥状态：订阅执行准入（搜索 #82 须使用同一个）、匹配轮次锁与自动刷新锁。
#[derive(Debug, Clone, Default)]
pub struct MatchShared {
    /// 订阅执行准入：同一订阅同时只有一个搜索或匹配。
    pub admission: ExecutionAdmission,
    /// 匹配轮次串行。
    pub(crate) matching: Arc<tokio::sync::Mutex<()>>,
    /// 自动刷新串行：排程快照只由一轮改写。
    pub(crate) polling: Arc<tokio::sync::Mutex<()>>,
}

/// 一轮匹配的输入。
#[derive(Debug, Default)]
pub struct MatchBatch<'a> {
    /// 按站点分组的共享候选。
    pub candidates: CandidateGroups,
    /// 只匹配该媒体类型的订阅。
    pub mtype: Option<&'a str>,
    /// 本轮实际检查的站点摘要，写入活动。
    pub site_facts: &'a [Value],
    /// 触发来源：`automatic` 或 `manual`。
    pub source: &'a str,
}

/// 订阅匹配轮次。
#[derive(Clone)]
pub struct MatchRound {
    /// 订阅链，须带媒体库存在性与下载。
    pub chain: SubscribeChain,
    /// 活动存取。
    pub activity: ActivityService,
    /// 全进程共用的互斥状态。
    pub shared: MatchShared,
    /// 共享候选所在的缓存，重新识别的结论写回这里。
    pub sites: Arc<dyn RefreshSites>,
    /// 当前订阅模式。
    pub kind: CacheKind,
}

impl std::fmt::Debug for MatchRound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MatchRound").finish_non_exhaustive()
    }
}

/// 一轮里各订阅共用的事实。
struct RoundState<'a> {
    index: CandidateIndex,
    facts: FreshFacts,
    summary: MatchSummary,
    run_id: String,
    site_facts: &'a [Value],
    source: &'a str,
}

/// 停止原因：超过执行时限优先于停机。
fn stop_reason(lease: &ExecutionLease, host: &dyn CheckHost) -> Option<&'static str> {
    if lease.is_expired() {
        Some("ttl_timeout")
    } else if host.stopped() {
        Some("cancelled")
    } else {
        None
    }
}

const fn outcome_name(outcome: RoundOutcome) -> &'static str {
    match outcome {
        RoundOutcome::Completed => "completed",
        RoundOutcome::Skipped => "skipped",
        _ => "failed",
    }
}

#[allow(clippy::cast_precision_loss)]
fn position(done: usize, total: usize) -> f64 {
    20.0 + done as f64 / total as f64 * 80.0
}

const fn finished_text(summary: &MatchSummary) -> &'static str {
    if summary.finished() < summary.total {
        "订阅资源检查已停止，部分订阅这次未检查"
    } else if summary.failed != 0 {
        "订阅资源检查结束，部分订阅没有完成"
    } else if summary.skipped != 0 {
        "订阅资源检查完成，部分订阅这次未检查"
    } else {
        "订阅资源检查完成"
    }
}

impl MatchRound {
    /// 匹配全部订阅中与待定的订阅；没有共享候选时只记录这一事实。
    ///
    /// 单条订阅失败写入它的日志与活动并计入汇总，不作为错误返回。
    ///
    /// # Errors
    ///
    /// 订阅列表无法读取。
    pub async fn run(&self, batch: MatchBatch<'_>, host: &dyn CheckHost) -> SubscribeResult<()> {
        if batch.candidates.is_empty() {
            for subscribe in self.chain.searchable(batch.mtype).await? {
                self.note(&subscribe, &batch, |run| {
                    run.set_detail("reason", json!("本轮没有可供此订阅匹配的共享候选"));
                })
                .await;
            }
            tracing::warn!("当前没有可检查的订阅资源");
            host.progress(100.0, "当前没有可检查的订阅资源", None);
            return Ok(());
        }
        host.progress(0.0, "正在整理订阅资源 ...", None);
        let summary =
            MatchSummary::from_candidates(batch.candidates.iter().map(|(_, items)| items.len()));
        let waited = tokio::time::timeout(EXECUTION_TTL, self.shared.matching.lock()).await;
        let Ok(_guard) = waited else {
            tracing::error!("订阅资源检查等待时间过长，本次不再重复开始");
            host.progress(100.0, "订阅资源检查正在进行，本次不再重复开始", None);
            return Ok(());
        };
        self.run_locked(batch, summary, host).await
    }

    /// 记录一条没有进入匹配的活动。
    pub(crate) async fn note(
        &self,
        subscribe: &SubscriptionSnapshot,
        batch: &MatchBatch<'_>,
        fill: impl FnOnce(&mp_subscribe::round::ActivityRun),
    ) {
        let work = |run: Arc<mp_subscribe::round::ActivityRun>| async move {
            run.set_count("sites", count(batch.site_facts.len()));
            run.set_detail("sites", json!(batch.site_facts));
            fill(&run);
            Ok::<_, MissingError>(())
        };
        let scope = self
            .activity
            .scope(subscribe, "refresh", batch.source, None, work);
        // 活动写入失败由活动服务记日志，这里没有其他错误
        let _ = scope.await;
    }

    async fn run_locked(
        &self,
        batch: MatchBatch<'_>,
        mut summary: MatchSummary,
        host: &dyn CheckHost,
    ) -> SubscribeResult<()> {
        let started = Instant::now();
        let subscribes = self.chain.searchable(batch.mtype).await?;
        let candidates = recognition_candidates(batch.candidates, &subscribes);
        let stopped = || host.stopped();
        let (candidates, changed) = self.chain.identify_candidates(candidates, &stopped).await;
        if !changed.is_empty() {
            match self.sites.remember(&changed, self.kind).await {
                Ok(saved) => tracing::debug!("重新识别的结果已写回资源缓存：{saved} 条"),
                // 只影响下一轮是否跳过，不中断本轮匹配。
                Err(error) => {
                    tracing::warn!("重新识别的结果写回资源缓存失败：{}", redact(&error));
                }
            }
        }
        let total = subscribes.len();
        summary.total = total;
        tracing::info!("{}", summary.start_log());
        host.progress(
            20.0,
            &format!("资源整理完成，开始检查 {total} 个订阅 ..."),
            Some(summary.as_data(None)),
        );
        let mut state = RoundState {
            index: CandidateIndex::new(candidates),
            facts: FreshFacts::default(),
            summary,
            run_id: new_hex(),
            site_facts: batch.site_facts,
            source: batch.source,
        };
        for (index, listed) in subscribes.iter().enumerate() {
            if host.stopped() {
                break;
            }
            host.progress(
                position(index, total),
                &format!("正在检查订阅（{}/{total}）{} ...", index + 1, listed.name),
                Some(state.summary.as_data(Some(listed.id))),
            );
            let run_id = state.run_id.clone();
            let work = self.check(listed, &mut state, host);
            Box::pin(subscription_log_scope(
                listed.id,
                "rss",
                Some(&run_id),
                work,
            ))
            .await;
        }
        let summary = state.summary;
        host.progress(100.0, finished_text(&summary), Some(summary.as_data(None)));
        tracing::info!("{}", summary.finish_log(started.elapsed()));
        Ok(())
    }

    /// 在订阅自己的日志作用域内检查一条订阅，并收口准入、错误与进度。
    async fn check(
        &self,
        listed: &SubscriptionSnapshot,
        state: &mut RoundState<'_>,
        host: &dyn CheckHost,
    ) {
        tracing::info!(
            scope_only = true,
            "开始 RSS 资源检查：{}，本轮共享候选 {} 个",
            listed.name,
            state.summary.candidate_count
        );
        let ttl = EXECUTION_TTL.as_secs_f64();
        let lease = self.shared.admission.try_acquire(listed.id, "match", ttl);
        let (outcome, reason) = if let Some(lease) = lease {
            let result = self.execute(listed, state, &lease, host).await;
            if !lease.release() {
                state.summary.release_failures += 1;
                tracing::error!(
                    "订阅 {} 的搜索状态没有正常恢复，系统稍后会继续检查",
                    listed.id
                );
            }
            result
        } else {
            tracing::debug!("订阅 {} 正在处理中，本次不再重复检查资源", listed.name);
            (RoundOutcome::Skipped, Some("admission_conflict"))
        };
        state.summary.record(Some(outcome), reason);
        tracing::info!(
            scope_only = true,
            "本轮 RSS 检查结束：{}，原因：{}；检查完成不代表订阅完成",
            outcome_name(outcome),
            reason.unwrap_or("正常结束")
        );
        let (finished, total) = (state.summary.finished(), state.summary.total);
        host.progress(
            position(finished, total),
            &format!("已检查订阅（{finished}/{total}）"),
            Some(state.summary.as_data(None)),
        );
    }

    /// 取得准入后重新读取订阅再匹配：等待期间可能已被删除、暂停或修改。
    async fn execute(
        &self,
        listed: &SubscriptionSnapshot,
        state: &mut RoundState<'_>,
        lease: &ExecutionLease,
        host: &dyn CheckHost,
    ) -> (RoundOutcome, Option<&'static str>) {
        let current = match self.chain.current(listed.id).await {
            Ok(Some(current)) => current,
            Ok(None) => {
                tracing::debug!("订阅 {} 已删除，本次不再检查资源", listed.id);
                return (RoundOutcome::Skipped, Some("not_eligible"));
            }
            Err(error) => {
                tracing::error!("订阅 {} 检查资源时出错：{error}", listed.name);
                return (RoundOutcome::Failed, Some("error"));
            }
        };
        if !matches!(current.state.as_str(), "R" | "P") {
            tracing::debug!("订阅 {} 当前不需要检查资源，本次跳过", current.name);
            return (RoundOutcome::Skipped, Some("not_eligible"));
        }
        if let Some(reason) = stop_reason(lease, host) {
            tracing::debug!("订阅 {} 的资源检查已停止", current.name);
            return (RoundOutcome::Skipped, Some(reason));
        }
        let name = current.name.clone();
        match self.match_one(current, state, lease, host).await {
            Ok(MatchOutcome::Completed) => (RoundOutcome::Completed, None),
            Ok(MatchOutcome::Skipped) => (
                RoundOutcome::Skipped,
                stop_reason(lease, host).or(Some("business_skip")),
            ),
            Err(error) => {
                let error = redact(&error.to_string());
                tracing::error!("订阅 {name} 检查资源时出错：{error}");
                (RoundOutcome::Failed, Some("error"))
            }
        }
    }

    /// 在本轮活动里先核对待确认提交，再匹配。
    async fn match_one(
        &self,
        subscribe: SubscriptionSnapshot,
        state: &mut RoundState<'_>,
        lease: &ExecutionLease,
        host: &dyn CheckHost,
    ) -> Result<MatchOutcome, MissingError> {
        let RoundState {
            index,
            facts,
            summary,
            site_facts,
            source,
            ..
        } = state;
        let discovered = if summary.candidate_count == 0 {
            index.len()
        } else {
            summary.candidate_count
        };
        let sites = if site_facts.is_empty() {
            index.sites()
        } else {
            site_facts.len()
        };
        let stopped = || lease.is_expired() || host.stopped();
        let owner = subscribe.clone();
        let work = |run: Arc<mp_subscribe::round::ActivityRun>| async move {
            run.set_count("discovered", count(discovered));
            run.set_count("sites", count(sites));
            run.set_detail("sites", json!(site_facts));
            run.set_detail("candidate_scope", json!("shared"));
            let reconciled = self
                .chain
                .reconcile_pending_downloads(None, Some(subscribe.id))
                .await?;
            let subscribe = if reconciled.confirmed.is_empty() {
                subscribe
            } else {
                match self.chain.current(subscribe.id).await? {
                    Some(current) => current,
                    None => return Ok(MatchOutcome::Completed),
                }
            };
            let matching = self.chain.match_subscription(MatchRequest {
                subscribe,
                index,
                facts,
                run: &run,
                stopped: &stopped,
            });
            let outcome = Box::pin(matching).await?;
            if outcome == MatchOutcome::Skipped {
                run.set_status("cancelled");
            }
            Ok(outcome)
        };
        Box::pin(self.activity.scope(&owner, "refresh", source, None, work)).await
    }

    /// 候选刷新整体失败时为相关订阅记录未进入匹配的事实（Python `_record_refresh_failure`）。
    pub(crate) async fn record_refresh_failure(
        &self,
        batch: &MatchBatch<'_>,
        started_at: jiff::Timestamp,
    ) -> SubscribeResult<()> {
        for subscribe in self.chain.searchable(batch.mtype).await? {
            self.note(&subscribe, batch, |run| {
                run.set_started_at(&activity_time(started_at));
                run.set_status("failed");
                run.set_detail("phase", json!("refresh_failed"));
                run.set_detail(
                    "reason",
                    json!("本轮站点候选刷新失败，尚未进入订阅匹配；请查看运行日志了解原因"),
                );
            })
            .await;
        }
        Ok(())
    }
}

fn count(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}
