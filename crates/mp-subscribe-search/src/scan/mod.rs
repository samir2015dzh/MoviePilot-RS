//! 一条订阅的跨缺集逐页搜索（Python `app/chain/search/scan.py` 的 `SearchScan`）。
//!
//! 每页识别后立即写检查点，再决定续页、择优提交或交还队列；约 60 秒交还一次，由队列恢复。恢复时保留已提交的
//! 目标、已处理的候选与各来源页号，不重复请求和提交。
//!
//! 站点请求、预算与识别来自 [`SearchChain`]；取消与租约、检查点存取、订阅的候选过滤和下载提交由 [`ScanRun`]
//! 提供。
//!
//! 与 Python 的差异：
//!
//! - 检查点损坏时记日志并从第一页重新搜索，Python 抛错使任务失败，且下次仍会失败；
//! - 停机时不等正在进行的站点请求，这一页在恢复后重新请求；Python 等请求返回或超时；
//! - 站点错误写入检查点、日志与任务说明前隐去其中的地址。

mod state;
mod text;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexMap;
use jiff::Timestamp;
use mp_download::submission::DownloadContext;
use mp_download::submission::TorrentInfo;
use mp_download::submission::context::{media_text, media_title_year};
use mp_history::download_failure::DownloadFailureSnapshot;
use mp_meta::MediaType;
use mp_search::chain::SearchChain;
use mp_search::collection::{
    PageFacts, SearchCollection, SourceCursor, Targets, UNMATCHED_PAGE_LIMIT,
};
use mp_search::plan::MediaSearchPlan;
use mp_search::ports::{SiteBudget, WaitReason};
use mp_search::provider::log_site_skipped;
use mp_search::result::{DisambiguationCache, IdentityRecord, ResultRequest, restored_context};
use mp_search::sources::{AUTOMATIC_REQUEST_INTERVAL, ScanPage, SearchSources, search_targets};
use mp_site_access::SearchOutcome as SiteOutcome;
use mp_subscribe::lookup::BoxFuture;
use mp_subscribe_queue::{SearchDeferred, time};
use serde_json::{Map, Value};

use crate::error::{SearchFailure, SearchOutcome};
use crate::record::Candidate;
use mp_subscribe::redact;

/// 一次执行的时间片（秒），用完后在页面边界交还队列。
pub const SEARCH_SLICE_SECONDS: f64 = 60.0;
/// 检查点超过该时长（秒）未更新时重新搜索，已提交的目标保留。
pub const RESTART_AFTER_SECONDS: f64 = 36.0 * 3600.0;
/// 重取临时票据所在原页连续失败的上限，达到后放弃该候选。
pub const RECOVERY_ATTEMPTS: i64 = 3;
/// 站点要等超过该秒数时本轮不再等它，先用其他站点的结果。
pub const LONG_WAIT_SECONDS: f64 = 600.0;
/// 等待超过该秒数才写入常规日志。
const VISIBLE_WAIT_SECONDS: f64 = 120.0;
/// 插件资源源的站点键。
const PLUGIN: &str = "plugin";

/// 候选资源键到仍有效的下载冷却记录。
pub type Cooldowns = HashMap<String, DownloadFailureSnapshot>;

/// 一轮搜索的宿主：取消与租约、检查点、候选过滤和下载提交。
pub trait ScanRun: Send + Sync {
    /// 是否应在安全边界停止：停机、取消、超时，或自动搜索的订阅被暂停、删除。
    fn stopping(&self) -> BoxFuture<'_, SearchOutcome<bool>>;

    /// 服务开始停机时完成；正在等待的站点请求随即放弃。
    fn halted(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }

    /// 站点预算；`None` 时不限制。
    fn budget(&self) -> Option<&Arc<dyn SiteBudget>>;

    /// 本次执行已用的秒数（单调时钟）。
    fn elapsed(&self) -> f64;

    /// 写入检查点。
    ///
    /// # Errors
    ///
    /// 租约已失效为 [`SearchFailure::LostLease`]，已请求取消为 [`SearchFailure::Cancelled`]；调用方立即停止。
    fn save<'a>(&'a self, payload: &'a str) -> BoxFuture<'a, SearchOutcome<()>>;

    /// 本轮结束，删除检查点。
    fn clear(&self) -> BoxFuture<'_, SearchOutcome<()>>;

    /// 通过规则后的订阅候选筛选；可改写优先级、分类与允许的集。
    fn filter(
        &self,
        contexts: Vec<DownloadContext>,
    ) -> BoxFuture<'_, SearchOutcome<Vec<DownloadContext>>>;

    /// 提交一批候选，返回已结算的目标；`goals` 是本批可以下载的目标。
    fn submit<'a>(
        &'a self,
        contexts: Vec<DownloadContext>,
        goals: &'a Targets,
    ) -> BoxFuture<'a, SearchOutcome<Targets>>;

    /// 候选中仍处于下载冷却的资源，按候选资源键返回。
    fn cooldowns<'a>(
        &'a self,
        contexts: &'a [DownloadContext],
    ) -> BoxFuture<'a, SearchOutcome<Cooldowns>>;
}

