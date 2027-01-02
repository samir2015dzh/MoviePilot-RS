//! 搜索资源的过滤、身份匹配、上下文投影与去重（Python `app/chain/search/result.py`）。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexMap;
use mp_core::pyjson::float_repr;
use mp_download::submission::context::media_text;
use mp_download::submission::{DownloadContext, TorrentInfo};
use mp_filter::{
    ExtraFilterParams, SortContext, SortMediaInfo, filter_torrent_reason, match_season_episodes,
};
use mp_meta::{MediaType, MetaInfo, ParseOptions, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_recognize::identity::resolve_values;

use crate::chain::{ProgressGuard, SearchChain};
use crate::collection::{ResourceEvidence, Targets, search_resource_id};
use crate::error::SearchError;
use crate::matching::{
    SeasonEpisodes, label, match_torrent, requires_identity_disambiguation, same_work_evidence,
};
use crate::plan::{CandidateFilter, text};
use crate::ports::{SearchConfig, SearchProgress};
use crate::rules::{Explained, RuleSet, torrent_snapshot};

/// 一次后台解析的资源数；块间检查停止与取消。
const CHUNK: usize = 32;
/// `IMDb` 身份的来源标识。
const IMDB: &str = "imdb";

/// 各筛选阶段的计数，键为 `filter_params`、`filter_rules`、`title_missing`、`scope_mismatch`、`matched`、
/// `identity_mismatch`、`caller_filter`、`duplicate`。
pub type Counts = IndexMap<String, i64>;

fn count(counts: &mut Counts, key: &str, amount: usize) {
    *counts.entry(key.to_owned()).or_insert(0) += i64::try_from(amount).unwrap_or(i64::MAX);
}

/// 同名消歧的识别键：中文名、英文名、年份与季范围。
pub type DisambiguationKey = (String, String, String, Option<i64>, Option<i64>);
/// 同名消歧结果；`None` 表示按名称没有识别到作品。
pub type DisambiguationCache = HashMap<DisambiguationKey, Option<MediaInfo>>;

fn disambiguation_key(meta: &MetaInfo) -> DisambiguationKey {
    (
        meta.cn_name.clone().unwrap_or_default(),
        meta.en_name.clone().unwrap_or_default(),
        meta.year.clone().unwrap_or_default(),
        meta.begin_season,
        meta.end_season,
    )
}

/// 过滤与匹配的条件。
#[derive(Clone, Copy)]
pub struct ResultRequest<'a> {
    /// 目标媒体
    pub media: &'a MediaInfo,
    /// 用户指定的搜索词，只用于日志
    pub keyword: Option<&'a str>,
    /// 优先级过滤规则组；`None` 时使用系统配置
    pub rule_groups: Option<&'a [String]>,
    /// 限定的季集；`None` 或空表示不限
    pub season_episodes: Option<&'a SeasonEpisodes>,
    /// 标题解析使用的自定义识别词
    pub custom_words: &'a [String],
    /// 附加过滤条件
    pub filter_params: &'a ExtraFilterParams,
    /// 额外筛选
    pub candidate_filter: Option<&'a CandidateFilter>,
}

impl std::fmt::Debug for ResultRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResultRequest")
            .field("media", &self.media.title())
            .field("keyword", &self.keyword)
            .field("rule_groups", &self.rule_groups)
            .field("season_episodes", &self.season_episodes)
            .finish_non_exhaustive()
    }
}

/// 一条资源的识别记录，按资源去重键缓存，跨页复用。
#[derive(Debug, Clone, PartialEq)]
pub struct IdentityRecord {
    /// 覆盖的目标；`None` 表示识别还不能给出结论，下次重新识别
    pub targets: Option<Targets>,
    /// 命中的身份依据
    pub source: Option<String>,
    /// 从资源标题解析的元数据
    pub meta: MetaInfo,
    /// 覆盖的各季最大集号
    pub latest: Vec<(String, i64)>,
}

