//! 候选预识别、身份复核与单条订阅的资源匹配（Python `app/chain/subscribe/match.py`）。
//!
//! 一轮匹配由 `mp-subscribe-refresh` 编排：先用 [`SubscribeChain::identify_candidates`] 预识别共享候选并建立
//! [`CandidateIndex`]，再对每条订阅调用 [`SubscribeChain::match_subscription`]。搜索（#82）共用
//! [`SubscribeChain::identify_target`]、[`SubscribeChain::apply_subscription_classification`]、[`same_media`] 与
//! [`crate::selection`]。
//!
//! 与 Python 的差异：每条订阅使用自己的候选副本，规则组给出的优先级不会带到下一条订阅；提交后的完成判定以提交
//! 时复核过的订阅为准，期间身份被改掉的订阅不用旧结果更新进度。

use std::collections::BTreeSet;

use mp_classify::model::{ClassificationResult, Selection};
use mp_classify::reference::resolve_category_reference;
use mp_download::batch::NoExists;
use mp_download::submission::context::media_title_year;
use mp_download::submission::{DownloadContext, SubscriptionGovernance, TorrentInfo};
use mp_filter::{ExtraFilterParams, filter_torrent_reason};
use mp_meta::{MediaType, MetaInfo, ParseOptions, is_global_custom_words_token, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_search::matching::{label, match_torrent};
use mp_search::rules::{RuleRejection, RuleSet, torrent_snapshot};
use serde_json::{Value, json};

use crate::candidates::{CandidateGroups, CandidateIndex, media_identity};
use crate::chain::{SubscribeChain, shown};
use crate::completion::CompletionCheck;
use crate::error::{SubscribeError, SubscribeResult, redact};
use crate::meta::build_subscribe_meta;
use crate::metadata::{FreshFacts, flag, same_target};
use crate::missing::{MissingError, NO_SEASON};
use crate::model::SubscriptionSnapshot;
use crate::policy::{CandidateRequest, covers_pending_episodes};
use crate::priority::{
    is_full_season_best_version_resource, prepare_best_version_tv_candidate, subscribe_media_key,
};
use crate::round::{ActivityResource, ActivityRun};
use crate::selection::SubscribeDefaults;

/// 一个候选连续识别失败的上限，达到后只按标题匹配。
const RECOGNIZE_LIMIT: i64 = 3;

/// 停止条件：停机、取消或超过执行时限。
pub type StopCheck<'a> = &'a (dyn Fn() -> bool + Send + Sync);

/// 单条订阅的匹配结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchOutcome {
    /// 已检查完，包括没有可用资源的情况。
    Completed,
    /// 中途停止。
    Skipped,
}

/// 单条订阅的匹配条件。
pub struct MatchRequest<'a> {
    /// 当前订阅。
    pub subscribe: SubscriptionSnapshot,
    /// 本轮共享候选。
    pub index: &'a CandidateIndex,
    /// 本轮新鲜媒体事实。
    pub facts: &'a mut FreshFacts,
    /// 本轮活动，记录每个资源的结论。
    pub run: &'a ActivityRun,
    /// 停止条件；为真时不再处理候选，也不再提交下载。
    pub stopped: StopCheck<'a>,
}

/// 已确定的订阅目标：识别用的元数据与带订阅分类的媒体。
#[derive(Debug, Clone)]
pub struct SubscribeTarget {
    /// 由订阅构造的元数据。
    pub meta: MetaInfo,
    /// 识别结果。
    pub media: MediaInfo,
}

/// 记录候选结论，并把下载链的结果写入活动。
struct Observer<'a> {
    run: &'a ActivityRun,
    stopped: StopCheck<'a>,
}

