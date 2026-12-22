//! 分页搜索的收集与连续进度（Python `app/domain/search.py`），不依赖站点请求或持久化。
//!
//! 目标键的写法：电影为 `movie`，剧集为 `季:集`，整季为 `季:season`。

use std::collections::{BTreeMap, BTreeSet};

use indexmap::IndexMap;
use mp_core::pyjson::{self, DumpOptions};
use mp_download::submission::TorrentInfo;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

/// 来源距上次请求超过该秒数（中断后恢复）时，先接着拉原来的下一页，再重拉一次第一页补入新资源。
pub const HEAD_REFRESH_SECONDS: f64 = 900.0;
/// 每个来源最多请求的页数。
pub const MAX_SEARCH_PAGES: i64 = 20;
/// 精确查询连续这么多页都明确不匹配时停止该来源；不当作站点的真实末页。
pub const UNMATCHED_PAGE_LIMIT: u32 = 3;

/// 目标集合。
pub type Targets = BTreeSet<String>;

/// 资源去重键：`站点名_标题_描述`（缺失写成 `None`）。
#[must_use]
pub fn search_resource_id(torrent: &TorrentInfo) -> String {
    let part = |value: Option<String>| value.unwrap_or_else(|| "None".to_owned());
    format!(
        "{}_{}_{}",
        part(torrent.site_name()),
        part(torrent.title()),
        part(torrent.description())
    )
}

/// 整页摘要：保留顺序与重复项；空页为 `None`。
#[must_use]
pub fn search_page_signature<S: AsRef<str>>(
    resource_ids: impl IntoIterator<Item = S>,
) -> Option<String> {
    let ids: Vec<Value> = resource_ids
        .into_iter()
        .map(|id| Value::from(id.as_ref()))
        .collect();
    if ids.is_empty() {
        return None;
    }
    let text = pyjson::dumps(
        &Value::Array(ids),
        &DumpOptions {
            ensure_ascii: false,
            ..DumpOptions::PYTHON_DEFAULT
        },
    );
    Some(
        Sha256::digest(text.as_bytes())
            .iter()
            .fold(String::new(), |out, byte| format!("{out}{byte:02x}")),
    )
}

/// 一条资源的匹配证据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceEvidence {
    /// 资源去重键
    pub resource_id: String,
    /// 资源覆盖的目标；`None` 表示识别还不能给出结论
    pub targets: Option<Targets>,
    /// 资源覆盖的各季最大集号（不限于本轮缺集）
    pub latest: Vec<(String, i64)>,
}

/// 收集一页的条件。
#[derive(Debug, Clone, Copy, Default)]
pub struct PageFacts {
    /// 页号
    pub page: i64,
    /// 是否已到末页
    pub exhausted: bool,
    /// 当前时间戳（秒）
    pub now: f64,
    /// 页内有同一作品的其他季集
    pub matched_work: bool,
    /// 连续不匹配时提前停止
    pub stop_unmatched: bool,
}

/// 一个来源的连续页进度；重拉第一页只补入新资源，不拼接缺席证据。
#[derive(Debug, Clone, Default, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SourceCursor {
    /// 下次请求的页号（从 0 开始）
    pub next_page: i64,
    /// 已到末页
    pub exhausted: bool,
    /// 已失败并停止本轮请求
    pub failed: bool,
    /// 在确定的识别结果中出现过的目标
    pub seen: Targets,
    /// 已有连续页证据表明无需继续搜索的目标
    pub closed: Targets,
    /// 是否返回过任何资源
    pub found: bool,
    /// 上次收到页面结果的时间戳（秒）
    pub last_request_at: f64,
    /// 中断恢复后待重拉第一页
    pub refresh_pending: bool,
    /// 下一次请求是否补拉第一页
    pub head_refresh: bool,
    /// 上一页的整页摘要
    pub last_page_signature: Option<String>,
    /// 最近一次失败的说明
    pub error: Option<String>,
    /// 最近一次失败的分类
    pub failure_outcome: Option<String>,
    /// 当前来源的页数上限；`None`（或 0）使用全局上限
    pub page_limit: Option<i64>,
    /// 见过目标作品的任何资源
    pub matched_work: bool,
    /// 从未匹配目标作品时，连续出现的明确不匹配页数
    pub unmatched_pages: u32,
}

