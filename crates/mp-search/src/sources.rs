//! 逐页搜索的来源：站点与实际关键词的组合，以及单页请求（Python `app/chain/search/scan.py` 的
//! `SearchSources`）。手动分页（工单 #74）与订阅逐页搜索（工单 #82）共用。

use std::sync::Arc;

use indexmap::IndexMap;
use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use mp_download::submission::TorrentInfo;
use mp_download::submission::context::media_season;
use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use mp_site_access::SearchOutcome;
use serde_json::Value;

use crate::chain::SearchChain;
use crate::collection::Targets;
use crate::error::SearchError;
use crate::matching::SeasonEpisodes;
use crate::plan::{MediaSearchPlan, keywords, season_episodes, text};
use crate::ports::{AcquireError, BudgetUnavailable, Observation, SiteBudget, WaitReason};
use crate::provider::{Lease, site_keyword, site_request_interval};

/// 订阅搜索同一站点两次请求的最小间隔秒数。
pub const AUTOMATIC_REQUEST_INTERVAL: f64 = 10.0;
/// 插件资源源的站点键。
const PLUGIN: &str = "plugin";

/// 本轮需要的目标：电影为 `movie`，剧集为 `季:集`，不知道具体集号时为整季 `季:season`。
#[must_use]
pub fn search_targets(plan: &MediaSearchPlan) -> Targets {
    if plan.media.media_type() == Some(MediaType::Movie) {
        return Targets::from(["movie".to_owned()]);
    }
    let mut targets = Targets::new();
    for (season, missing) in plan
        .no_exists
        .iter()
        .flat_map(IndexMap::values)
        .flat_map(IndexMap::iter)
    {
        let total = missing.total_episode.unwrap_or(0);
        if !missing.episodes.is_empty() {
            targets.extend(missing.episodes.iter().map(|ep| format!("{season}:{ep}")));
        } else if total != 0 && total < 9999 {
            let start = missing
                .start_episode
                .filter(|start| *start != 0)
                .unwrap_or(1);
            let before = targets.len();
            targets.extend((start.max(1)..=total).map(|ep| format!("{season}:{ep}")));
            if start.max(1) > total && targets.len() == before {
                targets.insert(format!("{season}:season"));
            }
        } else {
            targets.insert(format!("{season}:season"));
        }
    }
    if targets.is_empty() {
        let season = media_season(&plan.media).unwrap_or(1);
        targets.insert(format!("{season}:season"));
    }
    targets
}

/// 一页的原始事实；空列表本身不是末页证据。
#[derive(Debug, Clone, PartialEq)]
pub struct ScanPage {
    /// 本页资源
    pub torrents: Vec<TorrentInfo>,
    /// 请求的观察事实
    pub observation: Observation,
    /// 因预算或流控推迟时允许恢复的 UTC 时间文本
    pub retry_at: Option<String>,
    /// 推迟的原因
    pub wait_reason: Option<WaitReason>,
    /// 站点预算拒绝本次请求的说明
    pub unavailable: Option<BudgetUnavailable>,
}

impl ScanPage {
    const fn done(torrents: Vec<TorrentInfo>, observation: Observation) -> Self {
        Self {
            torrents,
            observation,
            retry_at: None,
            wait_reason: None,
            unavailable: None,
        }
    }
}

/// 一个来源的查询。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceQuery {
    /// 站点键（站点编号文本，插件资源源为 `plugin`）
    pub site: String,
    /// 实际使用的搜索词
    pub keyword: String,
}

/// 固定本轮站点与关键词的搜索来源。来源键为 `站点键:搜索词`。
#[derive(Debug)]
pub struct SearchSources {
    chain: SearchChain,
    media: MediaInfo,
    /// 站点键到索引配置，按目录顺序
    pub sites: IndexMap<String, Value>,
    /// 本次搜索的季集范围；`None` 表示不限
    pub season_episodes: Option<SeasonEpisodes>,
    /// 依次使用的名称
    pub keywords: Vec<String>,
    /// 下一个要加入的名称序号
    pub keyword_index: usize,
    /// 已加入的来源
    pub queries: IndexMap<String, SourceQuery>,
}

impl SearchSources {
    /// 按计划选定站点与名称；此时还没有来源，用 [`Self::add_keywords`] 加入。
    ///
    /// # Errors
    ///
    /// 站点目录或系统配置不可用。
    pub async fn new(chain: &SearchChain, plan: &MediaSearchPlan) -> Result<Self, SearchError> {
        let sites: IndexMap<String, Value> = chain
            .indexers(&plan.sites)
            .await?
            .into_iter()
            .filter_map(|site| Some((site.get("id")?.as_i64()?.to_string(), site)))
            .collect();
        if let Some(activity) = &chain.activity {
            let ids: Vec<i64> = sites.keys().filter_map(|id| id.parse().ok()).collect();
            activity.plan_sites(&ids);
        }
        let limit = (chain.deps.settings)().max_name_limit;
        let keywords = match text(&plan.media, "imdb_id").filter(|_| plan.by_imdb_id) {
            Some(id) => vec![id],
            None => keywords(&plan.media, plan.keyword.as_deref(), limit),
        };
        Ok(Self {
            chain: chain.clone(),
            media: plan.media.clone(),
            sites,
            season_episodes: season_episodes(&plan.media, plan.no_exists.as_ref()),
            keywords,
            keyword_index: 0,
            queries: IndexMap::new(),
        })
    }