/// 逐页搜索的策略与签名条件。
#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    /// 翻完所有来源后再择优；目标含整季时总是如此
    pub full: bool,
    /// 用户选择完整搜索或洗版：不提前提交第一页的结果；`None` 时与 `full` 相同
    pub complete_scan: Option<bool>,
    /// 每个来源的页数上限；`None` 使用全局上限
    pub page_limit: Option<i64>,
    /// 提交分集前先准备覆盖全部目标的候选
    pub prefer_complete: bool,
    /// 订阅的起始集与总集数
    pub target_scope: Option<(i64, i64)>,
    /// 规则选择的签名；`None` 时使用计划的规则组
    pub rules: Option<Value>,
    /// 附加参数的签名
    pub filter: Value,
}

/// 一轮逐页搜索。
#[allow(clippy::struct_excessive_bools)] // 各自独立的进度标记，与 Python 字段一一对应。
pub struct SearchScan<'a> {
    run: &'a dyn ScanRun,
    chain: SearchChain,
    plan: MediaSearchPlan,
    options: ScanOptions,
    sources: SearchSources,
    /// 来源进度与目标状态
    pub collection: SearchCollection,
    identity: IndexMap<String, IdentityRecord>,
    candidates: IndexMap<String, Candidate>,
    live: HashMap<String, DownloadContext>,
    /// 重取原页后信息已更新、还没重新筛选的候选
    refetched: HashSet<String>,
    /// 本轮已处理（淘汰、已提交或下载失败）的候选
    attempted: Targets,
    disambiguation: DisambiguationCache,
    retry: IndexMap<String, String>,
    retry_reasons: IndexMap<String, String>,
    recovery_failures: IndexMap<String, i64>,
    /// 本轮已提交下载的目标
    pub submitted: Targets,
    skipped_sites: HashSet<String>,
    first_pass_done: bool,
    long_waits: IndexMap<String, (String, String)>,
    cooldowns: IndexMap<String, (Option<String>, Option<String>)>,
    /// 实际按整季屏障收集
    full: bool,
    complete_scan: bool,
    media_identity: String,
    contract: String,
    restart: bool,
    ended: bool,
    has_checkpoint: bool,
    saved_body: Option<String>,
}

impl std::fmt::Debug for SearchScan<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchScan")
            .field("collection", &self.collection)
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

/// 候选资源键。
fn context_key(context: &DownloadContext) -> Option<String> {
    let id = context.torrent.as_ref()?.get("search_resource_id")?;
    id.as_str().map(str::to_owned)
}

fn has_enclosure(context: &DownloadContext) -> bool {
    let torrent = context.torrent.as_ref();
    torrent
        .and_then(TorrentInfo::enclosure)
        .is_some_and(|url| !url.is_empty())
}

fn mark(context: &mut DownloadContext, key: &str) {
    if let Some(torrent) = &mut context.torrent {
        torrent.set("search_resource_id", key.into());
    }
}

/// 来源本轮已跳过：出错暂停中，或要等太久。
fn skipped_this_round(cursor: &SourceCursor) -> bool {
    matches!(
        cursor.failure_outcome.as_deref(),
        Some("unavailable" | "deferred")
    )
}

/// `at - now` 的秒数；时间文本无法识别时视为已到。
fn seconds_until(at: &str, now: Timestamp) -> f64 {
    at.parse::<Timestamp>()
        .map_or(0.0, |at| at.duration_since(now).as_secs_f64())
}

fn wait_reason(text: &str) -> Option<WaitReason> {
    [
        WaitReason::Busy,
        WaitReason::Cooldown,
        WaitReason::RateLimit,
        WaitReason::Failing,
    ]
    .into_iter()
    .find(|reason| reason.as_str() == text)
}

fn minus(left: &Targets, right: &Targets) -> Targets {
    left.difference(right).cloned().collect()
}

impl<'a> SearchScan<'a> {
    /// 创建或恢复一轮搜索；`checkpoint` 为已保存的载荷。
    ///
    /// # Errors
    ///
    /// 站点目录或系统配置无法读取。
    pub async fn new(
        run: &'a dyn ScanRun,
        chain: SearchChain,
        plan: MediaSearchPlan,
        options: ScanOptions,
        checkpoint: Option<&str>,
    ) -> SearchOutcome<Self> {
        let targets = search_targets(&plan);
        let whole_season = || {
            let missing = plan.no_exists.iter().flat_map(IndexMap::values);
            plan.media.media_type() == Some(MediaType::Tv)
                && missing
                    .flat_map(IndexMap::values)
                    .any(|season| season.episodes.is_empty())
        };
        // 整季缺失即使展开为逐集目标，各站第一页也要到齐才提交，避免快的站先交散集、慢的站整季包没有机会
        let full = options.full
            || targets.iter().any(|target| target.ends_with(":season"))
            || whole_season();
        let sources = SearchSources::new(&chain, &plan).await?;
        let mut scan = Self {
            run,
            full,
            complete_scan: options.complete_scan.unwrap_or(options.full),
            sources,
            collection: SearchCollection::new(targets),
            identity: IndexMap::new(),
            candidates: IndexMap::new(),
            live: HashMap::new(),
            refetched: HashSet::new(),
            attempted: Targets::new(),
            disambiguation: DisambiguationCache::new(),
            retry: IndexMap::new(),
            retry_reasons: IndexMap::new(),
            recovery_failures: IndexMap::new(),
            submitted: Targets::new(),
            skipped_sites: HashSet::new(),
            first_pass_done: false,
            long_waits: IndexMap::new(),
            cooldowns: IndexMap::new(),
            media_identity: state::media_identity(&plan.media),
            contract: String::new(),
            restart: false,
            ended: false,
            has_checkpoint: checkpoint.is_some(),
            saved_body: None,
            chain,
            plan,
            options,
        };
        scan.contract = scan.contract_signature(true).await?;
        match checkpoint {
            None => {
                scan.add_sources(scan.all_names());
            }
            Some(payload) => scan.restore(payload).await?,
        }
        Ok(scan)
    }

