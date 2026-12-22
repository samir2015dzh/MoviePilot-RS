//! 逐页手动搜索（Python `app/chain/search/manual.py`）：一次请求只取指定页，页号与重试由客户端决定。
//!
//! 首次请求各来源的第一页，并按名称依次回退；续页凭来源标识只请求该来源的指定页。来源标识带本轮搜索编号，
//! 相邻两页内容相同时按末页处理，页摘要在进程内保留 36 小时。

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use indexmap::IndexMap;
use jiff::Timestamp;
use mp_core::pyjson::{self, DumpOptions};
use mp_download::submission::{DownloadContext, TorrentInfo};
use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use mp_site_access::SearchOutcome;
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};

use crate::collection::{MAX_SEARCH_PAGES, search_page_signature, search_resource_id};
use crate::error::SearchError;
use crate::execution::{EventSink, object};
use crate::pagination::SitePages;
use crate::plan::{MediaSearchPlan, text};
use crate::ports::{Clock, Observation};
use crate::result::{Counts, ResultRequest, blocking, candidate_context};
use crate::service::{MediaQuery, SearchService, TitleQuery, TitleRules, missing_season};
use crate::sources::{SearchSources, SourceQuery};
use crate::state::SearchParams;

/// 页摘要的保留秒数。
const SUMMARY_TTL: i64 = 36 * 3600;
/// 页摘要的数量上限。
const SUMMARY_LIMIT: usize = 1024;
const INVALID_SOURCE: &str = "搜索来源无效，请重新搜索";
const PLUGIN: &str = "plugin";

#[derive(Debug)]
struct Summary {
    signature: String,
    expires: Timestamp,
    used: u64,
}

#[derive(Debug, Default)]
struct Summaries {
    items: HashMap<(String, i64), Summary>,
    tick: u64,
}

/// 各来源已读页的内容摘要，供后续请求识别站点重复返回的页。克隆共享内容。
#[derive(Debug, Clone, Default)]
pub struct PageSummaries(Arc<Mutex<Summaries>>);

impl PageSummaries {
    fn get(&self, source: &str, page: i64, now: Timestamp) -> Option<String> {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        inner.tick += 1;
        let tick = inner.tick;
        let item = inner.items.get_mut(&(source.to_owned(), page))?;
        item.used = tick;
        (item.expires > now).then(|| item.signature.clone())
    }

    fn set(&self, source: &str, page: i64, signature: String, now: Timestamp) {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        inner.tick += 1;
        let used = inner.tick;
        inner.items.retain(|_, item| item.expires > now);
        let key = (source.to_owned(), page);
        if inner.items.len() >= SUMMARY_LIMIT && !inner.items.contains_key(&key) {
            let oldest = inner
                .items
                .iter()
                .min_by_key(|(_, item)| item.used)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                inner.items.remove(&oldest);
            }
        }
        let expires = now
            .checked_add(jiff::SignedDuration::from_secs(SUMMARY_TTL))
            .unwrap_or(Timestamp::MAX);
        let summary = Summary {
            signature,
            expires,
            used,
        };
        inner.items.insert(key, summary);
    }
}

/// 来源标识：站点键、实际关键词与本轮搜索编号，客户端原样回传。
#[must_use]
pub fn encode_source(site: &str, keyword: &str, search_id: &str) -> String {
    let text = pyjson::dumps(
        &json!([site, keyword, search_id]),
        &DumpOptions {
            ensure_ascii: false,
            ..DumpOptions::PYTHON_DEFAULT
        },
    );
    URL_SAFE_NO_PAD.encode(text)
}

/// 宽松的 Base64 解码，与 Python `urlsafe_b64decode` 相同：忽略字母表以外的字符，凑满一组的填充结束内容。
fn decode_base64(source: &str) -> Option<Vec<u8>> {
    let padding = source.len().wrapping_neg() % 4;
    let mut out = Vec::new();
    let (mut buffer, mut held, mut pads) = (0_u32, 0_u32, 0_u32);
    for byte in source.bytes().chain(std::iter::repeat_n(b'=', padding)) {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' if held >= 2 => {
                pads += 1;
                if held + pads >= 4 {
                    return Some(out);
                }
                continue;
            }
            _ => continue,
        };
        pads = 0;
        buffer = buffer << 6 | u32::from(value);
        held = (held + 1) % 4;
        // 一组四个字符给出三个字节：第 2、3、4 个字符后各凑满一个。
        let spare = match held {
            2 => 4,
            3 => 2,
            0 => 0,
            _ => continue,
        };
        out.push((buffer >> spare).to_le_bytes()[0]);
    }
    (held == 0).then_some(out)
}