/// 资源标题与副标题的元数据。
fn torrent_meta(torrent: &TorrentInfo, words: &[String], options: &ParseOptions) -> MetaInfo {
    let title = torrent.title();
    let meta = parse_metainfo(
        title.as_deref().unwrap_or_default(),
        torrent.description().as_deref(),
        Some(words),
        options,
    );
    if title != meta.org_string {
        tracing::info!(
            "种子名称应用识别词后发生改变：{} => {}",
            title.as_deref().unwrap_or("None"),
            meta.org_string.as_deref().unwrap_or("None")
        );
    }
    meta
}

pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, SearchError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| SearchError::Task(error.to_string()))
}

/// 资源覆盖的目标：只与本轮缺集相交，整季资源覆盖该季全部目标。
#[must_use]
pub fn resource_targets(meta: &MetaInfo, targets: &Targets, media: &MediaInfo) -> Targets {
    let movie = media.media_type() == Some(MediaType::Movie);
    let seasons = meta.season_list();
    let episodes = meta.episode_list();
    targets
        .iter()
        .filter(|target| {
            if movie {
                return *target == "movie";
            }
            let Some((season, episode)) = target.split_once(':') else {
                return false;
            };
            season.parse().is_ok_and(|season| seasons.contains(&season))
                && (episode == "season"
                    || episodes.is_empty()
                    || episode
                        .parse()
                        .is_ok_and(|episode| episodes.contains(&episode)))
        })
        .cloned()
        .collect()
}

/// 资源覆盖的各季最大集号；整季包没有集号，不参与站点已收录范围判断。
fn resource_latest(meta: &MetaInfo, media: &MediaInfo) -> Vec<(String, i64)> {
    if media.media_type() == Some(MediaType::Movie) {
        return Vec::new();
    }
    let Some(latest) = meta.episode_list().into_iter().max() else {
        return Vec::new();
    };
    meta.season_list()
        .into_iter()
        .map(|season| (season.to_string(), latest))
        .collect()
}

fn context_media(media: &MediaInfo) -> MediaInfo {
    let mut media = media.clone();
    media.clear();
    media
}

fn build_context(
    torrent: TorrentInfo,
    meta: MetaInfo,
    source: String,
    media: MediaInfo,
) -> DownloadContext {
    DownloadContext {
        resource_source: "search".to_owned(),
        match_source: source,
        candidate_recognized: false,
        media_info_is_target: true,
        match_status: Some("exact".to_owned()),
        match_reason: Some("matched".to_owned()),
        ..DownloadContext::new(meta, media, torrent)
    }
}

/// 由保存的识别结果重建命中目标的上下文，不带识别依据。
#[must_use]
pub fn restored_context(
    torrent: TorrentInfo,
    mut meta: MetaInfo,
    media: &MediaInfo,
) -> DownloadContext {
    meta.media_type = media.media_type().unwrap_or(MediaType::Unknown);
    DownloadContext {
        match_reason: None,
        ..build_context(torrent, meta, "unknown".to_owned(), context_media(media))
    }
}

/// 未经匹配的候选预览，只带资源自身的解析信息。
#[must_use]
pub fn candidate_context(torrent: &TorrentInfo, options: &ParseOptions) -> DownloadContext {
    let meta = parse_metainfo(
        &torrent.title().unwrap_or_default(),
        torrent.description().as_deref(),
        None,
        options,
    );
    DownloadContext {
        meta: Some(meta),
        torrent: Some(torrent.clone()),
        resource_source: "search".to_owned(),
        media_info_is_target: false,
        match_status: Some("candidate".to_owned()),
        match_reason: Some("unverified".to_owned()),
        ..DownloadContext::default()
    }
}

/// 按站点、标题和描述去重：保留首次出现的位置与最后一次的内容。
#[must_use]
pub fn remove_duplicate(contexts: Vec<DownloadContext>) -> Vec<DownloadContext> {
    let mut unique: IndexMap<String, DownloadContext> = IndexMap::new();
    for context in contexts {
        let key = context
            .torrent
            .as_ref()
            .map_or_else(|| "__".to_owned(), search_resource_id);
        unique.insert(key, context);
    }
    unique.into_values().collect()
}

