//! 订阅候选的身份索引与保守路由（Python `app/application/subscription/candidates.py` 与 `match.py` 的
//! `_recognition_candidates`）。
//!
//! 路由只按已知事实排除明显无关的候选，减少逐条复核的数量；通过路由不代表可以下载，身份与类型由
//! [`crate::matching`] 严格核对。

use std::collections::{BTreeSet, HashMap};

use mp_download::submission::{DownloadContext, TorrentInfo};
use mp_meta::{MediaType, MetaInfo};
use mp_recognize::identity::{resolve_explicit, resolve_meta};

use crate::model::SubscriptionSnapshot;

/// 按站点域名分组的候选，保持站点与资源顺序。
pub type CandidateGroups = Vec<(String, Vec<DownloadContext>)>;

type Identity = (String, String);

/// 已知的媒体类型；`未知` 与空按没有类型处理。
fn known_type(kind: Option<&str>) -> Option<&str> {
    kind.filter(|kind| *kind != MediaType::Unknown.as_str())
}

fn meta_type(meta: Option<&MetaInfo>) -> Option<&'static str> {
    let kind = meta?.media_type;
    (kind != MediaType::Unknown).then(|| kind.as_str())
}

fn media_type(context: &DownloadContext) -> Option<&'static str> {
    let kind = context.media.as_ref()?.media_type()?;
    (kind != MediaType::Unknown).then(|| kind.as_str())
}

/// 标题明确写出的季；没有写季号时为空。
fn meta_seasons(meta: Option<&MetaInfo>) -> BTreeSet<i64> {
    let Some(meta) = meta else {
        return BTreeSet::new();
    };
    match (meta.begin_season, meta.end_season) {
        (Some(begin), Some(end)) => (begin.min(end)..=begin.max(end)).collect(),
        (Some(season), None) | (None, Some(season)) => BTreeSet::from([season]),
        (None, None) => BTreeSet::new(),
    }
}

/// 类型已知且与订阅冲突时排除。`include_recognized` 为假时不看识别结果的类型，留给最终复核。
fn type_matches(
    context: &DownloadContext,
    subscribe: &SubscriptionSnapshot,
    include_recognized: bool,
) -> bool {
    let Some(target) = known_type(subscribe.media_type.as_deref()).filter(|kind| !kind.is_empty())
    else {
        return true;
    };
    let recognized = include_recognized.then(|| media_type(context)).flatten();
    [recognized, meta_type(context.meta.as_ref())]
        .into_iter()
        .flatten()
        .all(|kind| kind == target)
}

/// 只有资源的季信息明确不含目标季时才排除。
fn season_matches(context: &DownloadContext, subscribe: &SubscriptionSnapshot) -> bool {
    let Some(target) = subscribe.season else {
        return true;
    };
    let seasons = meta_seasons(context.meta.as_ref());
    if !seasons.is_empty() {
        return seasons.contains(&target);
    }
    let season = context
        .media
        .as_ref()
        .and_then(mp_download::submission::context::media_season);
    season.is_none_or(|season| season == target)
}

/// 候选自身识别出的媒体身份。
pub(crate) fn media_identity(context: &DownloadContext) -> Option<Identity> {
    context.media.as_ref()?.identity()
}

/// 一次构建、保持原顺序的候选身份索引（Python `CandidateIndex`）。
#[derive(Debug, Default)]
pub struct CandidateIndex {
    groups: usize,
    ordered: Vec<(String, DownloadContext)>,
    by_identity: HashMap<Identity, BTreeSet<usize>>,
    unknown: BTreeSet<usize>,
    reconcilable: BTreeSet<usize>,
}

