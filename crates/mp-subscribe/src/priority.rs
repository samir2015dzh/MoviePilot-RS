//! 订阅洗版优先级与缺失集计算的领域规则（Python `app/application/subscription/priority.py`）。
//!
//! 订阅按集事实（`note`、`episode_priority`）、洗版准入基线（`current_priority`）和目标范围推导的唯一
//! 算法来源。所有函数都是纯计算：不读配置、不做 I/O，只操作传入的快照、下载上下文与元数据。

use std::collections::BTreeSet;

use indexmap::IndexMap;
use jiff::Timestamp;
use mp_download::batch::{NoExists, NotExistMediaInfo};
use mp_download::records::build_media_key;
use mp_download::submission::DownloadContext;
use mp_media::text::{parse_py_int, truthy};
use mp_meta::MetaInfo;
use mp_recognize::identity::{is_ascii_digits, resolve_explicit};
use mp_runtime::clock::format_local;
use serde_json::{Map, Value, json};

use crate::model::SubscriptionSnapshot;

/// 电影类型的存储值。
pub const MOVIE: &str = "电影";
/// 电视剧类型的存储值。
pub const TV: &str = "电视剧";

/// 按集优先级：规范集号文本到优先级，保持 Python `dict` 的插入顺序。
pub type EpisodePriority = IndexMap<String, i64>;

/// Python `int(value)`；抛出 `TypeError`、`ValueError` 时为 `None`。
fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => number.as_i64().or_else(|| {
            #[allow(clippy::cast_possible_truncation)]
            number.as_f64().map(|f| f.trunc() as i64)
        }),
        Value::String(text) => parse_py_int(text),
        _ => None,
    }
}

fn is_tv(subscribe: &SubscriptionSnapshot) -> bool {
    subscribe.media_type.as_deref() == Some(TV)
}

fn flag(value: Option<i64>) -> bool {
    value.unwrap_or(0) != 0
}

/// Python `value or default`。
fn or(value: Option<i64>, default: i64) -> i64 {
    value.filter(|v| *v != 0).unwrap_or(default)
}

/// 遍历 `note or []`：列表按元素；旧文本按字符、对象按键（Python 迭代语义）。
fn note_episodes(note: Option<&Value>) -> Vec<i64> {
    match note {
        Some(Value::Array(items)) => items.iter().filter_map(py_int).collect(),
        Some(Value::String(text)) => text
            .chars()
            .filter_map(|c| parse_py_int(&c.to_string()))
            .collect(),
        Some(Value::Object(map)) => map.keys().filter_map(|k| parse_py_int(k)).collect(),
        _ => Vec::new(),
    }
}

/// 归一化按集洗版优先级状态：非对象为空，无法转换为整数的条目跳过。
#[must_use]
pub fn normalize_episode_priority(episode_priority: Option<&Value>) -> EpisodePriority {
    let Some(Value::Object(map)) = episode_priority else {
        return EpisodePriority::new();
    };
    map.iter()
        .filter_map(|(episode, priority)| {
            Some((parse_py_int(episode)?.to_string(), py_int(priority)?))
        })
        .collect()
}

/// `{int(e) for e in note or [] if str(e).isdigit()}`：`note` 中非负整数与数字文本。
pub(crate) fn recorded_episodes(note: Option<&Value>) -> BTreeSet<i64> {
    let text = |text: &str| is_ascii_digits(text).then(|| text.parse().ok()).flatten();
    match note {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::Number(number) => number.as_i64().filter(|episode| *episode >= 0),
                Value::String(value) => text(value),
                _ => None,
            })
            .collect(),
        Some(Value::String(value)) => value
            .chars()
            .filter_map(|c| c.to_digit(10).map(i64::from))
            .collect(),
        Some(Value::Object(map)) => map.keys().filter_map(|key| text(key)).collect(),
        _ => BTreeSet::new(),
    }
}

pub(crate) fn priority_value(priority: &EpisodePriority) -> Value {
    Value::Object(
        priority
            .iter()
            .map(|(k, v)| (k.clone(), Value::from(*v)))
            .collect(),
    )
}

/// 是否启用了电视剧全集洗版。
#[must_use]
pub fn is_full_best_version_enabled(subscribe: &SubscriptionSnapshot) -> bool {
    flag(subscribe.best_version_full) && flag(subscribe.best_version) && is_tv(subscribe)
}