impl SubscriptionGovernance for Observer<'_> {
    fn report(&self, context: &DownloadContext, decision: &str, reason: Option<&str>) {
        let Some(torrent) = &context.torrent else {
            return;
        };
        let mut resource = ActivityResource::from(torrent);
        resource.download.clone_from(&context.subscription_download);
        self.run.resource(&resource, decision, reason);
    }

    fn cancelled(&self) -> bool {
        (self.stopped)()
    }
}

/// 候选识别出的媒体与订阅目标的类型和身份都一致（Python `_reconcile_candidate_media`）。
///
/// 同名的真人、动画与翻拍作品可能标题、别名和年份都相同，识别出不同身份的候选一律拒绝；不同类型的 TMDB 编号也
/// 不能互相比较。
#[must_use]
pub fn same_media(target: &MediaInfo, candidate: &MediaInfo, torrent: &TorrentInfo) -> bool {
    let kind = |media: &MediaInfo| media.media_type().unwrap_or(MediaType::Unknown);
    if kind(candidate) != kind(target) {
        tracing::debug!(
            "{} 媒体类型 {} != {}，已跳过",
            label(torrent),
            kind(candidate).as_str(),
            kind(target).as_str()
        );
        return false;
    }
    let shown = |identity: Option<(String, String)>| {
        identity.map_or_else(|| "无".to_owned(), |(source, id)| format!("{source}:{id}"))
    };
    let (known, wanted) = (candidate.identity(), target.identity());
    if known.is_some() && known != wanted {
        tracing::debug!(
            "{} 候选媒体ID与订阅目标不匹配：{} != {}，已跳过",
            label(torrent),
            shown(known),
            shown(wanted)
        );
        return false;
    }
    true
}

/// 订阅识别词是否会改变候选的解析结果（Python `_should_reparse_torrent_meta`）。
///
/// 含 `@global` 时只在结果与默认全局规则不同，或与候选缓存的原始标题不同时才需要，避免只命中全局规则的候选重复识别。
#[must_use]
pub fn should_reparse(
    torrent: &TorrentInfo,
    meta: &MetaInfo,
    custom_words: &[String],
    options: &ParseOptions,
) -> bool {
    let title = torrent
        .title()
        .filter(|title| !title.is_empty())
        .or_else(|| meta.org_string.clone())
        .unwrap_or_default();
    let subtitle = torrent.description();
    let matcher = options.words_matcher();
    let custom = matcher.prepare_with_subtitle(&title, subtitle.as_deref(), Some(custom_words));
    let applied = !custom.apply_words.is_empty();
    if !custom_words
        .iter()
        .any(|word| is_global_custom_words_token(word))
    {
        return applied;
    }
    let default = matcher.prepare_with_subtitle(&title, subtitle.as_deref(), None);
    if (&custom.title, &custom.subtitle) != (&default.title, &default.subtitle) {
        return true;
    }
    applied
        && meta
            .org_string
            .as_ref()
            .is_some_and(|org| *org != custom.title)
}

/// 写入候选自身的识别结果。
fn set_recognized(context: &mut DownloadContext, mut media: MediaInfo) {
    media.clear();
    let identity = media.identity();
    context.candidate_recognized = identity.is_some();
    context.match_source = identity.map_or_else(|| "unknown".to_owned(), |(source, _)| source);
    context.media_info_is_target = false;
    context.media = Some(media);
}

/// 单条订阅逐个复核候选时不变的条件。
struct Matcher<'a> {
    subscribe: &'a SubscriptionSnapshot,
    target: &'a SubscribeTarget,
    missing: &'a [i64],
    custom_words: Option<Vec<String>>,
    params: ExtraFilterParams,
    groups: Vec<String>,
    rules: RuleSet,
    options: &'a ParseOptions,
}