impl SourceCursor {
    /// 已到页数上限或异常查询早停；不代表站点搜尽。
    #[must_use]
    pub fn limit_reached(&self) -> bool {
        let limit = self
            .page_limit
            .filter(|limit| *limit != 0)
            .unwrap_or(MAX_SEARCH_PAGES);
        self.next_page >= limit.min(MAX_SEARCH_PAGES)
            || self.unmatched_pages >= UNMATCHED_PAGE_LIMIT
    }

    /// 只累计从未命中作品的明确不匹配连续页；含未知资源的页打断计数，补拉第一页不增加计数。
    fn observe_matches(&mut self, evidence: &[ResourceEvidence], facts: &PageFacts) {
        self.matched_work = self.matched_work
            || facts.matched_work
            || !self.seen.is_empty()
            || evidence.iter().any(|item| {
                item.targets.as_ref().is_some_and(|t| !t.is_empty()) || !item.latest.is_empty()
            });
        if self.matched_work
            || !facts.stop_unmatched
            || evidence.iter().any(|item| item.targets.is_none())
        {
            self.unmatched_pages = 0;
        } else if !self.head_refresh {
            self.unmatched_pages = if evidence.is_empty() {
                0
            } else {
                self.unmatched_pages + 1
            };
        }
    }

    /// 下一次要请求的页号；中断超过门槛后先拉原来的下一页，再重拉第一页。
    pub fn page_to_request(&mut self, now: f64) -> i64 {
        if !self.refresh_pending
            && !self.head_refresh
            && self.next_page != 0
            && now - self.last_request_at >= HEAD_REFRESH_SECONDS
        {
            self.refresh_pending = true;
        }
        if self.head_refresh { 0 } else { self.next_page }
    }

    /// 请求失败时放弃本次重拉第一页。
    pub fn cancel_head_refresh(&mut self) {
        self.refresh_pending = false;
        self.head_refresh = false;
    }

    /// 收集一页；含未知资源的页照常推进，但不作为任何目标的缺席证据。
    ///
    /// # Errors
    ///
    /// 页号不是当前连续页。
    pub fn accept_page(
        &mut self,
        facts: &PageFacts,
        evidence: &[ResourceEvidence],
        targets: &Targets,
    ) -> Result<(), String> {
        self.last_request_at = facts.now;
        self.error = None;
        self.observe_matches(evidence, facts);
        self.found = self.found || (self.head_refresh && !evidence.is_empty());
        if self.head_refresh {
            // 重拉的第一页只补入新资源，不和历史进度拼成“下一页没有该集”的缺席证据。
            self.head_refresh = false;
            return Ok(());
        }
        if facts.page != self.next_page {
            return Err("搜索结果不是当前连续页".to_owned());
        }
        let mut evidence = evidence;
        let mut exhausted = facts.exhausted;
        let mut signature = search_page_signature(evidence.iter().map(|item| &item.resource_id));
        if signature.is_some() && signature == self.last_page_signature {
            // 与上一页完全相同：站点越过末页或不支持分页，按空页即末页处理。
            (evidence, signature, exhausted) = (&[], None, true);
        }
        self.found = self.found || !evidence.is_empty();
        let effective: Targets = evidence
            .iter()
            .filter_map(|item| item.targets.as_ref())
            .flatten()
            .cloned()
            .collect();
        if evidence.iter().all(|item| item.targets.is_some()) {
            let absent: Vec<String> = self
                .seen
                .intersection(targets)
                .filter(|target| !effective.contains(*target))
                .cloned()
                .collect();
            self.closed.extend(absent);
        }
        self.seen.extend(effective);
        self.next_page = facts.page + 1;
        self.last_page_signature = signature;
        self.exhausted = exhausted;
        if self.refresh_pending {
            self.refresh_pending = false;
            self.head_refresh = !exhausted;
        }
        Ok(())
    }

    /// 该来源是否还要为 `targets` 翻页；`fallback` 中的目标可以重开已关闭的来源，但不能越过页数范围。
    #[must_use]
    pub fn drives_search(&self, targets: &Targets, fallback: &Targets) -> bool {
        !(self.exhausted || self.failed || self.limit_reached())
            && targets
                .iter()
                .any(|target| !self.closed.contains(target) || fallback.contains(target))
    }

    fn finished(&self) -> bool {
        self.exhausted || self.failed || self.limit_reached()
    }
}