/// 订阅按集洗版优先级状态；分集洗版没有按集记录时用整体优先级铺满目标范围。
#[must_use]
pub fn get_episode_priority(
    subscribe: &SubscriptionSnapshot,
    total_episode: Option<i64>,
) -> EpisodePriority {
    let normalized = normalize_episode_priority(subscribe.episode_priority.as_ref());
    if !normalized.is_empty() {
        return normalized;
    }
    if let Some(current) = subscribe.current_priority
        && flag(subscribe.best_version)
        && is_tv(subscribe)
        && !is_full_best_version_enabled(subscribe)
    {
        return get_best_version_target_episodes(subscribe, total_episode)
            .into_iter()
            .map(|episode| (episode.to_string(), current))
            .collect();
    }
    EpisodePriority::new()
}

/// 洗版订阅目标剧集范围；非电视剧或范围为空时没有目标。
#[must_use]
pub fn get_best_version_target_episodes(
    subscribe: &SubscriptionSnapshot,
    total_episode: Option<i64>,
) -> Vec<i64> {
    if !is_tv(subscribe) {
        return Vec::new();
    }
    let start = or(subscribe.start_episode, 1);
    let total = or(total_episode, or(subscribe.total_episode, 0));
    (start..=total).collect()
}

fn target_set(subscribe: &SubscriptionSnapshot, total_episode: Option<i64>) -> BTreeSet<i64> {
    get_best_version_target_episodes(subscribe, total_episode)
        .into_iter()
        .collect()
}

/// 目标范围内已下载到任意版本的剧集：`note` 里的集，以及按集优先级大于 0 的集。
#[must_use]
pub fn get_downloaded_best_version_episodes(
    subscribe: &SubscriptionSnapshot,
    total_episode: Option<i64>,
) -> Vec<i64> {
    let targets = target_set(subscribe, total_episode);
    if targets.is_empty() {
        return Vec::new();
    }
    let mut downloaded: BTreeSet<i64> = note_episodes(subscribe.note.as_ref())
        .into_iter()
        .filter(|episode| targets.contains(episode))
        .collect();
    downloaded.extend(
        get_episode_priority(subscribe, total_episode)
            .iter()
            .filter(|(_, priority)| **priority > 0)
            .filter_map(|(episode, _)| parse_py_int(episode))
            .filter(|episode| targets.contains(episode)),
    );
    downloaded.into_iter().collect()
}

/// 仍需继续洗版的剧集。`episode_priority` 给出时使用该状态，否则取订阅自身状态。
#[must_use]
pub fn get_pending_best_version_episodes(
    subscribe: &SubscriptionSnapshot,
    episode_priority: Option<&Value>,
    total_episode: Option<i64>,
) -> Vec<i64> {
    let priority = match episode_priority {
        None => get_episode_priority(subscribe, total_episode),
        some => normalize_episode_priority(some),
    };
    get_best_version_target_episodes(subscribe, total_episode)
        .into_iter()
        .filter(|episode| priority.get(&episode.to_string()) != Some(&100))
        .collect()
}

/// 缺集字典里订阅可识别的媒体键：带来源前缀的规范键与旧的纯标识键（Python `subscribe_media_keys`）。
#[must_use]
pub fn subscribe_media_keys(subscribe: &SubscriptionSnapshot) -> Vec<String> {
    let Some((source, media_id)) = resolve_explicit(
        subscribe.media_source.as_deref(),
        subscribe.media_id.as_deref(),
    ) else {
        return Vec::new();
    };
    [build_media_key(Some(&source), Some(&media_id)), media_id]
        .into_iter()
        .filter(|key| !key.is_empty())
        .collect()
}

/// 缺集映射使用的稳定媒体键（Python `subscribe_media_key`）。
#[must_use]
pub fn subscribe_media_key(subscribe: &SubscriptionSnapshot) -> Option<String> {
    subscribe_media_keys(subscribe).into_iter().next()
}

/// 订阅范围内尚未下载到任何版本的集数。
///
/// 普通电视剧以媒体库缺失结果为准，没有缺失结果时为 0；洗版电视剧按 `note` 与按集优先级大于 0 判断。
#[must_use]
pub fn compute_lack_episode(subscribe: &SubscriptionSnapshot, no_exists: Option<&NoExists>) -> i64 {
    if !is_tv(subscribe) {
        return 0;
    }
    if !flag(subscribe.best_version) {
        let Some(no_exists) = no_exists else {
            return 0;
        };
        let seasons = subscribe_media_keys(subscribe)
            .iter()
            .find_map(|key| no_exists.get(key));
        return seasons
            .into_iter()
            .flat_map(IndexMap::values)
            .find(|info| info.season == subscribe.season)
            .map_or(0, |info| {
                if info.episodes.is_empty() {
                    info.total_episode.unwrap_or(0)
                } else {
                    count(info.episodes.len())
                }
            });
    }
    let targets = target_set(subscribe, None);
    count(targets.len() - get_downloaded_best_version_episodes(subscribe, None).len())
}

