//! 订阅当前目标还缺哪些集（Python `app/chain/subscribe/refresh.py` 的 `resolve_subscribe_missing`、
//! `__resolve_total_episode_decrease` 与 `completion.py` 的 `__get_downloaded`、`__get_subscribe_no_exits`）。
//!
//! 只组合媒体库缺集、订阅范围、下载记录与洗版优先级，不写库、不发事件。刷新总集数、完成判断
//! （[`crate::completion`]）与搜索下载（#81、#82）共用同一口径；完成判断用
//! [`SubscribeChain::resolve_confirmed_missing`]，把未知与没有缺集分开。
//!
//! 与 Python 的差异：缺集列表按升序（Python 取自集合，顺序由散列决定）。

use std::collections::{BTreeMap, BTreeSet};

use mp_download::batch::{NoExists, NotExistMediaInfo};
use mp_download::existence::{ExistenceError, NoExistsOptions, get_no_exists_info};
use mp_media::text::truthy;
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_recognize::identity::resolve_explicit;
use serde_json::Value;

use crate::chain::{SubscribeChain, season_episode_count, shown};
use crate::error::SubscribeError;
use crate::meta::{build_subscribe_meta, resolve_subscribe_media_type};
use crate::model::SubscriptionSnapshot;
use crate::priority::{
    MOVIE, TV, get_best_version_completed_episodes, get_downloaded_best_version_episodes,
    get_pending_best_version_episodes, is_best_version_complete, is_full_best_version_enabled,
    subscribe_media_key, subscribe_media_keys,
};
use crate::round::RoundError;

/// 没有季号的旧电视剧订阅在缺集字典里的键（Python 以 `None` 为键）；条目自身的 `season` 仍为 `None`。
pub const NO_SEASON: i64 = -1;

