//! 站点与插件资源搜索的并发分发、预算控制与结果归集（Python `app/chain/search/provider.py`）。

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use indexmap::IndexMap;
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use mp_download::submission::TorrentInfo;
use mp_media::text::{contains_chinese, py_str, py_strip, truthy};
use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use mp_site_access::SearchOutcome;
use mp_site_access::protocol::is_music_only_indexer;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::chain::{BudgetRun, ProgressGuard, SearchChain};
use crate::error::SearchError;
use crate::matching::media_names;
use crate::pagination::{SitePage, SitePages, build_search_pages};
use crate::plan::text;
use crate::ports::{
    AcquireError, BudgetClaim, BudgetDeferral, BudgetUnavailable, Observation, SiteActivity,
    SiteBudget, WaitReason,
};

/// 站点连续搜索失败达到该次数后，跳过它时在日志里提醒检查站点。
const FAILING_NOTICE_FAILURES: i64 = 3;
/// 同一站点提醒的间隔秒数。
const FAILING_NOTICE_SECONDS: i64 = 24 * 3600;

/// 各站点最近一次提醒的时间；只保存在进程内。
#[derive(Debug, Default)]
pub struct SkipNotices(Mutex<HashMap<i64, i64>>);

impl SkipNotices {
    /// 跳过出错暂停中的站点时的说明，以及连续失败较多时每天至多一次的处理建议。
    pub fn messages(
        &self,
        site: &Value,
        error: &BudgetUnavailable,
        subject: &str,
        now: Timestamp,
    ) -> (String, Option<String>) {
        let name = site_name(site).unwrap_or_else(|| format!("站点 {}", error.site_id));
        let prefix = if subject.is_empty() {
            String::new()
        } else {
            format!("{subject} ")
        };
        let info = format!("{prefix}这一轮先跳过 {name}：{error}");
        if error.consecutive_failures < FAILING_NOTICE_FAILURES {
            return (info, None);
        }
        let now = now.as_second();
        let mut seen = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if now - seen.get(&error.site_id).copied().unwrap_or(0) < FAILING_NOTICE_SECONDS {
            return (info, None);
        }
        seen.insert(error.site_id, now);
        let reason = match error.last_error.as_deref() {
            Some(error) if !error.is_empty() => format!("最近一次错误：{error}。"),
            _ => String::new(),
        };
        let warning = format!(
            "站点 {name} 最近连续 {} 次搜索都失败了，订阅搜索会先跳过它。{reason}\
             请检查站点能否正常访问（Cookie、登录信息或网络），不再使用可以在站点管理里停用",
            error.consecutive_failures
        );
        (info, Some(warning))
    }
}

static NOTICES: LazyLock<SkipNotices> = LazyLock::new(SkipNotices::default);

/// 订阅搜索跳过出错暂停中的站点时写日志。
pub fn log_site_skipped(site: &Value, error: &BudgetUnavailable, subject: &str) {
    let (info, warning) = NOTICES.messages(site, error, subject, Timestamp::now());
    tracing::info!("{info}");
    if let Some(warning) = warning {
        tracing::warn!("{warning}");
    }
}

/// 非空的站点字段文本。
fn site_text(site: &Value, field: &str) -> Option<String> {
    site.get(field)
        .filter(|value| truthy(Some(value)))
        .map(py_str)
}

pub(crate) fn site_name(site: &Value) -> Option<String> {
    site_text(site, "name")
}

/// 站点实际使用的关键词：英文站点改用不含中文的媒体名称，避免中文站点命中后提前停止导致漏搜。
#[must_use]
pub fn site_keyword(site: &Value, keyword: &str, media: Option<&MediaInfo>) -> String {
    let fallback = || keyword.to_owned();
    let Some(media) = media.filter(|_| {
        site.get("language").and_then(Value::as_str) == Some("en") && contains_chinese(keyword)
    }) else {
        return fallback();
    };
    text(media, "en_title")
        .into_iter()
        .chain(text(media, "original_title"))
        .chain(media_names(media))
        .find(|name| !contains_chinese(name))
        .unwrap_or_else(fallback)
}