fn count(len: usize) -> i64 {
    i64::try_from(len).unwrap_or(i64::MAX)
}

/// 洗版订阅当前优先级：分集洗版取目标范围内最低的按集优先级。
#[must_use]
pub fn get_best_version_current_priority(
    subscribe: &SubscriptionSnapshot,
    episode_priority: Option<&Value>,
) -> i64 {
    let current = subscribe.current_priority.unwrap_or(0);
    if !flag(subscribe.best_version) || is_full_best_version_enabled(subscribe) {
        return current;
    }
    let targets = get_best_version_target_episodes(subscribe, None);
    let priority = match episode_priority {
        None => get_episode_priority(subscribe, None),
        some => normalize_episode_priority(some),
    };
    targets
        .iter()
        .map(|episode| priority.get(&episode.to_string()).copied().unwrap_or(0))
        .min()
        .unwrap_or(current)
}

/// 订阅进度的待写字段（只计算，不写库）；`touch` 给出时间时同时更新 `last_update`。
#[must_use]
pub fn prepare_subscribe_progress_fields(
    subscribe: &SubscriptionSnapshot,
    no_exists: Option<&NoExists>,
    touch: Option<Timestamp>,
) -> Map<String, Value> {
    let mut fields = Map::new();
    if !is_tv(subscribe) {
        return fields;
    }
    fields.insert(
        "lack_episode".into(),
        compute_lack_episode(subscribe, no_exists).into(),
    );
    if flag(subscribe.best_version) && !is_full_best_version_enabled(subscribe) {
        fields.insert(
            "current_priority".into(),
            get_best_version_current_priority(subscribe, None).into(),
        );
    }
    if let Some(now) = touch {
        fields.insert("last_update".into(), format_local(now).into());
    }
    fields
}

/// 洗版电视剧总集数扩展后需要写库的字段。
#[must_use]
pub fn prepare_best_version_total_expansion_fields(
    subscribe: &SubscriptionSnapshot,
    total_episode: i64,
) -> Map<String, Value> {
    let mut fields = Map::new();
    fields.insert("total_episode".into(), total_episode.into());
    let mut working = subscribe.clone();
    if flag(subscribe.best_version) && is_tv(subscribe) {
        let priority = priority_value(&get_episode_priority(
            subscribe,
            Some(subscribe.total_episode.unwrap_or(0)),
        ));
        fields.insert("episode_priority".into(), priority.clone());
        working.episode_priority = Some(priority);
        if is_full_best_version_enabled(subscribe) {
            fields.insert("current_priority".into(), 0.into());
            working.current_priority = Some(0);
        }
    }
    working.total_episode = Some(total_episode);
    fields.extend(prepare_subscribe_progress_fields(&working, None, None));
    fields
}

/// 洗版电视剧总集数变化后需要写库的字段：按集优先级只保留新范围内的目标集。
#[must_use]
pub fn prepare_best_version_total_change_fields(
    subscribe: &SubscriptionSnapshot,
    total_episode: i64,
    old_total_episode: i64,
) -> Map<String, Value> {
    let targets = target_set(subscribe, Some(total_episode));
    let mut filtered = get_episode_priority(subscribe, Some(old_total_episode));
    filtered.retain(|episode, _| parse_py_int(episode).is_some_and(|e| targets.contains(&e)));
    let filtered = priority_value(&filtered);
    let mut working = SubscriptionSnapshot {
        total_episode: Some(total_episode),
        episode_priority: Some(filtered.clone()),
        ..subscribe.clone()
    };
    let current = if is_full_best_version_enabled(subscribe) {
        if total_episode > old_total_episode {
            Some(0)
        } else {
            subscribe.current_priority
        }
    } else if targets.is_empty() {
        Some(0)
    } else {
        Some(get_best_version_current_priority(&working, Some(&filtered)))
    };
    working.current_priority = current;
    let mut fields = Map::new();
    fields.insert("total_episode".into(), total_episode.into());
    fields.insert("episode_priority".into(), filtered);
    fields.insert("current_priority".into(), current.into());
    fields.extend(prepare_subscribe_progress_fields(&working, None, None));
    fields
}