/// 还原来源标识；格式不正确时为 `None`。
#[must_use]
pub fn decode_source(source: &str) -> Option<(String, String, String)> {
    if !source.is_ascii() {
        return None;
    }
    let content = decode_base64(source)?;
    let [site, keyword, search_id]: [String; 3] = serde_json::from_slice(&content).ok()?;
    (!keyword.is_empty() && !search_id.is_empty()).then_some((site, keyword, search_id))
}

/// 手动分页的搜索目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageTarget {
    /// 按标题
    Title(TitleQuery),
    /// 按媒体身份
    Media(MediaQuery),
}

/// 一次手动分页请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageQuery {
    /// 搜索目标
    pub target: PageTarget,
    /// 页号，从 0 开始
    pub page: i64,
    /// 续页的来源标识；`None` 为首次请求
    pub source: Option<String>,
}

/// 一次站点请求的诊断事实；不带原始错误，避免泄露凭据。
#[derive(Debug, Clone)]
struct SiteFact {
    site_id: Option<i64>,
    site_name: String,
    attempted: bool,
    outcome: &'static str,
    raw_count: usize,
}

impl SiteFact {
    fn new(site: &str, name: Option<&Value>, observation: &Observation, returned: usize) -> Self {
        let raw_count = observation.raw_count.unwrap_or(returned);
        let outcome = match observation.outcome {
            SearchOutcome::Deferred => "cooldown",
            SearchOutcome::Error => "error",
            SearchOutcome::Success if observation.attempted && raw_count > 0 => "success",
            SearchOutcome::Success if observation.attempted => "empty",
            _ => "unknown",
        };
        let site_name = if site == PLUGIN {
            "插件资源源"
        } else {
            name.and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or("未知站点")
        };
        Self {
            site_id: site.parse().ok(),
            site_name: site_name.to_owned(),
            attempted: observation.attempted,
            outcome,
            raw_count,
        }
    }

    /// 同一站点多次请求时保留最需要注意的结论。
    fn priority(outcome: &str) -> u8 {
        match outcome {
            "empty" => 0,
            "success" => 1,
            "unknown" => 2,
            "cooldown" => 3,
            _ => 4,
        }
    }
}

/// 读到的一页：来源事实、资源与诊断。
struct PageRead {
    facts: Map<String, Value>,
    torrents: Vec<TorrentInfo>,
    sites: Vec<SiteFact>,
}

/// 读取页所需的共享部件。
#[derive(Clone)]
struct Reader {
    sources: Arc<SearchSources>,
    summaries: PageSummaries,
    clock: Arc<dyn Clock>,
    search_id: Arc<str>,
}

impl Reader {
    /// 读取一页。上一页摘要已失效时先补读上一页；请求失败不写摘要。
    async fn read(self, key: String, page: i64) -> Result<PageRead, SearchError> {
        let query = self
            .sources
            .queries
            .get(&key)
            .ok_or_else(|| SearchError::Page(INVALID_SOURCE.to_owned()))?;
        let name = self
            .sources
            .sites
            .get(&query.site)
            .and_then(|site| site.get("name"));
        let source = encode_source(&query.site, &query.keyword, &self.search_id);
        let mut read = PageRead {
            facts: object(json!({
                "source": source,
                "site_name": name,
                "page": page,
                "can_continue": false,
                "error": null,
            })),
            torrents: Vec::new(),
            sites: Vec::new(),
        };
        let pageable = self.sources.pageable(&key);
        if page >= MAX_SEARCH_PAGES || (page > 0 && !pageable) {
            return Ok(read);
        }
        let mut previous = None;
        if page > 0 {
            previous = self.summaries.get(&source, page - 1, self.clock.now());
            if previous.is_none() {
                let Ok((_, signature)) = self.request(&key, page - 1, &source, &mut read).await?
                else {
                    return Ok(read);
                };
                previous = Some(signature);
            }
        }
        let Ok((result, signature)) = self.request(&key, page, &source, &mut read).await? else {
            return Ok(read);
        };
        if previous.is_some_and(|previous| !previous.is_empty() && previous == signature) {
            return Ok(read);
        }
        let raw_count = result
            .observation
            .raw_count
            .unwrap_or(result.torrents.len());
        let more = pageable
            && raw_count > 0
            && result.observation.has_more != Some(false)
            && page + 1 < MAX_SEARCH_PAGES;
        read.facts.insert("can_continue".into(), more.into());
        read.torrents = result.torrents;
        Ok(read)
    }