    fn all_names(&self) -> bool {
        (self.chain.deps().settings)().multiple_name
    }

    fn now(&self) -> Timestamp {
        self.chain.deps().clock.now()
    }

    #[allow(clippy::cast_precision_loss)]
    fn now_seconds(&self) -> f64 {
        self.now().as_microsecond() as f64 / 1e6
    }

    fn title(&self) -> String {
        media_title_year(&self.plan.media)
    }

    /// 为新增的名称建立各自的游标。
    fn add_sources(&mut self, all_names: bool) -> bool {
        let added = self.sources.add_keywords(all_names);
        for key in &added {
            let cursor = SourceCursor {
                page_limit: self.options.page_limit,
                ..SourceCursor::default()
            };
            self.collection.sources.insert(key.clone(), cursor);
        }
        !added.is_empty()
    }

    fn is_plugin(&self, key: &str) -> bool {
        self.sources
            .queries
            .get(key)
            .is_none_or(|query| query.site == PLUGIN)
    }

    /// 只有普通的 `IMDb` 精确查询才提前停止一直不匹配的来源。
    fn stop_unmatched_query(&self, key: &str) -> bool {
        self.plan.by_imdb_id
            && media_text(&self.plan.media, "imdb_id").is_some_and(|id| !id.is_empty())
            && !self.full
            && self.collection.fallback.is_empty()
            && !self.is_plugin(key)
    }

    fn cursor(&mut self, key: &str) -> SearchOutcome<&mut SourceCursor> {
        self.collection
            .sources
            .get_mut(key)
            .ok_or_else(|| SearchFailure::Sites("搜索来源无效".to_owned()))
    }

    /// 请求来源的一页；停机时放弃请求并归还站点预算，这一页留到恢复后重新请求。
    async fn fetch(&self, key: &str, page: i64) -> SearchOutcome<ScanPage> {
        let mut result = tokio::select! {
            biased;
            result = self.sources.fetch(key, page, self.run.budget()) => result?,
            () = self.run.halted() => return Err(SearchFailure::Cancelled),
        };
        if let Some(error) = &mut result.observation.error {
            *error = redact(error);
        }
        Ok(result)
    }

    /// 执行来源的当前一页并先保存结果；返回本页是否推进。
    async fn step(&mut self, key: &str) -> SearchOutcome<bool> {
        let now = self.now_seconds();
        let page = self.cursor(key)?.page_to_request(now);
        let result = self.fetch(key, page).await?;
        if result.retry_at.is_some() {
            self.record_budget_wait(key, &result)?;
            self.checkpoint().await?;
            return Ok(false);
        }
        self.retry.shift_remove(key);
        self.retry_reasons.shift_remove(key);
        let observation = &result.observation;
        if !observation.attempted || observation.outcome != SiteOutcome::Success {
            let error = observation.error.clone().filter(|error| !error.is_empty());
            let source = self.cursor(key)?;
            source.error = Some(error.unwrap_or_else(|| "本页没有成功请求，保留页号".to_owned()));
            // 补拉第一页失败可以放弃：不关闭来源，下次回到原来的历史页
            if !source.head_refresh {
                source.failure_outcome = Some(observation.outcome.as_str().to_owned());
                source.failed = true;
            }
            source.cancel_head_refresh();
            self.checkpoint().await?;
            return Ok(false);
        }
        let exhausted = self.is_plugin(key)
            || observation.has_more == Some(false)
            || observation.raw_count == Some(0);
        let (evidence, contexts) = self.identify(&result.torrents).await?;
        self.collection.observe(&evidence);
        let facts = PageFacts {
            page,
            exhausted,
            now: self.now_seconds(),
            matched_work: !contexts.is_empty(),
            stop_unmatched: self.stop_unmatched_query(key),
        };
        let remaining = self.collection.remaining();
        let source = self.cursor(key)?;
        // 个别资源识别未知时本页仍然推进，只是不作为任何目标的缺席证据
        source
            .accept_page(&facts, &evidence, &remaining)
            .map_err(SearchFailure::Sites)?;
        source.failure_outcome = None;
        if source.unmatched_pages == UNMATCHED_PAGE_LIMIT {
            tracing::info!(
                "{} 在 {} 用「{}」连续 {UNMATCHED_PAGE_LIMIT} 页都不是这部作品，这个站不再往后翻",
                self.title(),
                self.site_name(key),
                self.sources
                    .queries
                    .get(key)
                    .map_or("", |query| &query.keyword)
            );
        }
        // 新发现的替代资源重新参与择优，不继承旧候选的冷却结论
        for id in contexts.keys().filter(|id| !self.attempted.contains(*id)) {
            let targets = self.identity.get(id).and_then(|r| r.targets.as_ref());
            for target in targets.into_iter().flatten() {
                self.collection.deferred.remove(target);
            }
        }
        for (id, mut context) in contexts {
            if let Some(torrent) = &context.torrent {
                self.candidates
                    .insert(id.clone(), Candidate::new(torrent, key, page));
            }
            mark(&mut context, &id);
            self.live.insert(id, context);
        }
        if !self.is_plugin(key) && !self.sources.pageable(key) {
            // 不支持分页的入口只检查第一页，按检查范围结束，不算来源失败
            self.cursor(key)?.page_limit = Some(1);
        }
        self.checkpoint().await?;
        Ok(true)
    }