/// 已有订阅总集数变化的持久化字段；非洗版订阅的缺失集数按差值增减，不低于 0。
#[must_use]
pub fn prepare_total_episode_change_fields(
    subscribe: &SubscriptionSnapshot,
    total_episode: i64,
    old_total_episode: i64,
) -> Map<String, Value> {
    if flag(subscribe.best_version) && is_tv(subscribe) {
        return prepare_best_version_total_change_fields(
            subscribe,
            total_episode,
            old_total_episode,
        );
    }
    let lack = subscribe.lack_episode.unwrap_or(0) + (total_episode - old_total_episode);
    let mut fields = Map::new();
    fields.insert("total_episode".into(), total_episode.into());
    fields.insert("lack_episode".into(), lack.max(0).into());
    fields
}

/// 洗版是否已完成。`episode_priority` 给出时使用该状态，否则取订阅自身状态
/// （Python `is_best_version_complete` 与 `is_best_version_complete_with_priority`）。
#[must_use]
pub fn is_best_version_complete(
    subscribe: &SubscriptionSnapshot,
    episode_priority: Option<&Value>,
) -> bool {
    if !flag(subscribe.best_version) {
        return false;
    }
    if is_full_best_version_enabled(subscribe)
        || get_best_version_target_episodes(subscribe, None).is_empty()
    {
        return subscribe.current_priority == Some(100);
    }
    get_pending_best_version_episodes(subscribe, episode_priority, None).is_empty()
}

/// 一次下载实际选中的集：已有选集结果时取之，否则取识别出的集号。
fn context_episodes(context: &DownloadContext) -> Vec<i64> {
    context.selected_episodes.clone().unwrap_or_else(|| {
        context
            .meta
            .as_ref()
            .map(MetaInfo::episode_list)
            .unwrap_or_default()
    })
}

