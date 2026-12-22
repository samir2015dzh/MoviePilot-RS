//! 首页抓取模式的自动刷新（Python `app/chain/subscribe/poll.py`）：有限并发访问到期站点，刷新到的候选合并后匹配全部
//! 订阅。
//!
//! 排程快照在派发、收集与匹配后保存，只含站点编号、时刻与结果计数。停机时不再派发与匹配，在途站点最多再等
//! [`STOP_GRACE`]，之后放弃；放弃的站点已预留最短间隔，重启后不会立即重试。

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use jiff::Timestamp;
use mp_rss::torrents::{CacheKind, SiteFact};
use mp_runtime::clock::{Clock, truncate_micros};
use mp_subscribe::metadata::CheckHost;
use mp_subscribe::redact;
use serde_json::{Map, Value, json};
use tokio::task::{Id, JoinSet};
use tokio::time::Instant;

use crate::ports::{RefreshSites, ScheduleStore};
use crate::round::{MatchBatch, MatchRound};
use crate::schedule::{RefreshPolicy, RefreshSchedule, SiteResult};

/// 等待在途站点时重新检查到期站点的间隔。
const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// 等待期间查看停止标志的间隔。
const STOP_CHECK: Duration = Duration::from_millis(500);
/// 停机后等待在途站点的上限。
pub const STOP_GRACE: Duration = Duration::from_secs(10);
/// 匹配前暂存的结果字段；不保存站点名称、资源、下载地址或错误原文。
const FACT_FIELDS: [&str; 7] = [
    "id",
    "status",
    "attempted",
    "candidates",
    "new_candidates",
    "seconds",
    "retry_after",
];

fn kept(fact: &Map<String, Value>) -> Map<String, Value> {
    fact.iter()
        .filter(|(name, _)| FACT_FIELDS.contains(&name.as_str()))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// 刷新失败、没有事实可用时的结论。
fn failed_fact(site_id: i64) -> Map<String, Value> {
    let mut fact = Map::new();
    fact.insert("id".into(), site_id.into());
    fact.insert("status".into(), "failed".into());
    fact.insert("attempted".into(), true.into());
    fact
}

fn result_of(fact: &Map<String, Value>) -> SiteResult<'_> {
    let field = |name| fact.get(name);
    SiteResult {
        status: field("status").and_then(Value::as_str).unwrap_or("failed"),
        attempted: field("attempted").and_then(Value::as_bool).unwrap_or(true),
        retry_after: field("retry_after").and_then(Value::as_f64).unwrap_or(0.0),
    }
}

/// 一轮自动刷新，持有在途的站点任务直到真实结束。
pub(crate) struct RefreshPoll<'a> {
    sites: &'a Arc<dyn RefreshSites>,
    store: &'a dyn ScheduleStore,
    round: &'a MatchRound,
    clock: &'a dyn Clock,
    host: &'a dyn CheckHost,
    schedule: RefreshSchedule,
    saved: Option<Value>,
    tasks: JoinSet<Result<SiteFact, String>>,
    pending: HashMap<Id, (i64, Timestamp)>,
    facts: IndexMap<i64, Map<String, Value>>,
    finished: usize,
}

impl<'a> RefreshPoll<'a> {
    /// 从保存的排程恢复。
    pub(crate) fn new(
        sites: &'a Arc<dyn RefreshSites>,
        store: &'a dyn ScheduleStore,
        round: &'a MatchRound,
        clock: &'a dyn Clock,
        host: &'a dyn CheckHost,
        policy: RefreshPolicy,
    ) -> Result<Self, String> {
        let saved = store.load()?;
        let schedule = RefreshSchedule::new(policy, saved.as_ref());
        let facts = saved
            .as_ref()
            .and_then(|saved| saved.get("pending_facts")?.as_array())
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .filter_map(|fact| Some((fact.get("id")?.as_i64()?, kept(fact))))
            .filter(|(id, _)| schedule.contains(*id))
            .collect();
        Ok(Self {
            sites,
            store,
            round,
            clock,
            host,
            schedule,
            saved,
            tasks: JoinSet::new(),
            pending: HashMap::new(),
            facts,
            finished: 0,
        })
    }

