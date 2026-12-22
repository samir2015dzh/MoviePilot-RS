//! 订阅候选的筛选：洗版范围、升级优先级与订阅分类（Python `_filter_search_contexts` 与
//! `_build_subscription_candidate_filter`）。

use std::collections::{BTreeSet, HashSet};

use mp_download::submission::DownloadContext;
use mp_download::submission::TorrentInfo;
use mp_filter::ExtraFilterParams;
use mp_meta::MediaType;
use mp_search::chain::SearchChain;
use mp_search::ports::StopFlag;
use mp_search::result::ResultRequest;
use mp_subscribe::chain::SubscribeChain;
use mp_subscribe::model::SubscriptionSnapshot;
use mp_subscribe::policy::covers_pending_episodes;
use mp_subscribe::priority::{
    get_downloaded_best_version_episodes, is_full_season_best_version_resource,
    prepare_best_version_tv_candidate,
};
use mp_subscribe::round::ActivityRun;

use crate::error::SearchOutcome;
use crate::execution::record;

pub(crate) fn is_set(flag: Option<i64>) -> bool {
    flag.is_some_and(|flag| flag != 0)
}

/// 分集洗版按资源覆盖的集选择规则组。
pub(crate) struct EpisodeRules {
    /// 首次下载用的规则组
    pub normal: Vec<String>,
    /// 升级用的规则组
    pub best: Vec<String>,
    /// 本轮的目标集；没有集号的资源按覆盖全部目标处理
    pub targets: BTreeSet<i64>,
}

/// 一条订阅的候选筛选。
pub(crate) struct CandidateRules<'a> {
    pub chain: &'a SubscribeChain,
    pub search: &'a SearchChain,
    pub subscribe: &'a SubscriptionSnapshot,
    pub run: &'a ActivityRun,
    pub stop: &'a StopFlag,
    /// 电视剧洗版的两组规则；其他订阅的规则组由搜索计划统一应用
    pub episodes: Option<EpisodeRules>,
}

fn title(context: &DownloadContext) -> String {
    let torrent = context.torrent.as_ref();
    torrent.and_then(TorrentInfo::title).unwrap_or_default()
}

impl CandidateRules<'_> {
    /// 应用洗版规则组与订阅筛选。
    pub(crate) async fn apply(
        &self,
        contexts: Vec<DownloadContext>,
    ) -> SearchOutcome<Vec<DownloadContext>> {
        let Some(rules) = &self.episodes else {
            return Ok(self.filter(contexts, true).await);
        };
        let downloaded: HashSet<i64> =
            get_downloaded_best_version_episodes(self.subscribe, self.subscribe.total_episode)
                .into_iter()
                .collect();
        let whole_season = is_set(self.subscribe.best_version_full);
        let upgrade = |context: &DownloadContext| {
            let own = context.meta.as_ref().map(mp_meta::MetaInfo::episode_list);
            let own: BTreeSet<i64> = own.unwrap_or_default().into_iter().collect();
            let episodes = if own.is_empty() { &rules.targets } else { &own };
            whole_season
                || (!episodes.is_empty() && episodes.iter().all(|e| downloaded.contains(e)))
        };
        let (upgrades, initial): (Vec<_>, Vec<_>) = contexts.into_iter().partition(upgrade);
        let mut kept = Vec::new();
        for (candidates, groups, best_version) in [
            (initial, &rules.normal, false),
            (upgrades, &rules.best, true),
        ] {
            let Some(media) = candidates.iter().find_map(|context| context.media.clone()) else {
                continue;
            };
            let request = ResultRequest {
                media: &media,
                keyword: None,
                rule_groups: Some(groups),
                season_episodes: None,
                custom_words: &[],
                filter_params: &ExtraFilterParams::default(),
                candidate_filter: None,
            };
            let candidates = self
                .search
                .filter_identified_contexts(candidates, request)
                .await?;
            kept.extend(self.filter(candidates, best_version).await);
        }
        Ok(kept)
    }

    /// 去掉不满足订阅范围或洗版优先级的候选，并应用订阅分类。
    async fn filter(
        &self,
        contexts: Vec<DownloadContext>,
        best_version: bool,
    ) -> Vec<DownloadContext> {
        let mut matched = Vec::new();
        for mut context in contexts {
            // 先按未通过记录，通过后改写结论
            let reason = "不符合洗版范围或升级优先级";
            record(self.run, &context, "rejected", Some(reason));
            if self.stop.is_stopped() {
                break;
            }
            if context.match_status.as_deref() == Some("candidate")
                || (best_version && !self.improves(&mut context))
            {
                continue;
            }
            let Some(media) = context.media.take() else {
                continue;
            };
            let mut media = self
                .chain
                .apply_subscription_classification(media, self.subscribe)
                .await;
            let group = self.subscribe.episode_group.as_deref();
            if let Some(group) = group.filter(|group| !group.is_empty()) {
                media.set("episode_group", group.into());
            }
            context.media = Some(media);
            record(self.run, &context, "qualified", None);
            matched.push(context);
        }
        matched
    }

    /// 洗版订阅的候选是否在范围内且优于已下载的版本。
    fn improves(&self, context: &mut DownloadContext) -> bool {
        let subscribe = self.subscribe;
        if !is_set(subscribe.best_version) {
            return true;
        }
        let (Some(media), Some(meta)) = (&context.media, &context.meta) else {
            return false;
        };
        let name = &subscribe.name;
        let torrent = context.torrent.as_ref();
        let priority = torrent
            .and_then(|torrent| torrent.get("pri_order")?.as_i64())
            .unwrap_or(0);
        if media.media_type() == Some(MediaType::Tv) {
            if !is_full_season_best_version_resource(meta, subscribe) {
                tracing::debug!("{name} 正在全集洗版，{} 不是全集资源", title(context));
                return false;
            }
            if !covers_pending_episodes(meta, subscribe) {
                tracing::debug!("{name} 正在洗版，{} 不符合订阅集数范围", title(context));
                return false;
            }
            if !prepare_best_version_tv_candidate(subscribe, context, priority) {
                tracing::debug!(
                    "{name} 正在洗版，{} 优先级未达到当前模式的升级条件",
                    title(context)
                );
                return false;
            }
            return true;
        }
        let current = subscribe.current_priority.filter(|current| *current != 0);
        let better = current.is_none_or(|current| priority > current);
        if !better {
            tracing::debug!(
                "{name} 正在洗版，{} 优先级低于或等于已下载优先级",
                title(context)
            );
        }
        better
    }
}