    async fn identify(
        &mut self,
        torrents: &[TorrentInfo],
    ) -> SearchOutcome<(
        Vec<mp_search::collection::ResourceEvidence>,
        IndexMap<String, DownloadContext>,
    )> {
        Ok(self
            .chain
            .identify_page(
                torrents,
                &self.plan.media,
                &self.collection.targets,
                &self.plan.custom_words,
                &mut self.identity,
                &mut self.disambiguation,
            )
            .await?)
    }

    /// 站点暂时不能请求时决定等还是本轮跳过：出错暂停中和要等很久的站先不等，其余按时间重试。
    fn record_budget_wait(&mut self, key: &str, result: &ScanPage) -> SearchOutcome<()> {
        let reason = result.wait_reason.unwrap_or(WaitReason::Busy);
        let retry_at = result.retry_at.clone().unwrap_or_default();
        let wait = seconds_until(&retry_at, self.now());
        let failing = reason == WaitReason::Failing;
        let error = result.observation.error.clone();
        let source = self.cursor(key)?;
        source.error.clone_from(&error);
        if !failing && wait <= LONG_WAIT_SECONDS {
            self.retry.insert(key.to_owned(), retry_at);
            self.retry_reasons
                .insert(key.to_owned(), reason.as_str().to_owned());
            return Ok(());
        }
        source.failure_outcome = Some(if failing { "unavailable" } else { "deferred" }.to_owned());
        source.failed = true;
        self.retry.shift_remove(key);
        self.retry_reasons.shift_remove(key);
        let local = self.local_time(&retry_at);
        if !failing {
            self.long_waits
                .insert(key.to_owned(), (retry_at, reason.as_str().to_owned()));
        }
        let site = self.site_name(key);
        // 同一站点的多个关键词只提示一次
        if !self.skipped_sites.insert(site.clone()) {
            return Ok(());
        }
        let title = self.title();
        match &result.unavailable {
            Some(unavailable) if failing => {
                let mut unavailable = unavailable.clone();
                unavailable.last_error = unavailable.last_error.as_deref().map(redact);
                let site = self.sources.queries.get(key);
                let site = site.and_then(|query| self.sources.sites.get(&query.site));
                log_site_skipped(site.unwrap_or(&Value::Null), &unavailable, &title);
            }
            _ => tracing::info!(
                "{title} {site}：{}，要到 {local} 才能再搜，先用其他站点的结果",
                error.as_deref().unwrap_or("None")
            ),
        }
        Ok(())
    }

    /// 候选的实时上下文；重启后由站点按保存的公开字段恢复。
    fn candidate_context(&mut self, key: &str) -> Option<DownloadContext> {
        if !self.live.contains_key(key) {
            let saved = self.candidates.get(key)?;
            let site = &self.sources.queries.get(&saved.source)?.site;
            let torrent = if site == PLUGIN {
                TorrentInfo::from_dict(&saved.torrent)
            } else {
                let missing = Value::Object(Map::new());
                let site = self.sources.sites.get(site).unwrap_or(&missing);
                self.chain.deps().sites.restore(site, &saved.torrent)?
            };
            let meta = self.identity.get(key)?.meta.clone();
            let mut context = restored_context(torrent, meta, &self.plan.media);
            mark(&mut context, key);
            self.live.insert(key.to_owned(), context);
        }
        self.live.get(key).cloned()
    }

    /// 目标仍未提交。
    fn is_missing(&self, target: &str) -> bool {
        self.collection.targets.contains(target) && !self.collection.settled.contains(target)
    }

    /// 候选识别出的目标。
    fn identified(&self, key: &str) -> impl Iterator<Item = &String> {
        let record = self.identity.get(key);
        record
            .and_then(|r| r.targets.as_ref())
            .into_iter()
            .flatten()
    }

    /// 候选仍覆盖的未提交目标。
    fn coverage(&self, key: &str) -> Targets {
        self.identified(key)
            .filter(|target| self.is_missing(target))
            .cloned()
            .collect()
    }