    /// 请求一页并记录摘要；未完成时把原因写入来源事实，返回内层错误。
    async fn request(
        &self,
        key: &str,
        page: i64,
        source: &str,
        read: &mut PageRead,
    ) -> Result<Result<(crate::sources::ScanPage, String), ()>, SearchError> {
        let site = &self.sources.queries[key].site;
        let result = self.sources.fetch(key, page, None).await?;
        let observation = &result.observation;
        read.sites.push(SiteFact::new(
            site,
            read.facts.get("site_name"),
            observation,
            result.torrents.len(),
        ));
        if !observation.attempted || observation.outcome != SearchOutcome::Success {
            let error = observation
                .error
                .as_deref()
                .filter(|error| !error.is_empty())
                .unwrap_or("本页请求未完成，请继续加载重试");
            read.facts.insert("error".into(), error.into());
            read.facts
                .insert("can_continue".into(), (site != PLUGIN).into());
            return Ok(Err(()));
        }
        let signature = search_page_signature(result.torrents.iter().map(search_resource_id))
            .unwrap_or_default();
        self.summaries
            .set(source, page, signature.clone(), self.clock.now());
        Ok(Ok((result, signature)))
    }
}

/// 一次手动分页请求的状态。
struct ManualPage {
    plan: MediaSearchPlan,
    /// 按标题搜索时的过滤规则；按媒体搜索为 `None`
    title_rules: Option<TitleRules>,
    reader: Reader,
    page: i64,
    torrents: Vec<TorrentInfo>,
    counts: Counts,
    sites: Vec<SiteFact>,
}

/// 准备阶段的失败：前者告知用户，后者结束搜索。
enum Prepare {
    Reject(&'static str),
    Fail(SearchError),
}

impl From<SearchError> for Prepare {
    fn from(error: SearchError) -> Self {
        Self::Fail(error)
    }
}

impl SearchService {
    /// 执行一次手动分页请求并发布事件：各来源的预览、过滤进度、整页结果与完成。
    ///
    /// 首页沿用普通搜索的结果缓存与上次搜索参数，续页不改动它们，累计结果由客户端保存。
    ///
    /// # Errors
    ///
    /// 站点目录、系统配置或识别服务不可用。
    pub async fn stream_page(
        &self,
        query: &PageQuery,
        user_id: Option<i64>,
        sink: EventSink<'_>,
    ) -> Result<(), SearchError> {
        let manual = match self.prepare_page(query).await {
            Ok(manual) => manual,
            Err(Prepare::Fail(error)) => return Err(error),
            Err(Prepare::Reject(message)) => {
                sink(object(json!({"type": "error", "message": message})));
                return Ok(());
            }
        };
        self.page_events(manual, query, user_id, sink).await
    }