/// 不经识别服务就能得出的匹配结论。
enum Draft {
    TitleMissing,
    ScopeMismatch,
    Mismatch,
    Matched(MetaInfo, &'static str),
    /// 只靠别名命中，要按名称再识别一次
    Ambiguous(MetaInfo),
}

enum Verdict {
    Mismatch,
    Matched(&'static str),
    Ambiguous,
}

fn match_source(
    torrent: &TorrentInfo,
    meta: &MetaInfo,
    media: &MediaInfo,
    season_episodes: &SeasonEpisodes,
) -> Verdict {
    if let Some((source, id)) = resolve_values(torrent.get("media_source"), torrent.get("media_id"))
        && source == IMDB
        && Some(id) == text(media, "imdb_id")
    {
        tracing::info!(
            "{} 通过IMDBID匹配到资源：{}",
            media_text(media, "title").as_deref().unwrap_or("None"),
            label(torrent)
        );
        return Verdict::Matched(IMDB);
    }
    if !match_torrent(media, meta, torrent, Some(season_episodes)) {
        Verdict::Mismatch
    } else if requires_identity_disambiguation(media, meta) {
        Verdict::Ambiguous
    } else {
        Verdict::Matched("title")
    }
}

/// 按系统配置的优先级排序，搜索结果与批量下载共用。
///
/// # Errors
///
/// 系统配置或站点数据无法读取。
pub async fn sort_contexts(
    config: &dyn SearchConfig,
    contexts: Vec<DownloadContext>,
) -> Result<Vec<DownloadContext>, SearchError> {
    if contexts.is_empty() {
        return Ok(contexts);
    }
    let priority = config
        .get("TorrentsPriority")
        .await
        .map_err(SearchError::Config)?;
    let priority: Vec<String> = priority
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|rule| rule.as_str().map(str::to_owned))
        .collect();
    // 数据按更新时间倒序，同名站点以最后写入的为准；写法与 Python 的 `str(float)` 相同。
    let uploads: HashMap<String, String> = config
        .site_uploads()
        .await
        .map_err(SearchError::Config)?
        .into_iter()
        .filter_map(|site| {
            let upload = site.upload.filter(|upload| *upload != 0.0);
            Some((
                site.name?,
                upload.map_or_else(|| "0".to_owned(), float_repr),
            ))
        })
        .collect();
    blocking(move || {
        let items: Vec<SortContext<usize>> = contexts
            .iter()
            .enumerate()
            .map(|(at, context)| SortContext {
                payload: at,
                meta_info: context.meta.clone(),
                media_info: context.media.as_ref().map(|media| SortMediaInfo {
                    title: media_text(media, "title"),
                    ..SortMediaInfo::default()
                }),
                torrent_info: context
                    .torrent
                    .as_ref()
                    .map(|torrent| torrent_snapshot(torrent, None)),
            })
            .collect();
        let mut slots: Vec<Option<DownloadContext>> = contexts.into_iter().map(Some).collect();
        mp_filter::sort_torrents(&items, Some(&priority), &uploads)
            .into_iter()
            .filter_map(|item| slots[item.payload].take())
            .collect()
    })
    .await
}

impl SearchChain {
    /// 按名称再识别一次，只有明确属于另一部作品才排除；按名称识别不到时保留别名匹配结果。
    async fn same_work(
        &self,
        torrent: &TorrentInfo,
        meta: &mut MetaInfo,
        media: &MediaInfo,
        cache: &mut DisambiguationCache,
    ) -> Result<bool, SearchError> {
        let key = disambiguation_key(meta);
        if !cache.contains_key(&key) {
            let candidate = self
                .deps
                .recognizer
                .recognize_by_meta(meta)
                .await
                .map_err(SearchError::Recognize)?;
            cache.insert(key.clone(), candidate);
        }
        let Some(Some(candidate)) = cache.get(&key) else {
            tracing::debug!("{} 按名称未识别到作品，保留别名匹配结果", label(torrent));
            return Ok(true);
        };
        let (matched, evidence) = same_work_evidence(media, candidate, meta);
        if matched {
            tracing::debug!("{}，{evidence}，保留别名匹配结果", label(torrent));
        } else {
            tracing::info!(
                "跳过 {}（{}）：{evidence}",
                torrent.title().unwrap_or_default(),
                torrent.site_name().unwrap_or_default()
            );
        }
        Ok(matched)
    }