    fn now(&self) -> Timestamp {
        truncate_micros(self.clock.now())
    }

    /// 访问到期站点直到没有在途工作；无论是否出错都先收尾在途站点并保存排程。
    pub(crate) async fn run(mut self) -> Result<(), String> {
        let result = self.cycle().await;
        let drained = self.drain().await;
        result.and(drained)
    }

    async fn cycle(&mut self) -> Result<(), String> {
        loop {
            let sites = self.round.chain.subscribed_sites(None).await;
            let Some(sites) = sites.map_err(|error| error.to_string())? else {
                break;
            };
            if self.host.stopped() {
                break;
            }
            let indexers: IndexMap<i64, Value> = self
                .sites
                .indexers(&sites)
                .await?
                .into_iter()
                .filter_map(|indexer| Some((indexer.get("id")?.as_i64()?, indexer)))
                .collect();
            self.dispatch(&indexers)?;
            if self.schedule.matching_due(self.now()) && !self.host.stopped() {
                self.match_candidates(&indexers).await?;
            }
            if self.pending.is_empty() {
                break;
            }
            self.wait(POLL_INTERVAL, true).await?;
        }
        self.report();
        Ok(())
    }

    /// 停机时限时等待，其余情况等到在途站点全部结束。
    async fn drain(&mut self) -> Result<(), String> {
        let mut stopped_at = None;
        while !self.pending.is_empty() {
            if self.host.stopped() {
                let since = *stopped_at.get_or_insert_with(Instant::now);
                if since.elapsed() >= STOP_GRACE {
                    tracing::warn!("正在停机，放弃 {} 个在途站点的刷新", self.pending.len());
                    self.tasks.shutdown().await;
                    self.pending.clear();
                    break;
                }
            }
            self.wait(STOP_CHECK, false).await?;
        }
        self.save()
    }

    /// 等待任一在途站点完成；`until_stopped` 时停机立即返回。
    async fn wait(&mut self, limit: Duration, until_stopped: bool) -> Result<(), String> {
        let deadline = Instant::now() + limit;
        let mut joined = None;
        while joined.is_none() && Instant::now() < deadline {
            if until_stopped && self.host.stopped() {
                return Ok(());
            }
            let step = STOP_CHECK.min(deadline.saturating_duration_since(Instant::now()));
            joined = tokio::time::timeout(step, self.tasks.join_next_with_id())
                .await
                .ok()
                .flatten();
        }
        let Some(first) = joined else {
            return Ok(());
        };
        self.collect(first);
        while let Some(next) = self.tasks.try_join_next_with_id() {
            self.collect(next);
        }
        self.save()?;
        self.report();
        Ok(())
    }

    /// 按等待时间派发到期站点；已在途的站点只保留一次到期机会。
    fn dispatch(&mut self, indexers: &IndexMap<i64, Value>) -> Result<(), String> {
        let now = self.now();
        let active: BTreeSet<i64> = self.pending.values().map(|(id, _)| *id).collect();
        let known = indexers.keys().chain(&active).copied().collect();
        for site_id in self.schedule.due(&known, now) {
            if self.pending.len() >= self.schedule.policy().concurrency || self.host.stopped() {
                break;
            }
            let Some(indexer) = indexers
                .get(&site_id)
                .filter(|_| !active.contains(&site_id))
            else {
                continue;
            };
            let (sites, indexer) = (Arc::clone(self.sites), indexer.clone());
            let task = self.tasks.spawn(async move {
                let refreshed = sites.refresh(&indexer, CacheKind::Spider).await;
                refreshed.map(|refreshed| refreshed.fact)
            });
            self.pending.insert(task.id(), (site_id, now));
            self.schedule.reserve(site_id, now);
        }
        self.save()
    }