    /// 候选仍覆盖指定的未提交目标。
    fn covers(&self, key: &str, target: &str) -> bool {
        self.is_missing(target) && self.identified(key).any(|known| known == target)
    }

    fn untried(&self) -> impl Iterator<Item = &String> {
        self.candidates
            .keys()
            .filter(|key| !self.attempted.contains(*key))
    }

    /// 覆盖目标全部就绪的未尝试候选；整包不能绕过收集屏障。
    fn contexts(&mut self, ready: &Targets) -> Vec<DownloadContext> {
        let keys: Vec<String> = self
            .untried()
            .filter(|key| {
                let coverage = self.coverage(key);
                !coverage.is_empty() && coverage.is_subset(ready)
            })
            .cloned()
            .collect();
        keys.iter()
            .filter_map(|key| self.candidate_context(key))
            .collect()
    }

    /// 重取当前最优候选的原页，取回不能保存的临时下载票据；放弃该候选时为 `None`。
    async fn recover_candidate(&mut self, key: &str) -> SearchOutcome<Option<DownloadContext>> {
        let Some(Candidate { source, page, .. }) = self.candidates.get(key).cloned() else {
            return Ok(None);
        };
        if skipped_this_round(self.cursor(&source)?) {
            // 所在站点本轮已跳过，票据取不回来，让其他站点的候选继续提交
            return self.drop_candidate(key).await;
        }
        let now = time::text(self.now());
        if self.retry.get(&source).is_some_and(|at| *at > now) {
            return Err(self.defer(Some(&source)).await);
        }
        let result = self.fetch(&source, page).await?;
        if result.retry_at.is_some() {
            self.record_budget_wait(&source, &result)?;
            if !skipped_this_round(self.cursor(&source)?) {
                return Err(self.defer(Some(&source)).await);
            }
            return self.drop_candidate(key).await;
        }
        if result.observation.outcome != SiteOutcome::Success {
            let failures = self.recovery_failures.get(key).copied().unwrap_or(0) + 1;
            if failures < RECOVERY_ATTEMPTS {
                self.recovery_failures.insert(key.to_owned(), failures);
                return Err(self.defer(None).await);
            }
            self.recovery_failures.shift_remove(key);
            let error = result.observation.error.filter(|error| !error.is_empty());
            tracing::warn!(
                "{} 资源所在的 {} 第 {} 页连续 {failures} 次没打开（{}），这一轮先不下载它",
                self.title(),
                self.site_name(&source),
                page + 1,
                error.as_deref().unwrap_or("请求未成功")
            );
            return self.drop_candidate(key).await;
        }
        self.recovery_failures.shift_remove(key);
        self.retry.shift_remove(&source);
        self.retry_reasons.shift_remove(&source);
        let (_, contexts) = self.identify(&result.torrents).await?;
        // 原页上已经没有的候选直接移除
        self.candidates.retain(|id, candidate| {
            (&candidate.source, candidate.page) != (&source, page) || contexts.contains_key(id)
        });
        for (id, mut context) in contexts {
            let Some(torrent) = &context.torrent else {
                continue;
            };
            if let Some(candidate) = self.candidates.get_mut(&id) {
                candidate.torrent = mp_subscribe_queue::checkpoint::torrent_snapshot(torrent);
                mark(&mut context, &id);
                self.refetched.insert(id.clone());
                self.live.insert(id, context);
            }
        }
        self.checkpoint().await?;
        Ok(self
            .candidates
            .contains_key(key)
            .then(|| self.live.get(key).cloned())
            .flatten())
    }

    async fn drop_candidate(&mut self, key: &str) -> SearchOutcome<Option<DownloadContext>> {
        self.candidates.shift_remove(key);
        self.checkpoint().await?;
        Ok(None)
    }

    /// 按规则、参数和订阅范围过滤并排序；过滤写入的优先级与分类留在实时候选上。
    async fn filter(
        &mut self,
        contexts: Vec<DownloadContext>,
    ) -> SearchOutcome<Vec<DownloadContext>> {
        let request = ResultRequest {
            media: &self.plan.media,
            keyword: None,
            rule_groups: Some(self.plan.rule_groups.as_deref().unwrap_or_default()),
            season_episodes: self.sources.season_episodes.as_ref(),
            custom_words: &[],
            filter_params: &self.plan.filter_params,
            candidate_filter: None,
        };
        for key in contexts.iter().filter_map(context_key) {
            self.refetched.remove(&key);
        }
        let contexts = self.chain.apply_rules(contexts, request).await?;
        let contexts = self.run.filter(contexts).await?;
        let contexts = self.chain.sort_contexts(contexts).await?;
        for context in &contexts {
            if let Some(key) = context_key(context) {
                self.live.insert(key, context.clone());
            }
        }
        Ok(contexts)
    }