    /// 默认的搜索过滤规则组。
    pub(crate) async fn search_rule_groups(&self) -> Result<Vec<String>, SearchError> {
        let value = self
            .deps
            .config
            .get("SearchFilterRuleGroups")
            .await
            .map_err(SearchError::Config)?;
        Ok(value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect())
    }

    /// 当前保存的规则组与自定义规则。
    pub(crate) async fn rule_set(&self) -> Result<RuleSet, SearchError> {
        let policy = self
            .deps
            .policy
            .as_ref()
            .and_then(|source| source.active_policy());
        RuleSet::load(&*self.deps.config, policy)
            .await
            .map_err(SearchError::Config)
    }

    /// 对一个站点的资源执行附加参数和优先级规则过滤，返回保留的下标与规则优先级。
    async fn filter_site(
        &self,
        torrents: Arc<Vec<TorrentInfo>>,
        request: &ResultRequest<'_>,
        rules: Option<(&Arc<RuleSet>, &[String])>,
        counts: &mut Counts,
    ) -> Result<Vec<(usize, Option<i64>)>, SearchError> {
        let activity = self.activity.as_deref();
        let reject = |torrent: &TorrentInfo, reason: &str| {
            if let Some(activity) = activity {
                activity.resource(torrent, "rejected", Some(reason));
            }
        };
        if let Some(activity) = activity {
            for torrent in &*torrents {
                activity.resource(torrent, "related", None);
            }
        }
        let mut kept: Vec<(usize, Option<i64>)> =
            (0..torrents.len()).map(|at| (at, None)).collect();
        if !request.filter_params.is_empty() {
            let params = request.filter_params.clone();
            let items = Arc::clone(&torrents);
            let reasons = blocking(move || {
                items
                    .iter()
                    .map(|torrent| filter_torrent_reason(&torrent_snapshot(torrent, None), &params))
                    .collect::<Vec<_>>()
            })
            .await?;
            kept.retain(|(at, _)| reasons[*at].is_none());
            for (torrent, reason) in torrents.iter().zip(&reasons) {
                if let Some(reason) = reason {
                    reject(torrent, reason);
                }
            }
            let rejected = torrents.len() - kept.len();
            count(counts, "filter_params", rejected);
            if rejected > 0 {
                tracing::info!(
                    scope_only = true,
                    "附加参数过滤排除 {rejected} 个资源（质量、分辨率等订阅要求）"
                );
            }
        }
        if let Some((rules, names)) = rules.filter(|_| !kept.is_empty()) {
            let before = std::mem::take(&mut kept);
            let selected: Vec<TorrentInfo> =
                before.iter().map(|(at, _)| torrents[*at].clone()).collect();
            let rules = Arc::clone(rules);
            let names = names.to_vec();
            let media = request.media.clone();
            let options = self.deps.recognizer.parse_options();
            let explain = activity.is_some();
            let mut rejections = HashMap::new();
            let outcome = blocking(move || {
                if explain {
                    return rules.filter_explained(&names, &selected, Some(&media), &options);
                }
                let found = rules.filter(&names, &selected, Some(&media), &options)?;
                Ok(found.map(|matches| Explained {
                    matches,
                    ..Explained::default()
                }))
            })
            .await?;
            kept = match outcome {
                Ok(None) => before.clone(),
                Ok(Some(found)) => {
                    rejections = found.rejections;
                    found
                        .matches
                        .into_iter()
                        .map(|(at, order)| (before[at].0, Some(order)))
                        .collect()
                }
                // 与 Python 的模块调度一致：规则出错时记日志，这个站点的资源全部排除。
                Err(error) => {
                    tracing::error!("过滤规则执行失败：{error}");
                    Vec::new()
                }
            };
            let accepted: HashSet<usize> = kept.iter().map(|(at, _)| *at).collect();
            if let Some(activity) = activity {
                for (order, (at, _)) in before.iter().enumerate() {
                    if !accepted.contains(at) {
                        let rejection = rejections.remove(&order).unwrap_or_default();
                        activity.rejected_by_rules(&torrents[*at], &rejection);
                    }
                }
            }
            let rejected = before.len() - kept.len();
            count(counts, "filter_rules", rejected);
            if rejected > 0 {
                tracing::info!(scope_only = true, "优先级过滤规则排除 {rejected} 个资源");
            }
        }
        Ok(kept)
    }