    async fn prepare_page(&self, query: &PageQuery) -> Result<ManualPage, Prepare> {
        let (media, mut keyword, sites, no_exists, by_imdb_id) = match &query.target {
            PageTarget::Title(title) => {
                let mut media = MediaInfo::new();
                media.set("title", title.title.clone().into());
                media.set("names", vec![title.title.clone()].into());
                media.set_type(Some(title.mtype.unwrap_or(MediaType::Unknown)));
                let keyword = Some(title.title.clone());
                (media, keyword, &title.sites, None, false)
            }
            PageTarget::Media(target) => {
                let media = self
                    .recognize(target)
                    .await?
                    .ok_or(Prepare::Reject("媒体信息识别失败"))?;
                let supplemented = self
                    .chain
                    .deps
                    .recognizer
                    .supplement(&media)
                    .await
                    .map_err(SearchError::Recognize)?;
                let media = supplemented.unwrap_or(media);
                let no_exists = missing_season(&media, target.season);
                (media, None, &target.sites, no_exists, target.by_imdb_id())
            }
        };
        let rule_groups = self.chain.search_rule_groups().await?;
        let mut sites = sites.clone();
        let mut search_id = (self.ids)();
        if let Some(source) = &query.source {
            let (site, word, id) = decode_source(source).ok_or(Prepare::Reject(INVALID_SOURCE))?;
            sites = site.parse().ok().into_iter().collect();
            keyword = Some(word);
            search_id = id;
        }
        let title_rules = match &query.target {
            PageTarget::Title(_) => Some(self.chain.title_rules(rule_groups.clone()).await?),
            PageTarget::Media(_) => None,
        };
        let plan = MediaSearchPlan {
            media,
            keyword,
            no_exists,
            sites,
            rule_groups: Some(rule_groups),
            by_imdb_id,
            ..MediaSearchPlan::default()
        };
        let sources = SearchSources::new(&self.chain, &plan).await?;
        Ok(ManualPage {
            plan,
            title_rules,
            reader: Reader {
                sources: Arc::new(sources),
                summaries: self.pages.clone(),
                clock: Arc::clone(&self.chain.deps.clock),
                search_id: search_id.into(),
            },
            page: query.page.max(0),
            torrents: Vec::new(),
            counts: Counts::new(),
            sites: Vec::new(),
        })
    }

    async fn page_events(
        &self,
        mut manual: ManualPage,
        query: &PageQuery,
        user_id: Option<i64>,
        sink: EventSink<'_>,
    ) -> Result<(), SearchError> {
        let initial = query.source.is_none();
        let all_names = (self.chain.deps.settings)().multiple_name;
        let mut keys = match &query.source {
            None => manual.sources().add_keywords(all_names),
            Some(source) => manual.resume(source),
        };
        let mut reads: HashMap<String, (Map<String, Value>, Vec<TorrentInfo>)> = HashMap::new();
        let mut contexts = Vec::new();
        let mut preview_count = 0;
        while !keys.is_empty() {
            for round in site_rounds(&manual.reader.sources, &keys) {
                let mut pages = self.start_round(&manual, &round);
                while let Some(page) = pages.next().await? {
                    let Some(read) = page.items.into_iter().next() else {
                        continue;
                    };
                    manual.sites.extend(read.sites);
                    manual.torrents.extend(read.torrents.iter().cloned());
                    let previews = self.preview(&manual, &read.torrents).await?;
                    preview_count += previews.len();
                    reads.insert(round[page.source].clone(), (read.facts, read.torrents));
                    let (done, total) = (reads.len(), manual.reader.sources.queries.len());
                    #[allow(clippy::cast_precision_loss)]
                    let value = done as f64 / total as f64 * 90.0;
                    sink(object(json!({
                        "type": "append",
                        "stage": "searching",
                        "value": value,
                        "text": format!("已完成 {done} / {total} 个搜索来源"),
                        "items": self.chain.dump(&previews),
                        "total_items": preview_count,
                        "candidate_items": manual.torrents.len(),
                    })));
                }
            }
            // 完成先后只影响预览，整页结果仍按来源顺序处理。
            manual.torrents = manual
                .reader
                .sources
                .queries
                .keys()
                .filter_map(|key| reads.get(key))
                .flat_map(|(_, torrents)| torrents.iter().cloned())
                .collect();
            sink(object(json!({
                "type": "progress",
                "stage": "filtering",
                "value": 98,
                "text": format!("正在过滤匹配 {} 个候选资源 ...", manual.torrents.len()),
            })));
            contexts = self.page_results(&mut manual).await?;
            if !contexts.is_empty() || !initial {
                break;
            }
            keys = manual.sources().add_keywords(false);
        }
        let diagnostics = self.diagnostics(&manual, contexts.len()).await?;
        let items = self.chain.dump(&contexts);
        if initial {
            let params = manual.params(&query.target);
            self.state.save_results(contexts).await?;
            self.state.save_params(&params).await?;
            self.state
                .save_context(user_id, &params, &items, diagnostics.clone())
                .await?;
        }
        let facts: Vec<Value> = manual
            .reader
            .sources
            .queries
            .keys()
            .filter_map(|key| Some(Value::Object(reads.get(key)?.0.clone())))
            .collect();
        let total = items.len();
        sink(object(json!({
            "type": "replace",
            "stage": "filtered",
            "value": 100,
            "items": items,
            "total_items": total,
            "candidate_items": manual.torrents.len(),
            "sources": facts,
        })));
        sink(object(json!({
            "type": "done",
            "stage": "done",
            "total_items": total,
            "sources": facts,
            "diagnostics": diagnostics,
        })));
        Ok(())
    }