impl Matcher<'_> {
    /// 季与集是否符合订阅；不符合时返回需要单独说明的原因。
    fn episodes_match(&self, meta: &MetaInfo, title: &str) -> Result<(), Option<&'static str>> {
        let subscribe = self.subscribe;
        if meta.season_list().len() > 1 {
            tracing::debug!("{title} 有多季，不处理");
            return Err(None);
        }
        // 没有写季号的资源只可能是第一季
        if self.target.meta.begin_season != Some(meta.begin_season.unwrap_or(1)) {
            tracing::debug!("{title} 季不匹配");
            return Err(None);
        }
        let episodes = meta.episode_list();
        if !flag(subscribe.best_version) {
            let wanted = self.missing.is_empty()
                || episodes.is_empty()
                || episodes
                    .iter()
                    .any(|episode| self.missing.contains(episode));
            if wanted {
                return Ok(());
            }
            tracing::debug!("{title} 对应剧集 {episodes:?} 未包含缺失的剧集");
            return Err(Some("对应内容不在缺失范围内，已获取或无需补齐"));
        }
        if !is_full_season_best_version_resource(meta, subscribe) {
            tracing::debug!("{} 正在全集洗版，{title} 不是全集资源", subscribe.name);
            return Err(None);
        }
        if self.target.meta.media_type == MediaType::Tv && !covers_pending_episodes(meta, subscribe)
        {
            tracing::debug!("{} 正在洗版，{title} 不符合订阅集数范围", subscribe.name);
            return Err(None);
        }
        Ok(())
    }

    /// 按附加参数与规则组筛选并写入规则优先级；被排除时返回原因，被规则组排除的另带逐档结论。
    fn filter(
        &self,
        torrent: &mut TorrentInfo,
        media: &MediaInfo,
    ) -> SubscribeResult<Result<(), RuleRejection>> {
        if let Some(reason) = filter_torrent_reason(&torrent_snapshot(torrent, None), &self.params)
        {
            return Ok(Err(RuleRejection {
                reason,
                levels: Vec::new(),
            }));
        }
        let found = self
            .rules
            .filter_explained(
                &self.groups,
                std::slice::from_ref(torrent),
                Some(media),
                self.options,
            )
            .map_err(|error| SubscribeError::Config(format!("过滤规则执行失败：{error}")))?;
        if let Some(mut found) = found {
            let Some((_, order)) = found.matches.first() else {
                return Ok(Err(found.rejections.remove(&0).unwrap_or_default()));
            };
            torrent.set("pri_order", json!(order));
        }
        Ok(Ok(()))
    }

    /// 洗版资源的优先级是否达到升级条件，没达到时返回原因；分集洗版同时限定允许下载的集。
    fn upgrades(&self, context: &mut DownloadContext, title: &str) -> Result<(), &'static str> {
        let subscribe = self.subscribe;
        if !flag(subscribe.best_version) {
            return Ok(());
        }
        let torrent = context.torrent.as_ref();
        let priority = torrent
            .and_then(|torrent| torrent.get("pri_order")?.as_i64())
            .unwrap_or(0);
        if self.target.meta.media_type == MediaType::Tv {
            let accepted = prepare_best_version_tv_candidate(subscribe, context, priority);
            if !accepted {
                tracing::debug!(
                    "{} 正在洗版，{title} 优先级未达到当前模式的升级条件",
                    subscribe.name
                );
                return Err("优先级未达到当前模式的升级条件");
            }
            return Ok(());
        }
        let current = subscribe.current_priority.filter(|current| *current != 0);
        let accepted = current.is_none_or(|current| priority > current);
        if !accepted {
            tracing::debug!(
                "{} 正在洗版，{title} 优先级低于或等于已下载优先级",
                subscribe.name
            );
            return Err("优先级低于或等于已下载版本");
        }
        Ok(())
    }
}