/// `float(value or 0)`，无效与负值为 0。
fn seconds(site: &Value, field: &str) -> f64 {
    let value = match site.get(field) {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => py_strip(text).parse().ok(),
        _ => None,
    };
    value.filter(|value| *value > 0.0).unwrap_or(0.0)
}

/// 站点设置的单次访问间隔秒数。
#[must_use]
pub fn site_request_interval(site: &Value) -> f64 {
    seconds(site, "limit_seconds")
}

/// 本地流控拒绝后允许重试前的秒数；没有有效流控配置时为 0。
///
/// 优先沿用共享的远端冷却 `cooldown`，否则按说明中的拒绝原因与上次访问时间计算；未知原因保守等待完整窗口。
/// 保留 1 秒余量，跨过秒精度时间的严格比较边界。
#[must_use]
pub fn site_rate_limit_backoff(
    site: &Value,
    error: Option<&str>,
    cooldown: f64,
    now: Timestamp,
    tz: &TimeZone,
) -> f64 {
    if cooldown > 0.0 {
        return cooldown + 1.0;
    }
    let interval = site_request_interval(site);
    let window = if truthy(site.get("limit_count")) {
        seconds(site, "limit_interval")
    } else {
        0.0
    };
    let message = error.unwrap_or_default();
    let wait = if message.contains("访问间隔不得小于") {
        interval
    } else if message.contains("访问次数不得超过") {
        window
    } else {
        let wait = interval.max(window);
        return if wait > 0.0 { wait + 1.0 } else { 0.0 };
    };
    if wait <= 0.0 {
        return 0.0;
    }
    let elapsed = message
        .split_once("上次访问时间：")
        .and_then(|(_, last)| DateTime::strptime("%Y-%m-%d %H:%M:%S", py_strip(last)).ok())
        .and_then(|last| tz.to_timestamp(last).ok())
        .map_or(0.0, |last| now.duration_since(last).as_secs_f64().max(0.0));
    (wait - elapsed).max(0.0) + 1.0
}

/// 按启用的站点与能力筛选，保持目录顺序；`selected` 为空表示全部，纯音乐站点不参与搜索。
#[must_use]
pub fn select_indexers(indexers: Vec<Value>, selected: &[Value]) -> Vec<Value> {
    indexers
        .into_iter()
        .filter(|indexer| {
            (selected.is_empty() || selected.contains(indexer.get("id").unwrap_or(&Value::Null)))
                && !is_music_only_indexer(indexer)
        })
        .collect()
}

fn format_durations(durations: &IndexMap<String, (String, f64)>) -> String {
    let mut ordered: Vec<&(String, f64)> = durations.values().collect();
    ordered.sort_by(|a, b| b.1.total_cmp(&a.1));
    let Some((slowest, slowest_seconds)) = ordered.first() else {
        return String::new();
    };
    let details = ordered
        .iter()
        .map(|(name, seconds)| format!("{name}：{seconds:.2} 秒"))
        .collect::<Vec<_>>()
        .join("，");
    format!("；各站点耗时：{details}；最慢站点：{slowest}（{slowest_seconds:.2} 秒）")
}

/// 一次多站点请求的条件。
#[derive(Debug, Clone, Copy, Default)]
pub struct ProviderRequest<'a> {
    /// 搜索词
    pub keyword: &'a str,
    /// 目标媒体；决定英文站点的搜索词与站点分类
    pub media: Option<&'a MediaInfo>,
    /// 限定的站点；空表示使用系统配置
    pub sites: &'a [i64],
    /// 起始页
    pub page: i64,
    /// 按 `IMDb` 编号搜索；缺少编号时退回搜索词
    pub by_imdb_id: bool,
    /// 没有目标媒体时的站点分类
    pub mtype: Option<MediaType>,
}