    /// 加入下一个（`all_names` 时为其余全部）名称对应的来源，返回新增的来源键。
    pub fn add_keywords(&mut self, all_names: bool) -> Vec<String> {
        let mut added = Vec::new();
        while let Some(keyword) = self.keywords.get(self.keyword_index) {
            self.keyword_index += 1;
            let sources = self
                .sites
                .iter()
                .map(|(id, site)| (id.as_str(), site_keyword(site, keyword, Some(&self.media))))
                .chain([(PLUGIN, keyword.clone())]);
            for (site, keyword) in sources {
                let key = format!("{site}:{keyword}");
                if !self.queries.contains_key(&key) {
                    let site = site.to_owned();
                    self.queries
                        .insert(key.clone(), SourceQuery { site, keyword });
                    added.push(key);
                }
            }
            if !all_names {
                break;
            }
        }
        added
    }

    /// 来源是否支持分页；插件资源源只有一页。
    #[must_use]
    pub fn pageable(&self, key: &str) -> bool {
        self.queries.get(key).is_some_and(|query| {
            self.sites.get(&query.site).is_some_and(|site| {
                self.chain
                    .deps
                    .sites
                    .page_size(site, &query.keyword)
                    .is_some()
            })
        })
    }

    /// 请求来源的指定页；给出 `budget` 时先认领站点预算。丢弃返回的 future 即取消并归还租约。
    ///
    /// # Errors
    ///
    /// 来源不存在、订阅搜索已取消，或预算状态无法读写。
    pub async fn fetch(
        &self,
        key: &str,
        page: i64,
        budget: Option<&Arc<dyn SiteBudget>>,
    ) -> Result<ScanPage, SearchError> {
        let query = self
            .queries
            .get(key)
            .ok_or_else(|| SearchError::Page("搜索来源无效，请重新搜索".to_owned()))?;
        // 未知类型可能被站点解释为电影分区，按未指定处理。
        let mtype = self
            .media
            .media_type()
            .filter(|mtype| *mtype != MediaType::Unknown);
        let Some((site_id, site)) = query
            .site
            .parse::<i64>()
            .ok()
            .zip(self.sites.get(&query.site))
        else {
            let torrents = self
                .chain
                .deps
                .plugins
                .search(&query.keyword, mtype, 0)
                .await;
            if let Some(activity) = &self.chain.activity {
                activity.discover(torrents.len());
            }
            let observation = Observation {
                attempted: true,
                outcome: SearchOutcome::Success,
                error: None,
                raw_count: Some(torrents.len()),
                has_more: Some(false),
            };
            return Ok(ScanPage::done(torrents, observation));
        };
        let lease = match budget {
            None => None,
            Some(budget) => {
                let interval = AUTOMATIC_REQUEST_INTERVAL.max(site_request_interval(site));
                match budget.acquire(site_id, interval).await {
                    Ok(claim) => Some(Lease::new(budget, claim)),
                    Err(AcquireError::Cancelled) => return Err(SearchError::Cancelled),
                    Err(AcquireError::Failed(error)) => return Err(SearchError::Budget(error)),
                    Err(AcquireError::Unavailable(error)) => {
                        return Ok(self.unavailable(site, error));
                    }
                }
            }
        };
        let (torrents, observation) = self
            .chain
            .request_page(site, &query.keyword, mtype, page)
            .await;
        self.chain.record_site(
            site_id,
            site,
            torrents.len(),
            observation.outcome.as_str(),
            Some(observation.attempted),
        );
        let mut result = ScanPage::done(torrents, observation);
        let mut deferral = 0.0;
        if result.observation.outcome == SearchOutcome::Deferred {
            deferral = self
                .chain
                .backoff(site, result.observation.error.as_deref());
            if deferral <= 0.0 {
                deferral = AUTOMATIC_REQUEST_INTERVAL;
            }
            result.retry_at = Some(utc_after(self.chain.deps.clock.now(), deferral));
            result.wait_reason = Some(WaitReason::RateLimit);
        } else if let Some(budget) = budget {
            budget.record_request(site_id, result.torrents.len());
            if result.observation.outcome == SearchOutcome::Success {
                budget.record_success(site_id);
            }
        }
        if let Some(lease) = lease {
            lease
                .finish(&result.observation, deferral)
                .await
                .map_err(SearchError::Budget)?;
        }
        Ok(result)
    }

    fn unavailable(&self, site: &Value, error: BudgetUnavailable) -> ScanPage {
        // 出错暂停的站本轮直接跳过，活动里记为失败，不显示成等待继续。
        let status = if error.wait_reason == Some(WaitReason::Failing) {
            "failed"
        } else {
            "waiting"
        };
        self.chain.record_site(error.site_id, site, 0, status, None);
        ScanPage {
            torrents: Vec::new(),
            observation: Observation::skipped(Some(error.to_string())),
            retry_at: Some(error.retry_at.clone()),
            wait_reason: error.wait_reason,
            unavailable: Some(error),
        }
    }
}

/// `seconds` 秒后的 UTC 时间（Python `isoformat(timespec="seconds")`）。
fn utc_after(now: Timestamp, seconds: f64) -> String {
    let at = SignedDuration::try_from_secs_f64(seconds)
        .ok()
        .and_then(|delay| now.checked_add(delay).ok())
        .unwrap_or(Timestamp::MAX);
    at.to_zoned_datetime(TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S+00:00")
        .to_string()
}
