//! 刷新入口（Python `SubscribeChain.refresh`）。
//!
//! 首页抓取模式的定时触发按站点时间片运行（[`crate::poll`]）；手动触发与站点订阅模式立即依次刷新全部相关站点再匹配。
//!
//! 与 Python 的差异：立即刷新时一个站点出错只跳过该站，其余站点照常刷新并匹配，全部失败才算本轮失败；Python 任一站点
//! 出错整轮失败，其他站点已刷新到的候选也不匹配。

use std::sync::Arc;

use jiff::tz::TimeZone;
use mp_media::text::py_str;
use mp_rss::torrents::CacheKind;
use mp_runtime::clock::Clock;
use mp_subscribe::candidates::CandidateGroups;
use mp_subscribe::metadata::CheckHost;
use mp_subscribe::redact;
use serde_json::{Map, Value, json};

use crate::poll::RefreshPoll;
use crate::ports::{RefreshSites, ScheduleStore};
use crate::round::{MatchBatch, MatchRound};
use crate::schedule::RefreshPolicy;

/// 一次刷新的条件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshRequest {
    /// 只刷新并匹配该媒体类型的订阅。
    pub mtype: Option<String>,
    /// 触发来源：`automatic` 或 `manual`。
    pub source: String,
    /// 是否由定时计划触发；只有定时触发才按站点时间片运行。
    pub scheduled: bool,
}

impl Default for RefreshRequest {
    fn default() -> Self {
        Self {
            mtype: None,
            source: "automatic".to_owned(),
            scheduled: false,
        }
    }
}

/// 订阅刷新服务，按当前配置组合。
#[derive(Clone)]
pub struct RefreshService {
    /// 匹配轮次。
    pub round: MatchRound,
    /// 站点抓取与共享候选。
    pub sites: Arc<dyn RefreshSites>,
    /// 排程快照。
    pub store: Arc<dyn ScheduleStore>,
    /// 时刻来源。
    pub clock: Arc<dyn Clock>,
    /// 排程时区。
    pub timezone: TimeZone,
    /// 当前订阅模式。
    pub kind: CacheKind,
}

impl std::fmt::Debug for RefreshService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefreshService")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// 把一个阶段的进度映射到整个任务的一段。
struct Stage<'a> {
    host: &'a dyn CheckHost,
    base: f64,
    share: f64,
}

impl CheckHost for Stage<'_> {
    fn stopped(&self) -> bool {
        self.host.stopped()
    }

    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>) {
        self.host
            .progress(self.base + value * self.share, text, data);
    }
}

fn site_data(total: usize, finished: usize) -> Map<String, Value> {
    let mut data = Map::new();
    data.insert("total".into(), total.into());
    data.insert("finished".into(), finished.into());
    data
}

/// 立即刷新的结果。
struct Refreshed {
    candidates: CandidateGroups,
    facts: Vec<Value>,
    error: Option<String>,
}

impl RefreshService {
    /// 刷新订阅涉及的站点并匹配。
    ///
    /// # Errors
    ///
    /// 站点目录、排程或订阅列表无法读取，或立即刷新时全部站点失败；错误文本不含请求地址。
    pub async fn refresh(
        &self,
        request: &RefreshRequest,
        host: &dyn CheckHost,
    ) -> Result<(), String> {
        let result = self.dispatch(request, host).await;
        result.map_err(|error| redact(&error))
    }

    async fn dispatch(&self, request: &RefreshRequest, host: &dyn CheckHost) -> Result<(), String> {
        let mtype = request.mtype.as_deref();
        let sites = self.round.chain.subscribed_sites(mtype).await;
        let Some(sites) = sites.map_err(|error| error.to_string())? else {
            host.progress(100.0, "没有订阅需要刷新", None);
            return Ok(());
        };
        if request.scheduled && self.kind == CacheKind::Spider {
            let Ok(_guard) = self.round.shared.polling.try_lock() else {
                tracing::debug!("上一轮自动刷新尚未结束，合并本次检查");
                return Ok(());
            };
            let policy = RefreshPolicy::new(self.timezone.clone());
            let poll = RefreshPoll::new(
                &self.sites,
                &*self.store,
                &self.round,
                &*self.clock,
                host,
                policy,
            )?;
            return Box::pin(poll.run()).await;
        }
        let started_at = self.clock.now();
        let stage = Stage {
            host,
            base: 0.0,
            share: 0.6,
        };
        let refreshed = self.refresh_all(&sites, &stage).await;
        let batch = MatchBatch {
            candidates: refreshed.candidates,
            mtype,
            site_facts: &refreshed.facts,
            source: &request.source,
        };
        if let Some(error) = refreshed.error {
            if let Err(error) = self.round.record_refresh_failure(&batch, started_at).await {
                tracing::error!("候选刷新失败活动保存失败：{error}");
            }
            return Err(error);
        }
        if host.stopped() {
            tracing::info!("正在停机，已刷新的候选留待下一轮匹配");
            return Ok(());
        }
        let stage = Stage {
            host,
            base: 60.0,
            share: 0.4,
        };
        let matched = Box::pin(self.round.run(batch, &stage)).await;
        matched.map_err(|error| error.to_string())?;
        host.progress(100.0, "订阅刷新完成", None);
        Ok(())
    }

    /// 依次刷新所选站点；同一域名出现多次时后者覆盖前者。
    async fn refresh_all(&self, sites: &[i64], host: &dyn CheckHost) -> Refreshed {
        let mut out = Refreshed {
            candidates: CandidateGroups::new(),
            facts: Vec::new(),
            error: None,
        };
        let indexers = match self.sites.indexers(sites).await {
            Ok(indexers) => indexers,
            Err(error) => {
                out.error = Some(error);
                return out;
            }
        };
        let total = indexers.len();
        let mut last_error = None;
        let mut failed = 0;
        for (index, indexer) in indexers.iter().enumerate() {
            if host.stopped() {
                break;
            }
            let field = |name| indexer.get(name).cloned().unwrap_or(Value::Null);
            let mut data = site_data(total, index);
            data.insert("current".into(), field("id"));
            #[allow(clippy::cast_precision_loss)]
            let value = index as f64 / total as f64 * 100.0;
            let name = py_str(&field("name"));
            host.progress(
                value,
                &format!("正在刷新站点资源（{}/{total}）{name} ...", index + 1),
                Some(data),
            );
            match self.sites.refresh(indexer, self.kind).await {
                Ok(refreshed) => {
                    out.facts.push(Value::Object(refreshed.fact.to_value()));
                    let slot = out
                        .candidates
                        .iter_mut()
                        .find(|(domain, _)| *domain == refreshed.domain);
                    match slot {
                        Some((_, contexts)) => *contexts = refreshed.contexts,
                        None => out.candidates.push((refreshed.domain, refreshed.contexts)),
                    }
                }
                Err(error) => {
                    tracing::error!("站点 {name} 刷新失败，跳过该站点：{}", redact(&error));
                    failed += 1;
                    last_error = Some(error);
                    out.facts.push(json!({
                        "id": field("id"), "name": field("name"), "status": "failed", "attempted": true,
                    }));
                }
            }
        }
        host.progress(
            100.0,
            "站点资源刷新完成",
            Some(site_data(total, out.candidates.len())),
        );
        out.error = last_error.filter(|_| failed == total);
        out
    }
}