impl ProviderRequest<'_> {
    /// 站点分类：以目标媒体的类型为准。
    fn media_type(&self) -> Option<MediaType> {
        match self.media {
            Some(media) => media.media_type(),
            None => self.mtype,
        }
    }

    /// 实际请求的搜索词。
    #[must_use]
    pub fn site_keyword(&self) -> String {
        match self.media.filter(|_| self.by_imdb_id) {
            Some(media) => text(media, "imdb_id")
                .or_else(|| Some(self.keyword.to_owned()).filter(|keyword| !keyword.is_empty()))
                .or_else(|| text(media, "title"))
                .unwrap_or_default(),
            None => self.keyword.to_owned(),
        }
    }
}

/// 一条搜索事件：`fields` 为类型、阶段、进度与计数，`items` 为本次新增的资源。
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderEvent {
    /// 事件字段，不含 `items`
    pub fields: Map<String, Value>,
    /// 新增资源
    pub items: Vec<TorrentInfo>,
}

/// 事件接收方。
pub type ProviderSink<'a> = &'a mut (dyn FnMut(ProviderEvent) + Send);

fn fields(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn plugin_event(items: Vec<TorrentInfo>, page: i64, total: usize) -> ProviderEvent {
    ProviderEvent {
        fields: fields(json!({
            "type": "append",
            "stage": "searching",
            "value": if total == 0 { 100 } else { 0 },
            "text": format!("插件资源源返回 {} 条资源", items.len()),
            "site": "插件资源源",
            "site_id": null,
            "page": page,
            "finished": 0,
            "total": total,
            "total_items": items.len(),
        })),
        items,
    }
}

/// 在途请求持有的预算租约；请求被取消时归还。
pub(crate) struct Lease {
    budget: Arc<dyn SiteBudget>,
    claim: Option<BudgetClaim>,
}

impl Lease {
    pub(crate) fn new(budget: &Arc<dyn SiteBudget>, claim: BudgetClaim) -> Self {
        Self {
            budget: Arc::clone(budget),
            claim: Some(claim),
        }
    }

    pub(crate) async fn finish(
        mut self,
        observation: &Observation,
        deferral_seconds: f64,
    ) -> Result<bool, String> {
        let Some(claim) = &self.claim else {
            return Ok(true);
        };
        let result = self
            .budget
            .finish(claim, observation, deferral_seconds)
            .await;
        self.claim = None;
        result
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(claim) = self.claim.take() {
            self.budget.abandon(claim);
        }
    }
}

#[allow(clippy::cast_precision_loss)]
fn percent(done: usize, total: usize) -> f64 {
    done as f64 / total as f64 * 100.0
}

impl SearchChain {
    /// 本次参与搜索的站点，按目录顺序。`sites` 为空时使用系统配置 `IndexerSites`。
    ///
    /// # Errors
    ///
    /// 站点目录或系统配置不可用。
    pub async fn indexers(&self, sites: &[i64]) -> Result<Vec<Value>, SearchError> {
        let selected = if sites.is_empty() {
            let value = self
                .deps
                .config
                .get("IndexerSites")
                .await
                .map_err(SearchError::Config)?;
            value.as_array().cloned().unwrap_or_default()
        } else {
            sites.iter().map(|id| Value::from(*id)).collect()
        };
        let indexers = self
            .deps
            .sites
            .indexers()
            .await
            .map_err(SearchError::Sites)?;
        Ok(select_indexers(indexers, &selected))
    }

    /// 发出一次站点请求，返回资源与观察事实。
    pub(crate) async fn request_page(
        &self,
        site: &Value,
        keyword: &str,
        mtype: Option<MediaType>,
        page: i64,
    ) -> (Vec<TorrentInfo>, Observation) {
        Observation::split(self.deps.sites.search(site, keyword, mtype, page).await)
    }

    pub(crate) fn backoff(&self, site: &Value, error: Option<&str>) -> f64 {
        site_rate_limit_backoff(
            site,
            error,
            self.deps.sites.cooldown(site),
            self.deps.clock.now(),
            &self.deps.clock.tz(),
        )
    }

    pub(crate) fn record_site(
        &self,
        site_id: i64,
        site: &Value,
        candidates: usize,
        status: &str,
        attempted: Option<bool>,
    ) {
        if let Some(activity) = &self.activity {
            activity.site(SiteActivity {
                site_id,
                name: site_name(site).unwrap_or_default(),
                candidates,
                status: status.to_owned(),
                attempted,
            });
        }
    }

    fn record_page(&self, site_id: i64, site: &Value, count: usize, observation: &Observation) {
        let status = if observation.attempted {
            observation.outcome.as_str()
        } else {
            "received"
        };
        self.record_site(site_id, site, count, status, Some(observation.attempted));
    }

    /// 搜索一个站点的一页；订阅搜索先认领站点预算，未就绪时返回空结果并记录等待。
    async fn search_site_page(
        &self,
        site: &Value,
        keyword: &str,
        mtype: Option<MediaType>,
        page: i64,
    ) -> Result<Vec<TorrentInfo>, SearchError> {
        let site_id = site.get("id").and_then(Value::as_i64);
        let (Some(run), Some(site_id)) = (&self.budget, site_id) else {
            let (items, observation) = self.request_page(site, keyword, mtype, page).await;
            if let Some(site_id) = site_id {
                self.record_page(site_id, site, items.len(), &observation);
            }
            return Ok(items);
        };
        let claim = match run.budget.acquire(site_id, 0.0).await {
            Ok(claim) => claim,
            Err(AcquireError::Cancelled) => return Err(SearchError::Cancelled),
            Err(AcquireError::Failed(error)) => return Err(SearchError::Budget(error)),
            Err(AcquireError::Unavailable(error)) => {
                self.record_unavailable(run, site, error);
                return Ok(Vec::new());
            }
        };
        let lease = Lease::new(&run.budget, claim);
        let (items, observation) = self.request_page(site, keyword, mtype, page).await;
        self.record_page(site_id, site, items.len(), &observation);
        let deferral = self.settle(run, site, site_id, items.len(), &observation);
        let name = site_name(site);
        match lease.finish(&observation, deferral).await {
            Ok(true) => {}
            Ok(false) => tracing::error!(
                "订阅站点预算释放失败: site_id={site_id} site={}",
                name.as_deref().unwrap_or("-")
            ),
            // 预算收口失败要留下记录，但不能覆盖站点已经返回的结果。
            Err(error) => {
                run.budget.record_release_failure();
                tracing::error!(
                    "站点 {} 搜索预算收口失败：{error}",
                    name.unwrap_or_else(|| site_id.to_string())
                );
            }
        }
        Ok(items)
    }

    fn record_unavailable(&self, run: &BudgetRun, site: &Value, error: BudgetUnavailable) {
        if error.wait_reason == Some(WaitReason::Failing) {
            // 出错暂停中的站点这一轮直接不搜，用其他站点的结果继续。
            self.record_site(error.site_id, site, 0, "failed", None);
            log_site_skipped(site, &error, "");
            return;
        }
        self.record_site(error.site_id, site, 0, "waiting", None);
        tracing::debug!("{error}");
        run.record_deferral(BudgetDeferral {
            site_id: error.site_id,
            retry_at: error.retry_at,
            wait_reason: error.wait_reason,
        });
    }

    /// 记录一次已返回的请求，返回本地流控的剩余等待秒数。
    fn settle(
        &self,
        run: &BudgetRun,
        site: &Value,
        site_id: i64,
        count: usize,
        observation: &Observation,
    ) -> f64 {
        run.budget.record_request(site_id, count);
        if observation.attempted {
            if observation.outcome == SearchOutcome::Success {
                run.budget.record_success(site_id);
            } else if observation.outcome != SearchOutcome::Skipped {
                let failure = observation
                    .error
                    .as_deref()
                    .filter(|error| !error.is_empty())
                    .unwrap_or(observation.outcome.as_str());
                let name = site_name(site).unwrap_or_else(|| site_id.to_string());
                let message = format!("站点 {name} 搜索失败：{failure}");
                tracing::warn!("{message}");
                run.record_failure(message);
            }
        } else if observation.outcome == SearchOutcome::Deferred {
            return self.backoff(site, observation.error.as_deref());
        }
        0.0
    }

    /// 并发搜索全部选中的站点与插件资源源，逐页发布事件并返回全部资源。
    ///
    /// 单个站点失败只是该站没有结果。订阅恢复搜索（预算给出待查站点）只查这些站点，不再查询插件源。
    /// 丢弃返回的 future 即取消：中止在途请求、归还预算租约并结束进度。
    ///
    /// # Errors
    ///
    /// 站点目录或系统配置不可用、订阅搜索已取消，或预算状态无法读写。
    pub async fn search_all_sites(
        &self,
        request: ProviderRequest<'_>,
        sink: ProviderSink<'_>,
    ) -> Result<Vec<TorrentInfo>, SearchError> {
        let mut indexers = self.indexers(request.sites).await?;
        let mtype = request.media_type();
        let keyword = request.site_keyword();
        let pending = self
            .budget
            .as_ref()
            .and_then(|run| run.budget.pending_site_ids());
        let results = if let Some(pending) = &pending {
            indexers.retain(|site| {
                site.get("id")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| pending.contains(&id))
            });
            Vec::new()
        } else {
            self.deps
                .plugins
                .search(&keyword, mtype, request.page)
                .await
        };
        let pages = build_search_pages(request.page, (self.deps.settings)().resource_pages);
        let total = indexers.len() * pages.len();
        if !results.is_empty() {
            sink(plugin_event(results.clone(), request.page, total));
        }
        if indexers.is_empty() {
            tracing::info!("未开启有效站点，插件资源源返回 {} 条资源", results.len());
            sink(ProviderEvent {
                fields: fields(json!({
                    "type": "done",
                    "stage": "searching",
                    "value": 100,
                    "text": format!("搜索完成，共 {} 条资源", results.len()),
                    "finished": 0,
                    "total": 0,
                    "total_items": results.len(),
                })),
                items: Vec::new(),
            });
            return Ok(results);
        }
        self.dispatch(&request, &keyword, indexers, pages, results, sink)
            .await
    }

    /// 并发请求各站点，把逐页结果并入 `results`。
    async fn dispatch(
        &self,
        request: &ProviderRequest<'_>,
        keyword: &str,
        indexers: Vec<Value>,
        pages: Vec<i64>,
        mut results: Vec<TorrentInfo>,
        sink: ProviderSink<'_>,
    ) -> Result<Vec<TorrentInfo>, SearchError> {
        let total = indexers.len() * pages.len();
        let started = Instant::now();
        let progress = ProgressGuard::start(&self.deps.progress);
        let text = format!(
            "开始搜索，共 {} 个站点，{} 页 ...",
            indexers.len(),
            pages.len()
        );
        progress.update(0.0, &text);
        sink(ProviderEvent {
            fields: fields(json!({
                "type": "progress",
                "stage": "searching",
                "value": 0,
                "text": text,
                "finished": 0,
                "total": total,
                "total_items": results.len(),
            })),
            items: Vec::new(),
        });
        if let Some(activity) = &self.activity {
            let ids: Vec<i64> = indexers
                .iter()
                .filter_map(|site| site.get("id").and_then(Value::as_i64))
                .collect();
            activity.plan_sites(&ids);
        }

        let sources: Arc<Vec<(Value, String)>> = Arc::new(
            indexers
                .into_iter()
                .map(|site| {
                    let keyword = site_keyword(&site, keyword, request.media);
                    (site, keyword)
                })
                .collect(),
        );
        let mut requests = self.site_pages(&sources, pages, request.media_type());
        let mut durations: IndexMap<String, (String, f64)> = IndexMap::new();
        let mut finished = 0;
        while let Some(page) = requests.next().await? {
            finished += 1;
            let site = &sources[page.source].0;
            record_duration(&mut durations, site, page.elapsed);
            results.extend(page.items.iter().cloned());
            let event = page_event(site, request.keyword, page, finished, total, results.len());
            tracing::debug!("站点搜索进度：{finished} / {total}");
            progress.update(
                percent(finished, total),
                event.fields["text"].as_str().unwrap_or_default(),
            );
            sink(event);
        }
        let mut text = format!(
            "站点搜索完成，有效资源数：{}，总耗时 {} 秒",
            results.len(),
            started.elapsed().as_secs()
        );
        progress.update(100.0, &text);
        let _ = write!(text, "{}", format_durations(&durations));
        if self.budget.is_some() {
            tracing::debug!("{text}");
        } else {
            tracing::info!("{text}");
        }
        Ok(results)
    }

    fn site_pages(
        &self,
        sources: &Arc<Vec<(Value, String)>>,
        pages: Vec<i64>,
        mtype: Option<MediaType>,
    ) -> SitePages<TorrentInfo> {
        let labels = sources
            .iter()
            .map(|(site, _)| {
                site_name(site).unwrap_or_else(|| py_str(site.get("id").unwrap_or(&Value::Null)))
            })
            .collect();
        let chain = self.clone();
        let requested = Arc::clone(sources);
        let search = Arc::new(move |source: usize, page: i64| {
            let chain = chain.clone();
            let sources = Arc::clone(&requested);
            Box::pin(async move {
                let (site, keyword) = &sources[source];
                chain.search_site_page(site, keyword, mtype, page).await
            }) as mp_torrent::transport::BoxFuture<'static, _>
        });
        let sites = Arc::clone(&self.deps.sites);
        let sources = Arc::clone(sources);
        // 少于单页容量说明站点已到末页。
        let should_continue = Box::new(move |source: usize, items: &[TorrentInfo]| {
            let (site, keyword) = &sources[source];
            sites
                .page_size(site, keyword)
                .is_some_and(|size| i64::try_from(items.len()).is_ok_and(|count| count >= size))
        });
        SitePages::start(
            labels,
            pages,
            (self.deps.settings)().threadpool,
            search,
            should_continue,
            self.deps.stop.clone(),
        )
    }
}