/// 各来源共用的目标收集屏障；已结算的目标不再驱动分页。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchCollection {
    /// 本轮需要收集候选的目标
    pub targets: Targets,
    /// 来源标识到分页进度
    pub sources: IndexMap<String, SourceCursor>,
    /// 已提交或确认存在的目标
    pub settled: Targets,
    /// 需要从当前进度继续完整搜索的目标
    pub fallback: Targets,
    /// 本轮任一来源出现过的本作品各季最大集号
    pub released: BTreeMap<String, i64>,
    /// 可用候选全部处于下载冷却而暂缓的目标，仍计入缺失内容
    pub deferred: Targets,
}

fn minus(left: &Targets, right: &Targets) -> Targets {
    left.difference(right).cloned().collect()
}

impl SearchCollection {
    /// 以本轮目标创建。
    #[must_use]
    pub fn new(targets: Targets) -> Self {
        Self {
            targets,
            ..Self::default()
        }
    }

    /// 仍需择优或寻找候选的目标。
    #[must_use]
    pub fn remaining(&self) -> Targets {
        minus(&self.targets, &self.settled)
    }

    /// 记录站点已收录范围，只增不减。
    pub fn observe(&mut self, evidence: &[ResourceEvidence]) {
        for (season, episode) in evidence.iter().flat_map(|item| &item.latest) {
            if *episode > self.released.get(season).copied().unwrap_or(0) {
                self.released.insert(season.clone(), *episode);
            }
        }
    }

    /// 超过各来源已见最大集号的缺集视为站点尚未收录，各来源只查第一页；同季没有任何资源时无法判断。
    #[must_use]
    pub fn unreleased(&self) -> Targets {
        let unreleased = |target: &String| {
            let (season, episode) = target.split_once(':').unwrap_or((target, ""));
            self.released.get(season).is_some_and(|latest| {
                episode
                    .parse::<i64>()
                    .is_ok_and(|episode| episode >= 0 && episode > *latest)
            })
        };
        self.remaining().into_iter().filter(unreleased).collect()
    }

    /// 各来源都已拿到第一页，或已结束、失败、被跳过。
    #[must_use]
    pub fn first_pages_ready(&self) -> bool {
        !self.sources.is_empty()
            && self
                .sources
                .values()
                .all(|source| source.next_page > 0 || source.finished())
    }

    /// 可以择优提交的目标；`full` 时等待所有来源结束。
    #[must_use]
    pub fn ready(&self, full: bool) -> Targets {
        if self.sources.is_empty() {
            return Targets::new();
        }
        let unreleased = if full {
            Targets::new()
        } else {
            self.unreleased()
        };
        minus(&self.remaining(), &self.deferred)
            .into_iter()
            .filter(|target| {
                self.sources.values().all(|source| {
                    source.finished()
                        || (unreleased.contains(target) && source.next_page > 0)
                        || (!full
                            && !self.fallback.contains(target)
                            && source.closed.contains(target))
                })
            })
            .collect()
    }

    /// 还要继续翻页的来源；`full` 时由所有未满足目标驱动。
    #[must_use]
    pub fn active_sources(&self, full: bool) -> Vec<String> {
        let searchable = minus(&self.remaining(), &self.deferred);
        let (driving, fallback) = if full {
            (searchable.clone(), searchable.clone())
        } else {
            (
                minus(&searchable, &self.unreleased()),
                minus(&self.fallback, &self.deferred),
            )
        };
        self.sources
            .iter()
            .filter(|(_, source)| {
                let targets = if source.next_page == 0 {
                    &searchable
                } else {
                    &driving
                };
                source.drives_search(targets, &fallback)
            })
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// 仍值得在本轮继续寻找的目标。
    #[must_use]
    pub fn pending(&self) -> Targets {
        minus(
            &minus(&self.remaining(), &self.unreleased()),
            &self.deferred,
        )
    }

    /// 结算已确认提交或已经存在的目标。
    pub fn settle(&mut self, targets: &Targets) {
        self.settled
            .extend(targets.intersection(&self.targets).cloned());
        self.fallback.retain(|target| !targets.contains(target));
        self.deferred.retain(|target| !targets.contains(target));
    }

    /// 没有合格候选或明确失败后，从来源当前进度继续完整搜索；站点未收录的目标不翻页。
    pub fn deepen(&mut self, targets: &Targets) {
        let pending = self.pending();
        self.fallback
            .extend(targets.intersection(&pending).cloned());
    }
}