impl SubscribeChain {
    /// 预识别没有媒体身份的候选，供本轮全部订阅共用（Python `_prepare_match_torrents`）。
    ///
    /// 每个候选最多尝试三次；单个候选识别出错只算这个候选失败，不影响其他候选。数据源没连上时不计次数。
    /// 同时返回识别结论或失败次数有变化的候选，由调用方写回缓存，次数才能跨轮累计。
    pub async fn identify_candidates(
        &self,
        groups: CandidateGroups,
        stopped: StopCheck<'_>,
    ) -> (CandidateGroups, Vec<DownloadContext>) {
        let mut processed = CandidateGroups::with_capacity(groups.len());
        let mut changed = Vec::new();
        for (domain, contexts) in groups {
            if stopped() {
                break;
            }
            let mut kept = Vec::with_capacity(contexts.len());
            for mut context in contexts {
                if stopped() {
                    break;
                }
                if self.identify_candidate(&mut context).await {
                    changed.push(context.clone());
                }
                kept.push(context);
            }
            processed.push((domain, kept));
        }
        (processed, changed)
    }

    /// 重新识别一个候选，返回结论或失败次数是否有变化。
    async fn identify_candidate(&self, context: &mut DownloadContext) -> bool {
        if media_identity(context).is_some() {
            return false;
        }
        let (Some(torrent), Some(meta)) = (&context.torrent, &mut context.meta) else {
            return false;
        };
        let title = torrent.title().unwrap_or_default();
        if context.media_recognize_fail_count >= RECOGNIZE_LIMIT {
            tracing::debug!("种子 {title} 已达到最大识别失败次数(3次)，跳过识别");
            return false;
        }
        let (found, offline) =
            mp_media::outage::watch(async { self.media.recognize_by_meta(meta, None, None).await })
                .await;
        let found = found.unwrap_or_else(|error| {
            tracing::warn!("种子 {title} 媒体识别出错：{}", redact(&error));
            None
        });
        if let Some(media) = found {
            set_recognized(context, media);
            context.media_recognize_fail_count = 0;
            tracing::debug!("种子 {title} 重新识别成功");
        } else if offline {
            tracing::debug!("种子 {title} 识别时数据源没有响应，不计失败次数");
            return false;
        } else {
            context.media_recognize_fail_count += 1;
            tracing::debug!(
                "种子 {title} 媒体识别失败，失败次数：{}/3",
                context.media_recognize_fail_count
            );
        }
        true
    }

    /// 按订阅指定的分类覆盖识别结果的二级分类（Python `apply_subscription_classification`）。
    ///
    /// 分类标识优先，已删除或停用时退回保存的路径；没有指定或都无效时保持自动分类。
    pub async fn apply_subscription_classification(
        &self,
        mut media: MediaInfo,
        subscribe: &SubscriptionSnapshot,
    ) -> MediaInfo {
        let value = |text: &Option<String>| text.clone().map(Value::from);
        let resolution = resolve_category_reference(
            self.service.active_policy().as_ref(),
            value(&subscribe.media_category_id).as_ref(),
            value(&subscribe.media_category).as_ref(),
            media
                .media_type()
                .map(|kind| Value::from(kind.as_str()))
                .as_ref(),
        );
        if resolution.category_id.is_none() && resolution.path.is_empty() {
            return media;
        }
        let library = resolution.path.join("/");
        let stored = media.classification();
        let mut result = stored
            .and_then(ClassificationResult::from_value)
            .unwrap_or_default();
        result.effective = Some(Selection {
            category_id: resolution.category_id,
            category_path: resolution.path,
            rule_id: None,
            source: Some("subscription".to_owned()),
        });
        media.set_classification(Some(result.to_value()), &library);
        self.media.finalize(media).await
    }