fn record_duration(durations: &mut IndexMap<String, (String, f64)>, site: &Value, elapsed: f64) {
    let unknown = || "未知站点".to_owned();
    let id = site.get("id").filter(|id| !id.is_null()).map(py_str);
    let key = id
        .clone()
        .or_else(|| site_text(site, "domain"))
        .or_else(|| site_name(site))
        .unwrap_or_else(unknown);
    let label = site_name(site)
        .or_else(|| site_text(site, "domain"))
        .or(id)
        .unwrap_or_else(unknown);
    let entry = durations.entry(key).or_insert((String::new(), 0.0));
    entry.0 = label;
    entry.1 += elapsed;
}

fn page_event(
    site: &Value,
    keyword: &str,
    page: SitePage<TorrentInfo>,
    finished: usize,
    total: usize,
    total_items: usize,
) -> ProviderEvent {
    if !page.continued {
        tracing::debug!(
            "{} 第 {} 页返回 {} 条，停止继续翻页",
            site_name(site).as_deref().unwrap_or("None"),
            page.page,
            page.items.len()
        );
    }
    ProviderEvent {
        fields: fields(json!({
            "type": "append",
            "stage": "searching",
            "value": percent(finished, total),
            "text": format!("正在搜索{keyword}，已完成 {finished} / {total} 个请求 ..."),
            "site": site.get("name"),
            "site_id": site.get("id"),
            "page": page.page,
            "finished": finished,
            "total": total,
            "total_items": total_items,
        })),
        items: page.items,
    }
}