impl CandidateIndex {
    /// 记录候选顺序、明确身份与必须保守处理的候选。
    #[must_use]
    pub fn new(groups: CandidateGroups) -> Self {
        let mut index = Self {
            groups: groups.len(),
            ..Self::default()
        };
        for (domain, contexts) in groups {
            for context in contexts {
                let position = index.ordered.len();
                let media = media_identity(&context);
                let meta = resolve_meta(context.meta.as_ref());
                if media.is_none() {
                    // 主识别失败时仍可按标题匹配，不能因标题里的标识提前排除
                    index.unknown.insert(position);
                } else if meta.is_none() {
                    // 标题没有写明标识时，识别结果可能有误，交给最终复核
                    index.reconcilable.insert(position);
                }
                for identity in [media, meta].into_iter().flatten() {
                    index
                        .by_identity
                        .entry(identity)
                        .or_default()
                        .insert(position);
                }
                index.ordered.push((domain.clone(), context));
            }
        }
        index
    }

    /// 站点数（包括没有候选的站点）。
    #[must_use]
    pub const fn sites(&self) -> usize {
        self.groups
    }

    /// 候选数。
    #[must_use]
    pub const fn len(&self) -> usize {
        self.ordered.len()
    }

    /// 是否没有候选。
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.ordered.is_empty()
    }

    /// 可能属于订阅的候选，按原顺序；`domains` 与 `site_ids` 为空时不限制站点（Python `route_for_match`）。
    ///
    /// 订阅设有识别词时返回范围内的全部候选：识别词可能改变类型、季号与身份。
    #[must_use]
    pub fn route(
        &self,
        subscribe: &SubscriptionSnapshot,
        domains: &BTreeSet<String>,
        site_ids: &BTreeSet<i64>,
    ) -> Vec<(&str, &DownloadContext)> {
        let has_words = subscribe
            .custom_words
            .as_ref()
            .is_some_and(|words| !words.is_empty());
        let positions: BTreeSet<usize> = if has_words {
            (0..self.ordered.len()).collect()
        } else {
            let target = resolve_explicit(
                subscribe.media_source.as_deref(),
                subscribe.media_id.as_deref(),
            );
            let known = target.and_then(|target| self.by_identity.get(&target));
            let conservative = self.unknown.union(&self.reconcilable);
            conservative
                .chain(known.into_iter().flatten())
                .copied()
                .collect()
        };
        let accept = |position: &usize| {
            let (domain, context) = &self.ordered[*position];
            let site = context.torrent.as_ref().and_then(TorrentInfo::site);
            (domains.is_empty() || domains.contains(domain))
                && (site_ids.is_empty() || site.is_some_and(|site| site_ids.contains(&site)))
                && (has_words
                    || (type_matches(context, subscribe, !self.reconcilable.contains(position))
                        && season_matches(context, subscribe)))
        };
        positions
            .into_iter()
            .filter(accept)
            .map(|position| {
                let (domain, context) = &self.ordered[position];
                (domain.as_str(), context)
            })
            .collect()
    }
}

/// 预识别前按订阅的类型与季号裁剪身份未知的候选，减少外部查询（Python `_recognition_candidates`）。
///
/// 任一订阅设有识别词时不裁剪；类型未知、没有写季号或已有身份的候选总是保留。站点即使没有剩下候选也保留。
#[must_use]
pub fn recognition_candidates(
    mut groups: CandidateGroups,
    subscribes: &[SubscriptionSnapshot],
) -> CandidateGroups {
    if subscribes.is_empty() {
        return CandidateGroups::new();
    }
    let has_words =
        |s: &SubscriptionSnapshot| s.custom_words.as_ref().is_some_and(|w| !w.is_empty());
    if subscribes.iter().any(has_words) {
        return groups;
    }
    let scopes: BTreeSet<(Option<&str>, Option<i64>)> = subscribes
        .iter()
        .map(|s| {
            let kind = known_type(s.media_type.as_deref()).filter(|kind| !kind.is_empty());
            (kind, s.season)
        })
        .collect();
    for (_, contexts) in &mut groups {
        contexts.retain(|context| {
            if context.meta.is_none() || media_identity(context).is_some() {
                return true;
            }
            let kind = meta_type(context.meta.as_ref());
            let seasons = meta_seasons(context.meta.as_ref());
            scopes.iter().any(|(target, season)| {
                kind.zip(*target)
                    .is_none_or(|(kind, target)| kind == target)
                    && (seasons.is_empty() || season.is_none_or(|season| seasons.contains(&season)))
            })
        });
    }
    groups
}