    /// 可以立即提交的一批及其覆盖的目标；整包优先时先恢复覆盖全部目标的候选。
    async fn prepared_batch(
        &mut self,
        contexts: Vec<DownloadContext>,
        ready: &Targets,
    ) -> SearchOutcome<(Vec<DownloadContext>, Targets)> {
        let ordered: Vec<String> = contexts.iter().filter_map(context_key).collect();
        let mut queue = ordered.clone();
        if self.prefer_complete() {
            // 只调整整包与分集的先后，两类内部仍保留规则排序
            queue.sort_by_key(|key| self.coverage(key) != *ready);
        }
        let mut batch = HashSet::new();
        for key in queue {
            // 前面重取原页时可能已移除同页其他失效的候选
            if !self.candidates.contains_key(&key) {
                continue;
            }
            let mut coverage = self.coverage(&key);
            if !self.live.get(&key).is_some_and(has_enclosure) {
                // 整包候选须一起交给下载层，否则前一个不完整的整包会先按分集回退提交
                let complete_pack = self.prefer_complete() && coverage == *ready;
                if !batch.is_empty() && !complete_pack {
                    break;
                }
                let restored = self.recover_candidate(&key).await?.filter(has_enclosure);
                // 恢复后的促销、标签可能已变化，须重新通过过滤
                let accepted = match restored {
                    Some(restored) => !self.filter(vec![restored]).await?.is_empty(),
                    None => false,
                };
                if !accepted {
                    self.attempted.insert(key);
                    continue;
                }
                coverage = self.coverage(&key);
            }
            if !coverage.is_empty() && coverage.is_subset(ready) {
                batch.insert(key);
            }
        }
        self.recheck_refetched(&mut batch).await?;
        // 交给下载层时仍按规则排序
        let mut goals = Targets::new();
        let mut prepared = Vec::new();
        for key in ordered {
            if !batch.contains(&key) || !self.candidates.contains_key(&key) {
                continue;
            }
            goals.extend(self.coverage(&key));
            prepared.extend(self.live.get(&key).cloned());
        }
        Ok((prepared, goals))
    }

    /// 重取原页会同时更新同页其他候选，包括已选入批次的：提交前只复核还没筛选过的新信息，不再符合的移出批次。
    async fn recheck_refetched(&mut self, batch: &mut HashSet<String>) -> SearchOutcome<()> {
        let keys: Vec<String> = batch
            .iter()
            .filter(|key| self.refetched.contains(*key) && self.candidates.contains_key(*key))
            .cloned()
            .collect();
        if keys.is_empty() {
            return Ok(());
        }
        let contexts = keys
            .iter()
            .filter_map(|key| self.live.get(key).filter(|context| has_enclosure(context)))
            .cloned()
            .collect();
        let accepted = self.filter(contexts).await?;
        let accepted: HashSet<String> = accepted.iter().filter_map(context_key).collect();
        for key in keys {
            if !accepted.contains(&key) {
                batch.remove(&key);
                self.attempted.insert(key);
            }
        }
        Ok(())
    }

    fn prefer_complete(&self) -> bool {
        self.options.prefer_complete
    }

    /// 择优提交已就绪的目标；没有提交成的目标转入兜底，从当前进度继续翻页。
    async fn choose(&mut self, ready: Targets) -> SearchOutcome<()> {
        let ready = minus(&ready, &self.collection.deferred);
        let contexts = self.contexts(&ready);
        let keys: Vec<String> = contexts.iter().filter_map(context_key).collect();
        let contexts = self.filter(contexts).await?;
        let accepted: HashSet<String> = contexts.iter().filter_map(context_key).collect();
        self.attempted
            .extend(keys.into_iter().filter(|key| !accepted.contains(key)));
        let (batch, goals) = self.prepared_batch(contexts, &ready).await?;
        let settled = if batch.is_empty() {
            Targets::new()
        } else {
            self.run.submit(batch.clone(), &goals).await?
        };
        self.attempted.extend(batch.iter().filter_map(context_key));
        self.submitted.extend(settled.iter().cloned());
        self.collection.settle(&settled);
        let mut unsettled = minus(&ready, &settled);
        // 还有缓存候选没处理的目标先不兜底
        for key in self.untried() {
            for target in self.identified(key) {
                unsettled.remove(target);
            }
        }
        self.defer_cooling_targets(&batch, &unsettled).await?;
        self.collection.deepen(&unsettled);
        self.checkpoint().await
    }

    /// 目标的全部覆盖候选都在下载冷却时暂缓该目标，不再为它翻页；完整搜索不暂缓。
    async fn defer_cooling_targets(
        &mut self,
        batch: &[DownloadContext],
        targets: &Targets,
    ) -> SearchOutcome<()> {
        if self.complete_scan || batch.is_empty() || targets.is_empty() {
            return Ok(());
        }
        let records = self.run.cooldowns(batch).await?;
        let keys: Vec<String> = batch.iter().filter_map(context_key).collect();
        for target in targets {
            let covering = keys
                .iter()
                .filter(|key| self.covers(key, target))
                .map(|key| records.get(key))
                .collect::<Option<Vec<_>>>();
            let first = covering.into_iter().flatten().min_by(|a, b| {
                let at = |r: &DownloadFailureSnapshot| r.next_retry_at.clone().unwrap_or_default();
                at(a).cmp(&at(b))
            });
            let Some(first) = first else { continue };
            self.collection.deferred.insert(target.clone());
            self.cooldowns.insert(
                target.clone(),
                (
                    first.error_message.as_deref().map(redact),
                    first.next_retry_at.clone(),
                ),
            );
        }
        if !self.collection.deferred.is_disjoint(targets) {
            tracing::info!(
                "{} {}，本轮不再为这些目标翻页",
                self.title(),
                self.cooldown_text()
            );
        }
        Ok(())
    }