/// 缺集计算失败。
#[derive(Debug, thiserror::Error)]
pub enum MissingError {
    /// 媒体库查询失败；调用方应跳过本轮，不把未知当作缺集。
    #[error(transparent)]
    Existence(#[from] ExistenceError),
    /// 订阅类型无效。
    #[error(transparent)]
    Subscribe(#[from] SubscribeError),
    /// 没有接入媒体库存在性来源。
    #[error("没有接入媒体库存在性查询")]
    Unavailable,
}

impl MissingError {
    /// 缺集未知（媒体库查询失败、识别失败或结果与订阅对不上），本轮应跳过；其余是真正的错误。
    #[must_use]
    pub const fn is_unknown(&self) -> bool {
        matches!(self, Self::Existence(_) | Self::Unavailable)
    }
}

impl RoundError for MissingError {}

fn unknown(reason: &str) -> MissingError {
    MissingError::Existence(ExistenceError::Unknown(reason.to_owned()))
}

fn non_zero(value: Option<i64>) -> Option<i64> {
    value.filter(|value| *value != 0)
}

/// 缺集计算的口径。
#[derive(Debug, Clone, Copy)]
struct MissingRule {
    accept_downloaded: bool,
    strict: bool,
}

/// 订阅限定的目标范围。
#[derive(Debug, Clone, Copy, Default)]
pub struct MissingScope<'a> {
    /// 日志里的订阅名称。
    pub name: &'a str,
    /// 媒体键。
    pub media_key: &'a str,
    /// 目标季。
    pub season: Option<i64>,
    /// 订阅设定的总集数。
    pub total_episode: Option<i64>,
    /// 订阅设定的开始集数。
    pub start_episode: Option<i64>,
    /// 已下载的集。
    pub downloaded: &'a [i64],
}

/// 用订阅限定的开始集与总集数裁剪缺集，再去掉已下载的集；返回（目标是否已满足，缺集字典）
/// （Python `__get_subscribe_no_exits`）。
#[must_use]
pub fn restrict_missing(mut no_exists: NoExists, scope: MissingScope<'_>) -> (bool, NoExists) {
    let MissingScope {
        name,
        media_key,
        season,
        total_episode,
        start_episode,
        downloaded,
    } = scope;
    let Some(seasons) = no_exists.get_mut(media_key).filter(|s| !s.is_empty()) else {
        return (false, no_exists);
    };
    let key = season.unwrap_or(NO_SEASON);
    let scoped = non_zero(total_episode).is_some() || non_zero(start_episode).is_some();
    if scoped && let Some(info) = seasons.get_mut(&key) {
        tracing::info!(
            "订阅 {name} 设定的开始集数：{}、总集数：{}",
            shown(start_episode),
            shown(total_episode)
        );
        let start = non_zero(start_episode).or(info.start_episode);
        let total = non_zero(total_episode).or(info.total_episode);
        if info.episodes.is_empty() {
            // 空列表表示整季缺失；开始集裁掉季初范围时要转成显式集号
            let original = info.start_episode.unwrap_or(1);
            if let (Some(start), Some(total)) = (non_zero(start), non_zero(total))
                && start > original
            {
                info.episodes = (start..=total).collect();
                if info.episodes.is_empty() {
                    return (true, NoExists::new());
                }
            }
        } else {
            let first = start.unwrap_or(1);
            let last = total.unwrap_or(first - 1);
            let first = first.max(non_zero(info.start_episode).unwrap_or(first));
            info.episodes = info
                .episodes
                .iter()
                .copied()
                .filter(|episode| (first..=last).contains(episode))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if info.episodes.is_empty() {
                return (true, NoExists::new());
            }
        }
        info.season = season;
        info.start_episode = start;
        info.total_episode = total;
    }
    if !downloaded.is_empty() {
        tracing::info!("订阅 {name} 已下载集数：{downloaded:?}");
        let mut info = seasons.get(&key).cloned().unwrap_or(NotExistMediaInfo {
            season,
            episodes: Vec::new(),
            total_episode,
            start_episode: Some(non_zero(start_episode).unwrap_or(1)),
            require_complete_coverage: false,
        });
        info.season = season;
        let done: BTreeSet<i64> = downloaded.iter().copied().collect();
        // 整季缺失时展开为开始集到总集数
        let missing: BTreeSet<i64> = info.needed_episodes().into_iter().collect();
        info.episodes = missing.difference(&done).copied().collect();
        if info.episodes.is_empty() {
            return (true, NoExists::new());
        }
        seasons.insert(key, info);
    }
    tracing::info!("订阅 {name} 缺失剧集数更新为：{no_exists:?}");
    (false, no_exists)
}

/// `note` 中的集号；数字以外的元素不会匹配任何集。
fn note_episodes(note: Option<&Value>) -> Vec<i64> {
    let items = note.and_then(Value::as_array);
    items
        .into_iter()
        .flatten()
        .filter_map(|item| match item {
            Value::Bool(flag) => Some(i64::from(*flag)),
            Value::Number(number) => number.as_i64().or_else(|| {
                #[allow(clippy::cast_possible_truncation)]
                number
                    .as_f64()
                    .filter(|value| value.fract() == 0.0)
                    .map(|value| value as i64)
            }),
            _ => None,
        })
        .collect()
}

/// 计算缺集前的有效总集数：媒体信息里的集数更大时取较大者；手动总集数与电影沿用订阅设定，负数按未设置处理
/// （Python `__resolve_effective_total_episode`）。
#[must_use]
pub fn effective_total_episode(subscribe: &SubscriptionSnapshot, media: &MediaInfo) -> i64 {
    let current = subscribe.total_episode.unwrap_or(0).max(0);
    if subscribe.media_type.as_deref() != Some(TV)
        || non_zero(subscribe.manual_total_episode).is_some()
        || subscribe.season.is_none()
    {
        return current;
    }
    current.max(season_episode_count(media, subscribe.season))
}

/// 洗版电视剧仍需要的集；目标已满足时为 `None`，全集洗版以空列表表示整季。
fn best_version_episodes(
    subscribe: &SubscriptionSnapshot,
    total: i64,
    accept_downloaded: bool,
) -> Option<Vec<i64>> {
    if is_full_best_version_enabled(subscribe) {
        return Some(Vec::new());
    }
    let pending = if accept_downloaded {
        let done: BTreeSet<i64> = get_downloaded_best_version_episodes(subscribe, Some(total))
            .into_iter()
            .collect();
        let start = non_zero(subscribe.start_episode).unwrap_or(1);
        (start..=total)
            .filter(|episode| !done.contains(episode))
            .collect()
    } else {
        get_pending_best_version_episodes(subscribe, None, Some(total))
    };
    (!pending.is_empty()).then_some(pending)
}

/// 从缺集结果中取出与旧目标范围一致的缺集，算出范围内已确认存在的最高集号；范围对不上时为 `None`。
fn confirmed_floor(
    subscribe: &SubscriptionSnapshot,
    no_exists: &NoExists,
    media_key: &str,
    season: i64,
    old_total: i64,
) -> Option<i64> {
    let start = non_zero(subscribe.start_episode).unwrap_or(1);
    let seasons = std::iter::once(media_key.to_owned())
        .chain(subscribe_media_keys(subscribe))
        .find_map(|key| no_exists.get(&key))?;
    let info = seasons.get(&season)?;
    let scope_matches = info.season == Some(season)
        && info.start_episode == Some(start)
        && info.total_episode == Some(old_total);
    let range = start..=old_total;
    if !scope_matches
        || info.episodes.is_empty()
        || info.episodes.iter().any(|episode| !range.contains(episode))
    {
        return None;
    }
    let missing: BTreeSet<i64> = info.episodes.iter().copied().collect();
    Some(
        range
            .rev()
            .find(|episode| !missing.contains(episode))
            .unwrap_or(0),
    )
}

impl SubscribeChain {
    /// 按主程序口径查询订阅当前目标是否仍有缺失；返回（目标是否已满足，缺集字典）。
    ///
    /// 电视剧的类型和目标季以订阅为准，不受候选元数据影响。`accept_downloaded` 只用于分集洗版：下载过任意版本的
    /// 集视为已满足，否则要到最高优先级才算。
    ///
    /// # Errors
    ///
    /// 非洗版电视剧的媒体库查询失败（未知不能当作缺集）、订阅类型无效，或没有接入存在性来源。
    pub async fn resolve_subscribe_missing(
        &self,
        subscribe: &SubscriptionSnapshot,
        meta: &MetaInfo,
        media: &MediaInfo,
        media_key: Option<&str>,
        accept_downloaded: bool,
    ) -> Result<(bool, NoExists), MissingError> {
        let rule = MissingRule {
            accept_downloaded,
            strict: false,
        };
        self.resolve_missing(subscribe, meta, media, media_key, rule)
            .await
    }