    /// 重新识别订阅目标并应用订阅分类；类型无效或识别不到时记日志并返回 `None`。
    ///
    /// `action` 是日志里的动作，如“检查资源”“搜索”。
    ///
    /// # Errors
    ///
    /// 识别链出错。
    pub async fn identify_target(
        &self,
        subscribe: &SubscriptionSnapshot,
        facts: &mut FreshFacts,
        action: &str,
    ) -> SubscribeResult<Option<SubscribeTarget>> {
        let Ok(mut meta) = build_subscribe_meta(subscribe, &self.media.parse_options()) else {
            tracing::error!(
                "订阅《{}》的媒体类型不受支持，暂时无法{action}",
                subscribe.name
            );
            return Ok(None);
        };
        let Some(media) = self.fresh_media(subscribe, &mut meta, facts).await? else {
            tracing::warn!(
                "未识别到媒体信息，标题：{}，媒体来源：{}，媒体 ID：{}",
                subscribe.name,
                shown(subscribe.media_source.as_deref()),
                shown(subscribe.media_id.as_deref())
            );
            return Ok(None);
        };
        let media = self
            .apply_subscription_classification(media, subscribe)
            .await;
        Ok(Some(SubscribeTarget { meta, media }))
    }

    async fn site_domains(&self, subscribe: &SubscriptionSnapshot) -> SubscribeResult<Vec<String>> {
        let ids: Vec<i64> = subscribe
            .sites
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
            .collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.service.pool().acquire().await?;
        mp_site::repository::get_domains_by_ids(&mut conn, &ids)
            .await
            .map_err(|error| SubscribeError::Config(error.to_string()))
    }

    /// 在共享候选中匹配一条订阅，提交下载并判断完成（Python `_execute_match`）。
    ///
    /// 调用方须已取得该订阅的执行准入，并在它的日志作用域内调用。
    ///
    /// # Errors
    ///
    /// 缺集未知（[`MissingError::is_unknown`]）时不提交下载、不判断完成；其他错误为识别、配置、下载结算或数据库失败。
    pub async fn match_subscription(
        &self,
        request: MatchRequest<'_>,
    ) -> Result<MatchOutcome, MissingError> {
        let MatchRequest {
            subscribe,
            index,
            facts,
            run,
            stopped,
        } = request;
        if stopped() {
            return Ok(MatchOutcome::Skipped);
        }
        tracing::debug!("开始匹配订阅，标题：{} ...", subscribe.name);
        let defaults = self.defaults().await?;
        let domains: BTreeSet<String> = self.site_domains(&subscribe).await?.into_iter().collect();
        let sites: BTreeSet<i64> = defaults
            .subscription_sites(&subscribe)
            .into_iter()
            .collect();
        let routed = index.route(&subscribe, &domains, &sites);
        if routed.is_empty() {
            tracing::debug!(
                "订阅 {} 本轮没有可能相关的资源，跳过资源匹配准备",
                subscribe.name
            );
            return Ok(MatchOutcome::Completed);
        }
        let Some(mut target) = self.identify_target(&subscribe, facts, "检查资源").await?
        else {
            return Ok(MatchOutcome::Completed);
        };
        if stopped() {
            return Ok(MatchOutcome::Skipped);
        }
        let key = subscribe_media_key(&subscribe);
        let checked = self
            .check_and_handle_existing_media(
                &subscribe,
                &target.meta,
                &target.media,
                key.as_deref(),
            )
            .await?;
        if checked.satisfied {
            return Ok(MatchOutcome::Completed);
        }
        let (subscribe, no_exists) = (checked.subscribe, checked.no_exists);
        // 匹配前聚合多来源别名；清理大字段时保留匹配所需的名称
        let mut media = self.media.supplement(target.media).await;
        let names = media.get("names").cloned().unwrap_or(json!([]));
        media.clear();
        media.set("names", names);
        target.media = media;

        let key = key.unwrap_or_default();
        let contexts = self
            .qualified(
                &subscribe,
                &target,
                (&no_exists, &key),
                &defaults,
                routed,
                run,
                stopped,
            )
            .await?;
        if stopped() {
            return Ok(MatchOutcome::Skipped);
        }
        let title = media_title_year(&target.media);
        if contexts.is_empty() {
            tracing::debug!("{title} 未匹配到符合条件的资源");
            self.finish_subscribe_or_not(CompletionCheck {
                subscribe: &subscribe,
                meta: &target.meta,
                media: &target.media,
                downloads: &[],
                lefts: Some(&no_exists),
                force: false,
            })
            .await?;
            return Ok(MatchOutcome::Completed);
        }
        tracing::debug!("{title} 匹配完成，共匹配到{}个资源", contexts.len());
        Box::pin(self.submit_matched(
            &subscribe,
            &target,
            no_exists,
            &key,
            contexts,
            &Observer { run, stopped },
        ))
        .await?;
        Ok(MatchOutcome::Completed)
    }