    /// 恢复后复核暂缓的目标：冷却到期或被清除的重新放行，连同覆盖它的候选。
    async fn refresh_deferred_targets(&mut self) -> SearchOutcome<()> {
        let remaining = self.collection.remaining();
        let deferred: Targets = self
            .collection
            .deferred
            .intersection(&remaining)
            .cloned()
            .collect();
        if deferred.is_empty() {
            return Ok(());
        }
        let keys: Vec<String> = self
            .candidates
            .keys()
            .filter(|key| !self.coverage(key).is_disjoint(&deferred))
            .cloned()
            .collect();
        let contexts: Vec<DownloadContext> = keys
            .iter()
            .filter_map(|key| self.candidate_context(key))
            .collect();
        let records = self.run.cooldowns(&contexts).await?;
        let known: Vec<String> = contexts.iter().filter_map(context_key).collect();
        for target in deferred {
            let mut covering = known
                .iter()
                .filter(|key| self.covers(key, &target))
                .peekable();
            if covering.peek().is_some() && covering.all(|key| records.contains_key(key)) {
                continue;
            }
            self.collection.deferred.remove(&target);
            self.cooldowns.shift_remove(&target);
            for key in &keys {
                if self.covers(key, &target) {
                    self.attempted.remove(key);
                }
            }
        }
        Ok(())
    }

    /// 未尝试候选仍覆盖的未提交目标。
    fn covered_targets(&self) -> Targets {
        self.untried().flat_map(|key| self.coverage(key)).collect()
    }

    /// 各站第一页到齐后可以先提交的目标。
    ///
    /// 逐集缺失时有候选就先提交；整季缺失时第一页凑齐全部缺集才提交，否则先下散集、后面再来整季包会重复下载；
    /// 首次下载优先整包时，只有单个资源覆盖全部缺集才先交。
    fn first_pass_targets(&self) -> Targets {
        let remaining = self.collection.remaining();
        if self.prefer_complete() {
            let complete = |key: &String| self.coverage(key).is_superset(&remaining);
            return if self.untried().any(complete) {
                remaining
            } else {
                Targets::new()
            };
        }
        let covered = self.covered_targets();
        if !self.full {
            covered
        } else if covered.is_superset(&remaining) {
            remaining
        } else {
            Targets::new()
        }
    }

    /// 是否还有分批未提交的就绪候选。
    fn has_cached_ready(&self) -> bool {
        let ready = self.collection.ready(self.full);
        self.untried().any(|key| {
            let coverage = self.coverage(key);
            !coverage.is_empty() && coverage.is_subset(&ready)
        })
    }

    /// 按仍可搜索来源的有效等待时间交还队列；返回的错误由执行者转为推迟。
    async fn defer(&mut self, waiting_source: Option<&str>) -> SearchFailure {
        let now = self.now();
        let now_text = time::text(now);
        let mut active = self.collection.active_sources(self.full);
        if let Some(source) = waiting_source
            && !active.iter().any(|key| key == source)
        {
            active.push(source.to_owned());
        }
        self.retry
            .retain(|key, at| active.contains(key) && *at > now_text);
        let retry = &self.retry;
        self.retry_reasons.retain(|key, _| retry.contains_key(key));
        if let Err(error) = self.checkpoint().await {
            return error;
        }
        let waiting = self
            .retry
            .iter()
            .min_by(|a, b| a.1.cmp(b.1))
            .map(|(key, at)| (key.clone(), at.clone()));
        let mut site_ids: Vec<i64> = Vec::new();
        for key in &active {
            let site = self.sources.queries.get(key);
            if let Some(id) = site.and_then(|query| query.site.parse().ok())
                && !site_ids.contains(&id)
            {
                site_ids.push(id);
            }
        }
        // 检查点只保存到秒，向上留一秒可确保实际等待不短于请求间隔
        #[allow(clippy::cast_possible_truncation)]
        let default_wait = AUTOMATIC_REQUEST_INTERVAL as i64 + 1;
        let (retry_at, reason) = match &waiting {
            Some((key, at)) => {
                let reason = self.retry_reasons.get(key).map_or("busy", String::as_str);
                (at.clone(), reason)
            }
            None => (time::after(now, default_wait), "slice"),
        };
        let mut message = None;
        let local = self.local_time(&retry_at);
        match &waiting {
            Some((key, _)) if seconds_until(&retry_at, now) > VISIBLE_WAIT_SECONDS => {
                let text = format!(
                    "{} {}，{local} 继续搜索",
                    self.site_name(key),
                    text::wait_reason(reason)
                );
                tracing::info!("{} {text}。{}", self.title(), self.progress_text());
                message = Some(text);
            }
            _ => tracing::debug!(
                "{} 搜索稍停，{local} 继续。{}",
                self.title(),
                self.progress_text()
            ),
        }
        SearchFailure::Deferred(SearchDeferred::new(
            retry_at,
            site_ids,
            wait_reason(reason),
            message,
        ))
    }