    /// 完成判断用的缺集：与 [`Self::resolve_subscribe_missing`] 相同，但识别失败、媒体信息没有目标季、媒体类型或
    /// 标识与订阅不一致时返回“未知”错误（[`MissingError::is_unknown`]），不当作“没有缺集”。
    ///
    /// # Errors
    ///
    /// 同 [`Self::resolve_subscribe_missing`]，以及上述未知情形。
    pub async fn resolve_confirmed_missing(
        &self,
        subscribe: &SubscriptionSnapshot,
        meta: &MetaInfo,
        media: &MediaInfo,
        media_key: Option<&str>,
    ) -> Result<(bool, NoExists), MissingError> {
        let rule = MissingRule {
            accept_downloaded: false,
            strict: true,
        };
        self.resolve_missing(subscribe, meta, media, media_key, rule)
            .await
    }

    async fn resolve_missing(
        &self,
        subscribe: &SubscriptionSnapshot,
        meta: &MetaInfo,
        media: &MediaInfo,
        media_key: Option<&str>,
        rule: MissingRule,
    ) -> Result<(bool, NoExists), MissingError> {
        let options = self.media.parse_options();
        let meta = scope_meta(subscribe, meta, &options)?;
        let own_key = subscribe_media_key(subscribe);
        let media_key = media_key
            .filter(|key| !key.is_empty())
            .or(own_key.as_deref())
            .unwrap_or_default();
        let is_tv = meta.media_type == MediaType::Tv;
        // 开始集还没到（如资料里只有 12 集、从第 13 集订起）：范围是空的，但等的就是开始那一集，不能当作已经下完。
        let total = match effective_total_episode(subscribe, media) {
            0 => 0,
            total if is_tv => total.max(subscribe.start_episode.unwrap_or(0)),
            total => total,
        };

        let mut satisfied = false;
        let mut no_exists = NoExists::new();
        if non_zero(subscribe.best_version).is_none() {
            // 候选资源的元数据常常识别不出电影，类型以订阅为准
            let kind = resolve_subscribe_media_type(subscribe.media_type.as_deref());
            if rule.strict && (kind.is_none() || media.media_type() != kind) {
                return Err(unknown("媒体类型与订阅不一致"));
            }
            // 按其他作品查出的结果不能说明本订阅已齐
            if rule.strict && !is_own_media(subscribe, media) {
                return Err(unknown("媒体标识与订阅不一致"));
            }
            let source = self.existence.as_deref().ok_or(MissingError::Unavailable)?;
            let mut totals = BTreeMap::new();
            if let Some(season) = subscribe.season.filter(|_| total != 0) {
                totals.insert(season, total);
            }
            let options = NoExistsOptions {
                totals,
                totals_are_episode_numbers: non_zero(subscribe.manual_total_episode).is_some(),
                // 只有电视剧能区分查询失败与未找到；电影查询失败仍按未找到处理
                raise_on_query_failure: media.media_type() == Some(MediaType::Tv),
                strict: rule.strict,
            };
            (satisfied, no_exists) =
                get_no_exists_info(source, &meta, media, NoExists::new(), &options).await?;
            let listed = no_exists.get(media_key).is_some_and(|s| !s.is_empty());
            if rule.strict && is_tv && !satisfied && !listed {
                return Err(unknown("缺集结果与订阅的媒体标识不一致"));
            }
        } else if is_tv {
            let Some(episodes) = best_version_episodes(subscribe, total, rule.accept_downloaded)
            else {
                return Ok((true, NoExists::new()));
            };
            let info = NotExistMediaInfo {
                season: subscribe.season,
                episodes,
                total_episode: Some(total),
                start_episode: Some(non_zero(subscribe.start_episode).unwrap_or(1)),
                require_complete_coverage: is_full_best_version_enabled(subscribe),
            };
            no_exists
                .entry(media_key.to_owned())
                .or_default()
                .insert(subscribe.season.unwrap_or(NO_SEASON), info);
        } else if is_best_version_complete(subscribe, None) {
            return Ok((true, NoExists::new()));
        }
        if satisfied {
            return Ok((true, no_exists));
        }
        if is_tv {
            let downloaded = if is_full_best_version_enabled(subscribe) {
                Vec::new()
            } else {
                downloaded_episodes(subscribe)
            };
            let name = format!("{} {}", subscribe.name, meta.season());
            return Ok(restrict_missing(
                no_exists,
                MissingScope {
                    name: &name,
                    media_key,
                    // 识别元数据没有季号时回落到订阅目标季
                    season: meta.begin_season.or(subscribe.season),
                    total_episode: Some(total),
                    start_episode: subscribe.start_episode,
                    downloaded: &downloaded,
                },
            ));
        }
        let downloaded = meta.media_type == MediaType::Movie && has_download_record(subscribe);
        Ok((downloaded, no_exists))
    }