    /// 逐站点过滤资源，保持输入顺序；返回保留的下标，命中规则的资源写入 `pri_order`。
    async fn filter_torrents(
        &self,
        torrents: &mut [TorrentInfo],
        request: &ResultRequest<'_>,
        rule_groups: &[String],
        progress: &dyn SearchProgress,
        counts: &mut Counts,
    ) -> Result<Vec<usize>, SearchError> {
        if request.filter_params.is_empty() && rule_groups.is_empty() {
            return Ok((0..torrents.len()).collect());
        }
        let rules = if rule_groups.is_empty() {
            None
        } else {
            Some(Arc::new(self.rule_set().await?))
        };
        let mut sites: IndexMap<(Option<i64>, Option<String>), Vec<usize>> = IndexMap::new();
        for (at, torrent) in torrents.iter().enumerate() {
            sites
                .entry((torrent.site(), torrent.site_name()))
                .or_default()
                .push(at);
        }
        let mut retained = BTreeSet::new();
        let total = sites.len();
        for (done, indexes) in sites.values().enumerate() {
            let items = Arc::new(indexes.iter().map(|at| torrents[*at].clone()).collect());
            let rules = rules.as_ref().map(|rules| (rules, rule_groups));
            for (at, order) in self.filter_site(items, request, rules, counts).await? {
                if let Some(order) = order {
                    torrents[indexes[at]].set("pri_order", order.into());
                }
                retained.insert(indexes[at]);
            }
            let done = done + 1;
            #[allow(clippy::cast_precision_loss)]
            progress.update(
                done as f64 / total as f64 * 50.0,
                &format!("正在过滤，已完成 {done} / {total} 个站点 ..."),
            );
        }
        Ok(retained.into_iter().collect())
    }

    /// 解析标题并得出不依赖识别服务的匹配结论。
    async fn draft(
        &self,
        torrents: Vec<TorrentInfo>,
        media: &Arc<MediaInfo>,
        season_episodes: &Arc<SeasonEpisodes>,
        custom_words: &Arc<Vec<String>>,
        check_scope: bool,
    ) -> Result<Vec<(TorrentInfo, Draft)>, SearchError> {
        let media = Arc::clone(media);
        let seasons = Arc::clone(season_episodes);
        let words = Arc::clone(custom_words);
        let options = self.deps.recognizer.parse_options();
        blocking(move || {
            torrents
                .into_iter()
                .map(|torrent| {
                    if torrent.title().is_none_or(|title| title.is_empty()) {
                        return (torrent, Draft::TitleMissing);
                    }
                    let meta = torrent_meta(&torrent, &words, &options);
                    if check_scope && !seasons.is_empty() && !match_season_episodes(&meta, &seasons)
                    {
                        tracing::debug!("种子 {} 不在需要的季集范围内", label(&torrent));
                        return (torrent, Draft::ScopeMismatch);
                    }
                    let draft = match match_source(&torrent, &meta, &media, &seasons) {
                        Verdict::Mismatch => Draft::Mismatch,
                        Verdict::Matched(source) => Draft::Matched(meta, source),
                        Verdict::Ambiguous => Draft::Ambiguous(meta),
                    };
                    (torrent, draft)
                })
                .collect()
        })
        .await
    }