    fn start_round(&self, manual: &ManualPage, keys: &[String]) -> SitePages<PageRead> {
        let reader = manual.reader.clone();
        let requested = keys.to_vec();
        SitePages::start(
            keys.to_vec(),
            vec![manual.page],
            (self.chain.deps.settings)().threadpool,
            Arc::new(move |source: usize, page: i64| {
                let read = reader.clone().read(requested[source].clone(), page);
                Box::pin(async move { Ok(vec![read.await?]) }) as BoxFuture<'static, _>
            }),
            Box::new(|_, _| false),
            self.chain.deps.stop.clone(),
        )
    }

    /// 按标题搜索的预览与最终结果用同一套过滤；按媒体搜索先显示未匹配的候选。
    async fn preview(
        &self,
        manual: &ManualPage,
        torrents: &[TorrentInfo],
    ) -> Result<Vec<DownloadContext>, SearchError> {
        let torrents = torrents.to_vec();
        if let Some(rules) = &manual.title_rules {
            return self.chain.title_contexts(torrents, rules).await;
        }
        let options = self.chain.deps.recognizer.parse_options();
        blocking(move || {
            torrents
                .iter()
                .map(|torrent| candidate_context(torrent, &options))
                .collect()
        })
        .await
    }

    async fn page_results(
        &self,
        manual: &mut ManualPage,
    ) -> Result<Vec<DownloadContext>, SearchError> {
        manual.counts.clear();
        if let Some(rules) = &manual.title_rules {
            let torrents = manual.torrents.clone();
            let contexts = self.chain.title_contexts(torrents, rules).await?;
            let rejected = manual.torrents.len() - contexts.len();
            manual
                .counts
                .insert("filter_rules".to_owned(), count(rejected));
            return Ok(contexts);
        }
        let plan = &manual.plan;
        self.chain
            .parse_result(
                &manual.torrents,
                ResultRequest {
                    media: &plan.media,
                    keyword: plan.keyword.as_deref(),
                    rule_groups: plan.rule_groups.as_deref(),
                    season_episodes: manual.reader.sources.season_episodes.as_ref(),
                    custom_words: &plan.custom_words,
                    filter_params: &plan.filter_params,
                    candidate_filter: None,
                },
                &mut manual.counts,
            )
            .await
    }

    /// 本次请求的诊断（Python `SearchDiagnostics`）：只描述这一页，规则没有使用不算资源被拒绝。
    async fn diagnostics(
        &self,
        manual: &ManualPage,
        retained: usize,
    ) -> Result<Value, SearchError> {
        let names = manual.plan.rule_groups.as_deref().unwrap_or_default();
        let media = manual.title_rules.is_none().then_some(&manual.plan.media);
        let (groups, invalid) = if names.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let rules = self.chain.rule_set().await?;
            (rules.explain(names, media), rules.diagnose(names, media))
        };
        let warning = |code: &str, group: Option<&str>| json!({"code": code, "rule_group": group});
        let mut warnings: Vec<Value> = groups
            .iter()
            .filter_map(|group| Some(warning(group.reason?, Some(&group.name))))
            .collect();
        for (name, error) in invalid {
            let mut item = warning(error.code.as_str(), Some(&name));
            if !error.rule_ids.is_empty() {
                item["rule_ids"] = error.rule_ids.into();
            }
            warnings.push(item);
        }
        let mut sites: IndexMap<Option<i64>, SiteFact> = IndexMap::new();
        let mut codes = BTreeSet::new();
        for fact in &manual.sites {
            codes.extend(match fact.outcome {
                "error" => Some("provider_error"),
                "cooldown" => Some("provider_cooldown"),
                "unknown" => Some("provider_outcome_unknown"),
                _ => None,
            });
            if let Some(site) = sites.get_mut(&fact.site_id) {
                site.raw_count += fact.raw_count;
                site.attempted |= fact.attempted;
                if SiteFact::priority(fact.outcome) > SiteFact::priority(site.outcome) {
                    site.outcome = fact.outcome;
                }
            } else {
                sites.insert(fact.site_id, fact.clone());
            }
        }
        warnings.extend(codes.into_iter().map(|code| warning(code, None)));
        let mut rejections: Vec<(&String, &i64)> = manual
            .counts
            .iter()
            .filter(|(code, count)| **count != 0 && *code != "matched")
            .collect();
        rejections.sort();
        Ok(json!({
            "version": 1,
            "search_id": &*manual.reader.search_id,
            "scope": "page",
            "searched_sites": sites.values().map(|site| json!({
                "site_id": site.site_id,
                "site_name": site.site_name,
                "attempted": site.attempted,
                "outcome": site.outcome,
                "raw_count": site.raw_count,
            })).collect::<Vec<_>>(),
            "stage_counts": {"candidates": manual.torrents.len(), "retained": retained},
            "rejection_reasons": rejections.iter().map(|(code, count)| json!({
                "code": code,
                "count": count,
            })).collect::<Vec<_>>(),
            "rule_groups": groups.iter().map(|group| json!({
                "name": group.name,
                "status": if group.reason.is_some() { "skipped" } else { "effective" },
                "reason": group.reason,
                "media_type": group.media_type,
                "categories": group.categories,
            })).collect::<Vec<_>>(),
            "warnings": warnings,
        }))
    }
}