    /// 登记一个站点的结论；失败、超时或恐慌只延后该站点。
    fn collect(&mut self, joined: Result<(Id, Result<SiteFact, String>), tokio::task::JoinError>) {
        let (id, outcome) = match joined {
            Ok((id, outcome)) => (id, outcome),
            Err(error) => (error.id(), Err("任务异常退出".to_owned())),
        };
        let Some((site_id, started)) = self.pending.remove(&id) else {
            return;
        };
        let fact = outcome.map_or_else(
            |error| {
                tracing::error!("站点 {site_id} 自动刷新失败，请检查站点请求日志");
                tracing::debug!("站点 {site_id} 自动刷新失败：{}", redact(&error));
                failed_fact(site_id)
            },
            |fact| fact.to_value(),
        );
        let now = self.now();
        self.schedule
            .finish(site_id, started, result_of(&fact), now);
        self.facts.insert(site_id, kept(&fact));
        self.finished += 1;
    }

    /// 用全部有效站点的共享候选匹配订阅；出错时保留意图，下一轮再试。
    async fn match_candidates(&mut self, indexers: &IndexMap<i64, Value>) -> Result<(), String> {
        let domains: BTreeSet<String> = indexers
            .values()
            .filter_map(|indexer| {
                let domain = indexer.get("domain").and_then(Value::as_str);
                mp_site::domain::site_domain(domain).ok()
            })
            .collect();
        let mut candidates = self.sites.candidates(CacheKind::Spider).await?;
        candidates.retain(|(domain, _)| domains.contains(domain));
        let facts: Vec<Value> = self
            .facts
            .iter()
            .filter_map(|(id, fact)| {
                let mut fact = fact.clone();
                let name = indexers.get(id)?.get("name").cloned();
                fact.insert("name".into(), name.unwrap_or(Value::Null));
                Some(fact.into())
            })
            .collect();
        let batch = MatchBatch {
            candidates,
            mtype: None,
            site_facts: &facts,
            source: "automatic",
        };
        let matched = Box::pin(self.round.run(batch, &Quiet(self.host))).await;
        matched.map_err(|error| error.to_string())?;
        if self.host.stopped() {
            // 停机打断的匹配没有检查完全部订阅，保留意图到下次启动
            return Ok(());
        }
        self.schedule.matched(self.now());
        self.facts.clear();
        self.save()
    }

    /// 保存排程；没有变化时不写。
    fn save(&mut self) -> Result<(), String> {
        let mut snapshot = self.schedule.snapshot();
        if !self.facts.is_empty() {
            let facts = self.facts.values().cloned().map(Value::Object).collect();
            snapshot.insert("pending_facts".into(), Value::Array(facts));
        }
        let snapshot = Value::Object(snapshot);
        if self.saved.as_ref() != Some(&snapshot) {
            self.store.save(&snapshot)?;
            self.saved = Some(snapshot);
        }
        Ok(())
    }

    /// 汇报实际处理的站点数与下一次到期时刻。
    fn report(&self) {
        let text = if self.finished == 0 {
            "暂无到期站点".to_owned()
        } else {
            format!("已刷新 {} 个站点", self.finished)
        };
        let mut data = Map::new();
        data.insert("finished".into(), self.finished.into());
        data.insert("running_sites".into(), self.pending.len().into());
        data.insert("next_refresh_at".into(), json!(self.schedule.next_due()));
        let value = if self.pending.is_empty() { 100.0 } else { 50.0 };
        self.host.progress(value, &text, Some(data));
    }
}

/// 自动刷新的进度只反映站点，匹配过程不单独汇报。
struct Quiet<'a>(&'a dyn CheckHost);

impl CheckHost for Quiet<'_> {
    fn stopped(&self) -> bool {
        self.0.stopped()
    }
}