    /// 按输入顺序匹配资源，并复用同名候选的识别结果。
    async fn match_torrents(
        &self,
        torrents: Vec<TorrentInfo>,
        request: &ResultRequest<'_>,
        progress: &dyn SearchProgress,
        counts: &mut Counts,
    ) -> Result<Vec<DownloadContext>, SearchError> {
        let total = torrents.len();
        progress.update(51.0, &format!("开始匹配，总 {total} 个资源 ..."));
        let media = Arc::new(request.media.clone());
        let target = context_media(request.media);
        let seasons = Arc::new(request.season_episodes.cloned().unwrap_or_default());
        let words = Arc::new(request.custom_words.to_vec());
        let mut cache = DisambiguationCache::new();
        let mut contexts = Vec::new();
        let mut done = 0_usize;
        let mut rest = torrents.into_iter();
        while !self.deps.stop.is_stopped() {
            let chunk: Vec<TorrentInfo> = rest.by_ref().take(CHUNK).collect();
            if chunk.is_empty() {
                break;
            }
            for (torrent, draft) in self.draft(chunk, &media, &seasons, &words, true).await? {
                done += 1;
                #[allow(clippy::cast_precision_loss)]
                progress.update(
                    done as f64 / total as f64 * 96.0,
                    &format!(
                        "正在匹配 {}，已完成 {done} / {total} ...",
                        torrent.site_name().as_deref().unwrap_or("None")
                    ),
                );
                let (key, matched) = match draft {
                    Draft::TitleMissing => ("title_missing", None),
                    Draft::ScopeMismatch => ("scope_mismatch", None),
                    Draft::Mismatch => ("identity_mismatch", None),
                    Draft::Matched(meta, source) => ("matched", Some((meta, source))),
                    Draft::Ambiguous(mut meta) => {
                        if self
                            .same_work(&torrent, &mut meta, &media, &mut cache)
                            .await?
                        {
                            ("matched", Some((meta, "title")))
                        } else {
                            ("identity_mismatch", None)
                        }
                    }
                };
                count(counts, key, 1);
                if let Some((meta, source)) = matched {
                    contexts.push(build_context(
                        torrent,
                        meta,
                        source.to_owned(),
                        target.clone(),
                    ));
                }
            }
        }
        let text = format!("匹配完成，共匹配到 {} 个资源", contexts.len());
        tracing::info!("{text}");
        progress.update(97.0, &text);
        Ok(contexts)
    }

    /// 按系统配置的优先级排序。
    ///
    /// # Errors
    ///
    /// 系统配置或站点数据无法读取。
    pub async fn sort_contexts(
        &self,
        contexts: Vec<DownloadContext>,
    ) -> Result<Vec<DownloadContext>, SearchError> {
        sort_contexts(self.deps.config.as_ref(), contexts).await
    }