    /// 逐个复核候选，返回符合全部条件的资源。
    #[allow(clippy::too_many_arguments)]
    async fn qualified(
        &self,
        subscribe: &SubscriptionSnapshot,
        target: &SubscribeTarget,
        (no_exists, key): (&NoExists, &str),
        defaults: &SubscribeDefaults,
        routed: Vec<(&str, &DownloadContext)>,
        run: &ActivityRun,
        stopped: StopCheck<'_>,
    ) -> SubscribeResult<Vec<DownloadContext>> {
        let season = subscribe.season.unwrap_or(NO_SEASON);
        let missing = no_exists.get(key).and_then(|seasons| seasons.get(&season));
        let options = self.media.parse_options();
        let words = subscribe.custom_words.as_deref().unwrap_or_default();
        let matcher = Matcher {
            subscribe,
            target,
            missing: missing.map_or(&[], |info| &info.episodes),
            custom_words: (!words.is_empty())
                .then(|| words.split('\n').map(str::to_owned).collect()),
            params: defaults.filter_params(subscribe),
            groups: defaults.rule_groups(subscribe),
            rules: RuleSet::load(&self.config(), self.service.active_policy())
                .await
                .map_err(SubscribeError::Config)?,
            options: &options,
        };
        let mut accepted = Vec::new();
        for (_, context) in routed {
            if stopped() {
                break;
            }
            if let Some(context) = self.qualify(&matcher, context.clone(), run).await? {
                accepted.push(context);
            }
        }
        Ok(accepted)
    }

    /// 确定候选所属的媒体：识别词改变解析结果时重新识别，识别不到作品时按标题匹配目标，最后严格核对身份。
    async fn resolve_candidate(
        &self,
        matcher: &Matcher<'_>,
        context: &mut DownloadContext,
    ) -> SubscribeResult<bool> {
        let (Some(torrent), Some(meta)) = (&context.torrent, &context.meta) else {
            return Ok(false);
        };
        let target = &matcher.target.media;
        let mut recognized = media_identity(context).is_some();
        if let Some(words) = &matcher.custom_words
            && should_reparse(torrent, meta, words, matcher.options)
        {
            tracing::debug!(
                "{} 因订阅存在自定义识别词，重新识别元数据...",
                label(torrent)
            );
            let title = torrent.title().unwrap_or_default();
            let subtitle = torrent.description();
            let mut meta =
                parse_metainfo(&title, subtitle.as_deref(), Some(words), matcher.options);
            let group = matcher.subscribe.episode_group.as_deref();
            let found = self
                .media
                .recognize_by_meta(&mut meta, None, group)
                .await
                .map_err(SubscribeError::Recognize)?;
            context.meta = Some(meta);
            // 重新识别失败时不沿用按旧标题得出的结果
            recognized = false;
            if let Some(media) = found {
                set_recognized(context, media);
                recognized = context.candidate_recognized;
            }
        }
        let (Some(torrent), Some(meta)) = (&context.torrent, &context.meta) else {
            return Ok(false);
        };
        if recognized {
            let Some(media) = &context.media else {
                return Ok(false);
            };
            if !same_media(target, media, torrent) {
                return Ok(false);
            }
            if context.match_source == "unknown"
                && let Some((source, _)) = media.identity()
            {
                context.match_source = source;
            }
        } else {
            tracing::debug!("{} 重新识别失败，尝试通过标题匹配...", label(torrent));
            if !match_torrent(target, meta, torrent, None) || target.identity().is_none() {
                return Ok(false);
            }
            "title".clone_into(&mut context.match_source);
            context.media = Some(target.clone());
        }
        // 标题匹配使用的是订阅目标，不能标记为候选自身的识别结果
        let by_title = context.match_source == "title";
        context.candidate_recognized = !by_title;
        context.media_info_is_target = by_title;
        Ok(true)
    }