fn count(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// 同一站点的多个关键词分到不同轮次，轮次内各站并发。
fn site_rounds(sources: &SearchSources, keys: &[String]) -> Vec<Vec<String>> {
    let mut grouped: IndexMap<&str, Vec<&String>> = IndexMap::new();
    for key in keys {
        if let Some(query) = sources.queries.get(key) {
            grouped.entry(&query.site).or_default().push(key);
        }
    }
    let rounds = grouped.values().map(Vec::len).max().unwrap_or(0);
    (0..rounds)
        .map(|index| {
            grouped
                .values()
                .filter_map(|group| group.get(index))
                .map(|key| (*key).clone())
                .collect()
        })
        .collect()
}

impl ManualPage {
    fn sources(&mut self) -> &mut SearchSources {
        Arc::make_mut(&mut self.reader.sources)
    }

    /// 续页只请求标识中的来源，直接用其中的关键词，不再按站点语言换词。
    fn resume(&mut self, source: &str) -> Vec<String> {
        let Some((site, keyword, _)) = decode_source(source) else {
            return Vec::new();
        };
        let sources = self.sources();
        if !sources.sites.contains_key(&site) {
            return Vec::new();
        }
        let key = format!("{site}:{keyword}");
        sources.queries = IndexMap::from([(key.clone(), SourceQuery { site, keyword })]);
        vec![key]
    }

    /// 首页写入上次搜索的参数；按媒体搜索时以识别结果的身份与类型为准。
    fn params(&self, target: &PageTarget) -> SearchParams {
        let media = &self.plan.media;
        let common = SearchParams {
            mtype: media.media_type(),
            area: Some("title".to_owned()),
            ..SearchParams::default()
        };
        match target {
            PageTarget::Title(query) => SearchParams {
                keyword: Some(query.title.clone()),
                sites: query.sites.clone(),
                ..common
            },
            PageTarget::Media(query) => SearchParams {
                identity: text(media, "media_source").zip(text(media, "media_id")),
                area: query
                    .area
                    .clone()
                    .filter(|area| !area.is_empty())
                    .or(common.area.clone()),
                season: query.season,
                sites: query.sites.clone(),
                ..common
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(second).unwrap()
    }

    #[test]
    fn summaries_expire_and_stay_bounded() {
        let pages = PageSummaries::default();
        pages.set("a", 0, "x".into(), at(0));
        let shared = pages.clone();
        assert_eq!(shared.get("a", 0, at(SUMMARY_TTL - 1)), Some("x".into()));
        assert_eq!(shared.get("a", 0, at(SUMMARY_TTL)), None);
        for page in 0..SUMMARY_LIMIT {
            pages.set("b", count(page), String::new(), at(10));
            // 一直在用的摘要不会被挤掉。
            assert_eq!(pages.get("a", 0, at(10)), Some("x".into()));
        }
        assert_eq!(pages.get("b", 0, at(10)), None);
        assert_eq!(pages.get("b", 1, at(10)), Some(String::new()));
    }
}