    /// 过滤、匹配、排序并去重搜索结果；`counts` 累计各阶段的计数。
    ///
    /// # Errors
    ///
    /// 系统配置无法读取，或同名消歧时识别服务出错。
    pub async fn parse_result(
        &self,
        torrents: &[TorrentInfo],
        request: ResultRequest<'_>,
        counts: &mut Counts,
    ) -> Result<Vec<DownloadContext>, SearchError> {
        let subject = || {
            request
                .keyword
                .filter(|keyword| !keyword.is_empty())
                .map(str::to_owned)
                .or_else(|| media_text(request.media, "title"))
                .unwrap_or_default()
        };
        if torrents.is_empty() {
            tracing::warn!("{} 未搜索到资源", subject());
            return Ok(Vec::new());
        }
        let configured;
        let rule_groups = if let Some(groups) = request.rule_groups {
            groups
        } else {
            configured = self.search_rule_groups().await?;
            configured.as_slice()
        };
        if !rule_groups.is_empty() {
            tracing::info!("开始过滤规则/剧集过滤，使用规则组：{rule_groups:?} ...");
        }
        let guard = ProgressGuard::start(&self.deps.progress);
        let progress = &*self.deps.progress;
        guard.update(
            0.0,
            &format!("开始过滤，总 {} 个资源，请稍候...", torrents.len()),
        );
        let mut torrents = torrents.to_vec();
        let kept = self
            .filter_torrents(&mut torrents, &request, rule_groups, progress, counts)
            .await?;
        if !rule_groups.is_empty() && kept.is_empty() {
            tracing::warn!("{} 没有符合过滤规则的资源", subject());
            return Ok(Vec::new());
        }
        guard.update(50.0, &format!("过滤完成，剩余 {} 个资源", kept.len()));
        let kept: HashSet<usize> = kept.into_iter().collect();
        let filtered = torrents
            .into_iter()
            .enumerate()
            .filter(|(at, _)| kept.contains(at))
            .map(|(_, torrent)| torrent)
            .collect();
        let mut contexts = self
            .match_torrents(filtered, &request, progress, counts)
            .await?;
        if let Some(filter) = request.candidate_filter {
            let before = contexts.len();
            contexts = filter(contexts);
            count(
                counts,
                "caller_filter",
                before.saturating_sub(contexts.len()),
            );
        }
        guard.update(
            99.0,
            &format!("正在对 {} 个资源进行排序，请稍候...", contexts.len()),
        );
        let sorted = self.sort_contexts(contexts).await?;
        let before = sorted.len();
        let contexts = remove_duplicate(sorted);
        if before > contexts.len() {
            count(counts, "duplicate", before - contexts.len());
        }
        let text = format!("搜索完成，共 {} 个资源", contexts.len());
        tracing::info!("{text}");
        guard.update(100.0, &text);
        Ok(contexts)
    }

    /// 下载规则生效前识别一页资源，返回每条资源的覆盖证据与命中目标作品的上下文（按资源去重键）。
    ///
    /// 识别结果写入 `cache` 供后续页复用；识别服务没有给出结论的资源不作为缺席证据，下次重新识别。
    ///
    /// # Errors
    ///
    /// 识别服务出错。
    pub async fn identify_page(
        &self,
        torrents: &[TorrentInfo],
        media: &MediaInfo,
        targets: &Targets,
        custom_words: &[String],
        cache: &mut IndexMap<String, IdentityRecord>,
        disambiguation: &mut DisambiguationCache,
    ) -> Result<(Vec<ResourceEvidence>, IndexMap<String, DownloadContext>), SearchError> {
        let mut seasons = SeasonEpisodes::new();
        if media.media_type() == Some(MediaType::Tv) {
            for (season, episode) in targets.iter().filter_map(|target| target.split_once(':')) {
                if let (Ok(season), Ok(episode)) = (season.parse(), episode.parse()) {
                    seasons.entry(season).or_default().push(episode);
                }
            }
        }
        let target = context_media(media);
        let shared = Arc::new(media.clone());
        let seasons = Arc::new(seasons);
        let words = Arc::new(custom_words.to_vec());
        let mut evidence = Vec::new();
        let mut contexts = IndexMap::new();
        for torrent in torrents {
            let key = search_resource_id(torrent);
            if cache
                .get(&key)
                .is_none_or(|record| record.targets.is_none())
            {
                let record = self
                    .identify(torrent, &shared, &seasons, &words, targets, disambiguation)
                    .await?;
                cache.insert(key.clone(), record);
            }
            let record = &cache[&key];
            evidence.push(ResourceEvidence {
                resource_id: key.clone(),
                targets: record.targets.clone(),
                latest: record.latest.clone(),
            });
            if let Some(source) = &record.source {
                let mut meta = record.meta.clone();
                meta.media_type = media.media_type().unwrap_or(MediaType::Unknown);
                contexts.insert(
                    key,
                    build_context(torrent.clone(), meta, source.clone(), target.clone()),
                );
            }
        }
        // 临时识别失败下一页允许重试；成功消歧在本轮复用。
        disambiguation.retain(|_, candidate| candidate.is_some());
        Ok((evidence, contexts))
    }