    /// 总集数回落时以旧目标范围内已确认存在的最高集号为下限（Python `__resolve_total_episode_decrease`）。
    ///
    /// 媒体库查询失败、范围对不上或全集洗版时直接采用新的总集数。
    pub async fn resolve_total_episode_decrease(
        &self,
        subscribe: &SubscriptionSnapshot,
        candidate: i64,
        meta: &MetaInfo,
        media: &MediaInfo,
        media_key: Option<&str>,
    ) -> i64 {
        let old_total = subscribe.total_episode.unwrap_or(0);
        if candidate >= old_total
            || old_total == 0
            || subscribe.media_type.as_deref() != Some(TV)
            || is_full_best_version_enabled(subscribe)
        {
            return candidate;
        }
        let own_key = subscribe_media_key(subscribe);
        let media_key = media_key
            .filter(|key| !key.is_empty())
            .or(own_key.as_deref());
        let (Some(media_key), Some(season)) = (media_key, subscribe.season) else {
            return candidate;
        };
        let accept_downloaded = non_zero(subscribe.best_version).is_some();
        let resolved = self
            .resolve_subscribe_missing(subscribe, meta, media, Some(media_key), accept_downloaded)
            .await;
        match resolved {
            Ok((true, _)) => old_total,
            Ok((false, no_exists)) => {
                confirmed_floor(subscribe, &no_exists, media_key, season, old_total)
                    .map_or(candidate, |floor| candidate.max(floor))
            }
            Err(error) => {
                tracing::warn!(
                    "订阅 {} 已存在分集事实查询失败，按元数据总集数继续：{error}",
                    subscribe.name
                );
                candidate
            }
        }
    }
}

/// 媒体是否就是订阅的作品；订阅没有标识时无从比较，视为一致。
fn is_own_media(subscribe: &SubscriptionSnapshot, media: &MediaInfo) -> bool {
    let own = resolve_explicit(
        subscribe.media_source.as_deref(),
        subscribe.media_id.as_deref(),
    );
    own.is_none() || own == media.identity()
}

/// 电视剧订阅用自身的类型与季号构造元数据，其余沿用传入的元数据。
fn scope_meta(
    subscribe: &SubscriptionSnapshot,
    meta: &MetaInfo,
    options: &ParseOptions,
) -> Result<MetaInfo, SubscribeError> {
    if subscribe.media_type.as_deref() == Some(TV) {
        build_subscribe_meta(subscribe, options)
    } else {
        Ok(meta.clone())
    }
}

/// 已下载过、不再需要的集（Python `__get_downloaded` 的电视剧分支）：洗版订阅只算达到最高优先级的集。
fn downloaded_episodes(subscribe: &SubscriptionSnapshot) -> Vec<i64> {
    if subscribe.media_type.as_deref() != Some(TV) {
        return Vec::new();
    }
    if non_zero(subscribe.best_version).is_some() {
        get_best_version_completed_episodes(subscribe)
    } else {
        note_episodes(subscribe.note.as_ref())
    }
}

/// 非洗版的电影订阅是否已有下载记录。
fn has_download_record(subscribe: &SubscriptionSnapshot) -> bool {
    non_zero(subscribe.best_version).is_none()
        && subscribe.media_type.as_deref() == Some(MOVIE)
        && truthy(subscribe.note.as_ref())
}