    /// 复核一个候选；符合全部条件时返回可提交的资源，并逐步记录结论。
    async fn qualify(
        &self,
        matcher: &Matcher<'_>,
        mut context: DownloadContext,
        run: &ActivityRun,
    ) -> SubscribeResult<Option<DownloadContext>> {
        if !self.resolve_candidate(matcher, &mut context).await? {
            return Ok(None);
        }
        let (Some(torrent), Some(meta), Some(media)) =
            (&mut context.torrent, &context.meta, &context.media)
        else {
            return Ok(None);
        };
        let title = torrent.title().unwrap_or_default();
        let resource = ActivityResource::from(&*torrent);
        let reject = |reason: &str| run.resource(&resource, "rejected", Some(reason));
        if media.media_type() == Some(MediaType::Tv)
            && let Err(reason) = matcher.episodes_match(meta, &title)
        {
            reject(reason.unwrap_or("季、集范围不符合订阅"));
            return Ok(None);
        }
        if let Err(rejection) = matcher.filter(torrent, media)? {
            tracing::debug!("{title} 不匹配过滤规则：{}", rejection.reason);
            run.rejected_by_rules(torrent, &rejection);
            return Ok(None);
        }
        if let Err(reason) = matcher.upgrades(&mut context, &title) {
            reject(reason);
            return Ok(None);
        }
        let Some(media) = context.media.take() else {
            return Ok(None);
        };
        let mut media = self
            .apply_subscription_classification(media, matcher.subscribe)
            .await;
        if let Some(group) = matcher
            .subscribe
            .episode_group
            .as_ref()
            .filter(|g| !g.is_empty())
        {
            media.set("episode_group", json!(group));
        }
        context.media = Some(media);
        tracing::debug!(
            "{} 匹配成功：{title}",
            media_title_year(&matcher.target.media)
        );
        run.resource(&resource, "qualified", None);
        Ok(Some(context))
    }

    /// 提交匹配到的资源，再按提交结果判断完成；订阅已删除或身份已改时不更新进度。
    async fn submit_matched(
        &self,
        subscribe: &SubscriptionSnapshot,
        target: &SubscribeTarget,
        no_exists: NoExists,
        key: &str,
        contexts: Vec<DownloadContext>,
        observer: &Observer<'_>,
    ) -> Result<(), MissingError> {
        let outcome = self
            .submit_candidates(CandidateRequest {
                subscribe,
                contexts,
                no_exists,
                media_key: key,
                allow_paused: false,
                eligible_targets: None,
                observer: Some(observer),
            })
            .await?;
        for download in &outcome.downloads {
            observer.report(download, "submitted", None);
        }
        tracing::info!(
            scope_only = true,
            "本轮新增下载 {} 个",
            outcome.downloads.len()
        );
        let Some(current) = self.current(subscribe.id).await? else {
            return Ok(());
        };
        if !same_target(&current, &outcome.subscribe) {
            tracing::info!("订阅 {} 的媒体身份已变化，本轮不更新进度", current.name);
            return Ok(());
        }
        self.finish_subscribe_or_not(CompletionCheck {
            subscribe: &outcome.subscribe,
            meta: &target.meta,
            media: &target.media,
            downloads: &outcome.downloads,
            lefts: Some(&outcome.no_exists),
            force: false,
        })
        .await?;
        Ok(())
    }
}