/// 本次下载实际涉及的剧集，升序去重。
#[must_use]
pub fn get_downloaded_episodes(downloads: &[DownloadContext]) -> Vec<i64> {
    downloads
        .iter()
        .flat_map(context_episodes)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// 已完成洗版（优先级 100）的目标剧集。
#[must_use]
pub fn get_best_version_completed_episodes(subscribe: &SubscriptionSnapshot) -> Vec<i64> {
    let targets = target_set(subscribe, None);
    get_episode_priority(subscribe, None)
        .iter()
        .filter(|(episode, priority)| **priority == 100 && is_ascii_digits(episode))
        .filter_map(|(episode, _)| parse_py_int(episode))
        .filter(|episode| targets.contains(episode))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// 当前资源中仍值得继续洗版的剧集：没有记录或能严格提升优先级的目标集。资源没有集号时按整个目标范围判断。
#[must_use]
pub fn get_best_version_interested_episodes(
    subscribe: &SubscriptionSnapshot,
    context: &DownloadContext,
    priority: i64,
) -> Vec<i64> {
    let targets = target_set(subscribe, None);
    if targets.is_empty() {
        return Vec::new();
    }
    let selected: BTreeSet<i64> = context_episodes(context).into_iter().collect();
    let known = get_episode_priority(subscribe, None);
    targets
        .into_iter()
        .filter(|episode| selected.is_empty() || selected.contains(episode))
        .filter(|episode| {
            known
                .get(&episode.to_string())
                .is_none_or(|current| priority > *current)
        })
        .collect()
}

/// 校验电视剧洗版候选，并为分集模式设置允许下载的剧集范围；全集模式按当前准入基线筛选。
pub fn prepare_best_version_tv_candidate(
    subscribe: &SubscriptionSnapshot,
    context: &mut DownloadContext,
    priority: i64,
) -> bool {
    if is_full_best_version_enabled(subscribe) {
        return priority > subscribe.current_priority.unwrap_or(0);
    }
    let interested = get_best_version_interested_episodes(subscribe, context, priority);
    if interested.is_empty() {
        return false;
    }
    context.allowed_episodes = Some(interested.into_iter().collect());
    true
}

/// 候选资源是否覆盖订阅目标全集范围；没有标出单集时按整季包处理。
#[must_use]
pub fn is_full_season_resource(meta: &MetaInfo, subscribe: &SubscriptionSnapshot) -> bool {
    let mut seasons = meta.season_list();
    if seasons.is_empty() {
        seasons.push(1);
    }
    if seasons.len() != 1 || subscribe.season.is_some_and(|season| season != seasons[0]) {
        return false;
    }
    let episodes: BTreeSet<i64> = meta.episode_list().into_iter().collect();
    if episodes.is_empty() {
        return true;
    }
    let targets = target_set(subscribe, None);
    !targets.is_empty() && targets.is_subset(&episodes)
}

/// 候选资源是否符合全集洗版资源约束；未启用全集洗版时不限制。
#[must_use]
pub fn is_full_season_best_version_resource(
    meta: &MetaInfo,
    subscribe: &SubscriptionSnapshot,
) -> bool {
    !is_full_best_version_enabled(subscribe) || is_full_season_resource(meta, subscribe)
}

/// 分集洗版或首次下载的整包候选是否通过按集优先级门槛：须严格高于每个目标集。
#[must_use]
pub fn should_prefer_full_pack_for_episode_best_version(
    subscribe: &SubscriptionSnapshot,
    priority: i64,
) -> bool {
    if is_full_best_version_enabled(subscribe) {
        return false;
    }
    let targets = get_best_version_target_episodes(subscribe, None);
    let known = get_episode_priority(subscribe, None);
    !targets.is_empty()
        && targets
            .iter()
            .all(|episode| priority > known.get(&episode.to_string()).copied().unwrap_or(0))
}

/// 普通电视剧尚无下载记录且媒体库缺少全部目标集时，允许首轮优先整包。
#[must_use]
pub fn should_prefer_full_pack_for_initial_download(
    subscribe: &SubscriptionSnapshot,
    media_key: &str,
    no_exists: Option<&NoExists>,
) -> bool {
    let Some(season) = subscribe.season else {
        return false;
    };
    if flag(subscribe.best_version) || !is_tv(subscribe) || truthy(subscribe.note.as_ref()) {
        return false;
    }
    if normalize_episode_priority(subscribe.episode_priority.as_ref())
        .values()
        .any(|priority| *priority > 0)
    {
        return false;
    }
    let targets = target_set(subscribe, None);
    let missing = no_exists
        .and_then(|map| map.get(media_key))
        .and_then(|seasons| seasons.get(&season));
    missing.is_some_and(|info| {
        !targets.is_empty()
            && targets == info.needed_episodes().into_iter().collect::<BTreeSet<_>>()
    })
}

/// 分集洗版或普通电视剧首次下载优先全集时使用的完整目标范围。
///
/// 订阅没有季号时返回 `None`：批量下载的缺集字典以整数季号为键，Python 以 `None` 为键的条目不会命中任何
/// 候选，效果相同。
#[must_use]
pub fn build_full_pack_first_no_exists(
    subscribe: &SubscriptionSnapshot,
    media_key: &str,
    no_exists: Option<&NoExists>,
) -> Option<NoExists> {
    if is_full_best_version_enabled(subscribe) || !is_tv(subscribe) {
        return None;
    }
    if !flag(subscribe.best_version)
        && !should_prefer_full_pack_for_initial_download(subscribe, media_key, no_exists)
    {
        return None;
    }
    if get_best_version_target_episodes(subscribe, None).is_empty() {
        return None;
    }
    let season = subscribe.season?;
    let info = NotExistMediaInfo {
        season: Some(season),
        episodes: Vec::new(),
        total_episode: subscribe.total_episode,
        start_episode: Some(or(subscribe.start_episode, 1)),
        require_complete_coverage: true,
    };
    let seasons: IndexMap<i64, NotExistMediaInfo> = std::iter::once((season, info)).collect();
    Some(std::iter::once((media_key.to_owned(), seasons)).collect())
}

/// 按提交前订阅事实与最终选集冻结下载来源（首次订阅或洗版升级），写入下载上下文。
pub fn annotate_subscription_download(
    subscribe: &SubscriptionSnapshot,
    context: &mut DownloadContext,
) {
    let mut selected: BTreeSet<i64> = context
        .selected_episodes
        .iter()
        .flatten()
        .copied()
        .collect();
    let mut upgraded = BTreeSet::new();
    let is_upgrade = if is_tv(subscribe) {
        if selected.is_empty() {
            selected = target_set(subscribe, None);
        }
        if flag(subscribe.best_version) {
            let mut downloaded: BTreeSet<i64> =
                get_downloaded_best_version_episodes(subscribe, None)
                    .into_iter()
                    .collect();
            if is_full_best_version_enabled(subscribe) && flag(subscribe.current_priority) {
                downloaded.extend(target_set(subscribe, None));
            }
            upgraded = selected.intersection(&downloaded).copied().collect();
        }
        !upgraded.is_empty()
    } else {
        flag(subscribe.best_version) && flag(subscribe.current_priority)
    };
    let initial: Vec<i64> = selected.difference(&upgraded).copied().collect();
    let details = json!({
        "subscription_id": subscribe.id,
        "submission_type": if is_upgrade { "upgrade" } else { "initial" },
        "best_version_full": is_full_best_version_enabled(subscribe),
        "initial_episodes": initial,
        "upgrade_episodes": upgraded,
    });
    if let Value::Object(details) = details {
        context.subscription_download = Some(details);
    }
}