    /// 各来源执行当前一页，处理后才续页；时间片在页面边界交还队列。
    async fn advance_sources(&mut self, keys: &[String]) -> SearchOutcome<bool> {
        let mut advanced = false;
        for key in keys {
            if self.run.stopping().await? {
                return Ok(advanced);
            }
            let now = time::text(self.now());
            if self.retry.get(key).is_some_and(|at| *at > now) {
                continue;
            }
            advanced = self.step(key).await? || advanced;
            let mut ready = self.collection.ready(self.full);
            if !self.complete_scan && self.collection.first_pages_ready() {
                let pending = self.collection.pending();
                if !self.first_pass_done {
                    self.first_pass_done = true;
                    ready.extend(self.first_pass_targets());
                } else if !self.full
                    && !pending.is_empty()
                    && !self.collection.unreleased().is_empty()
                    && pending.is_subset(&self.covered_targets())
                {
                    // 已就绪的集都有候选、其余站点尚未收录时，提交后即可结束本轮，不必翻到页数上限
                    ready.extend(pending);
                }
            }
            let chosen = !ready.is_empty();
            if chosen {
                self.choose(ready).await?;
            }
            if self.run.elapsed() >= SEARCH_SLICE_SECONDS {
                return Err(self.defer(None).await);
            }
            if chosen && self.collection.active_sources(self.full).is_empty() {
                break;
            }
        }
        Ok(advanced)
    }

    /// 本轮没有添加任何下载、又有站只是要等很久时，改为等最早能再搜的站，不把本轮判成失败。
    fn wait_for_long_waits(&mut self) -> bool {
        if !self.submitted.is_empty()
            || self.long_waits.is_empty()
            || minus(&self.collection.remaining(), &self.collection.deferred).is_empty()
        {
            return false;
        }
        for (key, (retry_at, reason)) in std::mem::take(&mut self.long_waits) {
            if let Some(source) = self.collection.sources.get_mut(&key) {
                source.failed = false;
                source.failure_outcome = None;
            }
            self.retry.insert(key.clone(), retry_at);
            self.retry_reasons.insert(key, reason);
        }
        true
    }

    /// 本轮结束：删除检查点；没有任何站点搜成时返回失败。
    async fn finish_round(&mut self) -> SearchOutcome<()> {
        self.ended = true;
        tracing::info!("{} {}", self.title(), self.progress_text());
        if self.has_checkpoint {
            self.run.clear().await?;
            self.has_checkpoint = false;
        }
        let (plugins, sites): (Vec<_>, Vec<_>) = self
            .collection
            .sources
            .iter()
            .partition(|(key, _)| self.is_plugin(key));
        let requested_failure = sites.iter().any(|(_, source)| {
            source
                .failure_outcome
                .as_deref()
                .is_some_and(|outcome| outcome != "skipped")
        });
        if self.collection.remaining().is_empty()
            || !requested_failure
            || sites
                .iter()
                .any(|(_, source)| !source.failed || source.next_page != 0)
            || plugins.iter().any(|(_, source)| source.found)
        {
            return Ok(());
        }
        let mut errors: Vec<&str> = Vec::new();
        for (_, source) in &sites {
            let error = source.error.as_deref().filter(|error| !error.is_empty());
            let error = error.unwrap_or("站点搜索失败");
            if !errors.contains(&error) {
                errors.push(error);
            }
        }
        Err(SearchFailure::Sites(errors.join("；")))
    }

    /// 运行约一个时间片；没有搜完时以 [`SearchFailure::Deferred`] 交还队列。
    ///
    /// 停止条件成立时提前返回 `Ok`，由调用方按停止原因收口。
    ///
    /// # Errors
    ///
    /// 推迟、取消、失去租约、全部站点失败，或依赖出错。
    pub async fn run(&mut self) -> SearchOutcome<()> {
        if self.restart {
            self.reset_changed_contract().await?;
        }
        self.refresh_deferred_targets().await?;
        while !self.collection.remaining().is_empty() {
            if self.run.stopping().await? {
                return Ok(());
            }
            let keys = self.collection.active_sources(self.full);
            if keys.is_empty() {
                self.choose(self.collection.ready(self.full)).await?;
                if self.has_cached_ready() || !self.collection.active_sources(self.full).is_empty()
                {
                    continue;
                }
                let searchable =
                    !minus(&self.collection.remaining(), &self.collection.deferred).is_empty();
                let more = searchable
                    && (self.full || !self.collection.pending().is_empty())
                    && self.add_sources(false);
                if !more {
                    if self.wait_for_long_waits() {
                        continue;
                    }
                    return self.finish_round().await;
                }
                self.checkpoint().await?;
                continue;
            }
            let advanced = self.advance_sources(&keys).await?;
            if self.run.stopping().await? {
                return Ok(());
            }
            if !advanced {
                return Err(self.defer(None).await);
            }
        }
        self.finish_round().await
    }
}