    async fn identify(
        &self,
        torrent: &TorrentInfo,
        media: &Arc<MediaInfo>,
        seasons: &Arc<SeasonEpisodes>,
        words: &Arc<Vec<String>>,
        targets: &Targets,
        disambiguation: &mut DisambiguationCache,
    ) -> Result<IdentityRecord, SearchError> {
        let item = torrent.clone();
        let shared = Arc::clone(media);
        let scope = Arc::clone(seasons);
        let words = Arc::clone(words);
        let options = self.deps.recognizer.parse_options();
        let (mut meta, verdict) = blocking(move || {
            let meta = torrent_meta(&item, &words, &options);
            let verdict = item
                .title()
                .is_some_and(|title| !title.is_empty())
                .then(|| match_source(&item, &meta, &shared, &scope));
            (meta, verdict)
        })
        .await?;
        let source = match &verdict {
            Some(Verdict::Matched(source)) => Some((*source).to_owned()),
            Some(Verdict::Ambiguous) => self
                .same_work(torrent, &mut meta, media, disambiguation)
                .await?
                .then(|| "title".to_owned()),
            Some(Verdict::Mismatch) | None => None,
        };
        let unknown = verdict.is_none()
            || matches!(disambiguation.get(&disambiguation_key(&meta)), Some(None));
        let matched = source.is_some();
        Ok(IdentityRecord {
            targets: (!unknown).then(|| {
                if matched {
                    resource_targets(&meta, targets, media)
                } else {
                    Targets::new()
                }
            }),
            latest: if matched && !unknown {
                resource_latest(&meta, media)
            } else {
                Vec::new()
            },
            source,
            meta,
        })
    }

    /// 对已识别的上下文应用下载规则并排序，不再次识别。
    ///
    /// # Errors
    ///
    /// 系统配置无法读取。
    pub async fn filter_identified_contexts(
        &self,
        contexts: Vec<DownloadContext>,
        request: ResultRequest<'_>,
    ) -> Result<Vec<DownloadContext>, SearchError> {
        let mut contexts = self.apply_rules(contexts, request).await?;
        if let Some(filter) = request.candidate_filter {
            contexts = filter(contexts);
        }
        self.sort_contexts(contexts).await
    }

    /// 只应用季集范围、附加参数与规则组，不排序，也不调用 [`ResultRequest::candidate_filter`]。
    ///
    /// # Errors
    ///
    /// 系统配置无法读取。
    pub async fn apply_rules(
        &self,
        contexts: Vec<DownloadContext>,
        request: ResultRequest<'_>,
    ) -> Result<Vec<DownloadContext>, SearchError> {
        let seasons = request
            .season_episodes
            .filter(|seasons| !seasons.is_empty());
        let mut contexts: Vec<DownloadContext> = contexts
            .into_iter()
            .filter(|context| {
                context.torrent.is_some()
                    && seasons.is_none_or(|seasons| {
                        context
                            .meta
                            .as_ref()
                            .is_some_and(|meta| match_season_episodes(meta, seasons))
                    })
            })
            .collect();
        let mut torrents: Vec<TorrentInfo> = contexts
            .iter()
            .filter_map(|context| context.torrent.clone())
            .collect();
        let kept = self
            .filter_torrents(
                &mut torrents,
                &request,
                request.rule_groups.unwrap_or_default(),
                &*self.deps.progress,
                &mut Counts::new(),
            )
            .await?;
        for (context, torrent) in contexts.iter_mut().zip(torrents) {
            context.torrent = Some(torrent);
        }
        let kept: HashSet<usize> = kept.into_iter().collect();
        Ok(contexts
            .into_iter()
            .enumerate()
            .filter(|(at, _)| kept.contains(at))
            .map(|(_, context)| context)
            .collect())
    }
}
