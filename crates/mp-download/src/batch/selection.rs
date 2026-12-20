//! 批量下载候选的缺集记账与覆盖判定规则（Python `app/application/download/selection.py`）。
//!
//! 只操作传入数据，不做网络或下载器 I/O；下载执行顺序的编排在 [`super::run`]。

use std::collections::BTreeSet;

use indexmap::IndexMap;

use crate::submission::DownloadContext;

/// 媒体服务器中不存在的一季（Python `NotExistMediaInfo`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotExistMediaInfo {
    /// 季号。
    pub season: Option<i64>,
    /// 缺失的集号；空表示整季缺失。
    pub episodes: Vec<i64>,
    /// 总集数（Python 默认 0，可为 `None`）。
    pub total_episode: Option<i64>,
    /// 开始集（Python 默认 0，可为 `None`）。
    pub start_episode: Option<i64>,
    /// 候选资源须完整覆盖目标范围。
    pub require_complete_coverage: bool,
}

impl Default for NotExistMediaInfo {
    fn default() -> Self {
        Self {
            season: None,
            episodes: Vec::new(),
            total_episode: Some(0),
            start_episode: Some(0),
            require_complete_coverage: false,
        }
    }
}

impl NotExistMediaInfo {
    /// 本季仍需的集号：显式缺集，否则 `range(start_episode or 1, (total_episode or 0) + 1)`。
    #[must_use]
    pub fn needed_episodes(&self) -> Vec<i64> {
        if !self.episodes.is_empty() {
            return self.episodes.clone();
        }
        let start = self.start_episode.filter(|start| *start != 0).unwrap_or(1);
        let total = self.total_episode.unwrap_or(0);
        (start..=total).collect()
    }
}

/// 缺集字典 `no_exists[媒体键][季号]`（保持 Python `dict` 的插入顺序）。
pub type NoExists = IndexMap<String, IndexMap<i64, NotExistMediaInfo>>;

fn sorted_difference(needed: &[i64], current: &BTreeSet<i64>) -> Vec<i64> {
    needed
        .iter()
        .copied()
        .filter(|item| !current.contains(item))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// `update_no_exists_seasons`：移除本次成功下载的季，返回剩余需要下载的季。
///
/// Python 返回 `list(set(...).difference(...))`，顺序取决于集合散列；这里按升序返回。
pub fn update_no_exists_seasons(
    no_exists: &mut NoExists,
    media_key: &str,
    needed_seasons: &[i64],
    current_seasons: &[i64],
) -> Vec<i64> {
    let current: BTreeSet<i64> = current_seasons.iter().copied().collect();
    let need = sorted_difference(needed_seasons, &current);
    if let Some(seasons) = no_exists.get_mut(media_key)
        && !seasons.is_empty()
    {
        for season in current_seasons {
            seasons.shift_remove(season);
        }
        if seasons.is_empty() {
            no_exists.shift_remove(media_key);
        }
    }
    need
}

/// `update_no_exists_episodes`：仍有缺集时重写该季缺失信息，集齐后移除季条目，媒体条目清空后整体删除；
/// 返回剩余需要下载的集号（升序；Python 为集合差的散列顺序）。
///
/// Python 在媒体或季条目缺失时抛出 `KeyError`；调用方都在条目存在时调用，这里缺失时不改动字典。
pub fn update_no_exists_episodes(
    no_exists: &mut NoExists,
    media_key: &str,
    season: i64,
    needed_episodes: &[i64],
    current_episodes: &BTreeSet<i64>,
) -> Vec<i64> {
    let need = sorted_difference(needed_episodes, current_episodes);
    let Some(seasons) = no_exists.get_mut(media_key) else {
        return need;
    };
    if need.is_empty() {
        seasons.shift_remove(&season);
        if seasons.is_empty() {
            no_exists.shift_remove(media_key);
        }
    } else if let Some(info) = seasons.get_mut(&season) {
        info.episodes.clone_from(&need);
    }
    need
}

/// `get_no_exist_media`：指定媒体和季的缺失信息。
#[must_use]
pub fn get_no_exist_media<'a>(
    no_exists: &'a NoExists,
    media_key: &str,
    season: i64,
) -> Option<&'a NotExistMediaInfo> {
    no_exists.get(media_key)?.get(&season)
}

/// `get_season_episodes`：需要的季的总集数；缺失信息不存在时为 9999（不构成约束）。
#[must_use]
pub fn get_season_episodes(no_exists: &NoExists, media_key: &str, season: i64) -> i64 {
    match no_exists.get(media_key) {
        Some(seasons) if !seasons.is_empty() => seasons
            .get(&season)
            .map_or(9999, |info| info.total_episode.unwrap_or(9999)),
        _ => 9999,
    }
}

/// `get_required_episodes`：整季候选必须覆盖的目标集范围 `start_episode or 1 ..= total_episode`。
#[must_use]
pub fn get_required_episodes(no_exists: &NoExists, media_key: &str, season: i64) -> BTreeSet<i64> {
    let Some(tv) = get_no_exist_media(no_exists, media_key, season) else {
        return BTreeSet::new();
    };
    let total = tv.total_episode.unwrap_or(0);
    if total == 0 {
        return BTreeSet::new();
    }
    let start = tv.start_episode.filter(|start| *start != 0).unwrap_or(1);
    (start..=total).collect()
}

/// `requires_complete_coverage`：当前缺失范围是否要求候选资源完整覆盖目标范围。
#[must_use]
pub fn requires_complete_coverage(tv: Option<&NotExistMediaInfo>) -> bool {
    tv.is_some_and(|tv| tv.require_complete_coverage)
}

/// `apply_allowed_episodes`：按候选携带的允许集裁剪（`None` 不约束，空集合拒绝全部）。
#[must_use]
pub fn apply_allowed_episodes(
    need_episodes: &BTreeSet<i64>,
    context: &DownloadContext,
) -> BTreeSet<i64> {
    match &context.allowed_episodes {
        Some(allowed) => need_episodes.intersection(allowed).copied().collect(),
        None => need_episodes.clone(),
    }
}

/// `allows_full_pack`：整包内每一集都获当前候选的允许集放行。
#[must_use]
pub fn allows_full_pack(episodes: &BTreeSet<i64>, context: &DownloadContext) -> bool {
    apply_allowed_episodes(episodes, context) == *episodes
}

/// `allows_full_season`：整季候选只在无按集约束，或单季目标全集都获准时整体下载。
#[must_use]
pub fn allows_full_season(
    seasons: &[i64],
    required_episodes: &BTreeSet<i64>,
    context: &DownloadContext,
) -> bool {
    if context.allowed_episodes.is_none() {
        return true;
    }
    seasons.len() == 1
        && !required_episodes.is_empty()
        && allows_full_pack(required_episodes, context)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn missing(episodes: &[i64], total: i64) -> NotExistMediaInfo {
        NotExistMediaInfo {
            season: Some(1),
            episodes: episodes.to_vec(),
            total_episode: Some(total),
            start_episode: Some(1),
            require_complete_coverage: false,
        }
    }

    #[test]
    fn episodes_bookkeeping_rewrites_then_removes() {
        let mut no_exists = NoExists::new();
        no_exists.insert(
            "tmdb:1".into(),
            IndexMap::from([(1, missing(&[1, 2, 3], 3))]),
        );
        let need = update_no_exists_episodes(
            &mut no_exists,
            "tmdb:1",
            1,
            &[1, 2, 3],
            &BTreeSet::from([2]),
        );
        assert_eq!(need, vec![1, 3]);
        assert_eq!(no_exists["tmdb:1"][&1].episodes, vec![1, 3]);
        let need =
            update_no_exists_episodes(&mut no_exists, "tmdb:1", 1, &need, &BTreeSet::from([1, 3]));
        assert!(need.is_empty());
        assert!(no_exists.is_empty());
    }

    #[test]
    fn seasons_bookkeeping_keeps_other_seasons() {
        let mut no_exists = NoExists::new();
        no_exists.insert(
            "tmdb:1".into(),
            IndexMap::from([(1, missing(&[], 4)), (2, missing(&[3], 4))]),
        );
        let need = update_no_exists_seasons(&mut no_exists, "tmdb:1", &[1], &[1]);
        assert!(need.is_empty());
        assert_eq!(
            no_exists["tmdb:1"].keys().copied().collect::<Vec<_>>(),
            vec![2]
        );
    }

    #[test]
    fn required_range_and_totals() {
        let mut no_exists = NoExists::new();
        let mut info = missing(&[], 6);
        info.start_episode = Some(3);
        no_exists.insert("tmdb:1".into(), IndexMap::from([(1, info)]));
        assert_eq!(
            get_required_episodes(&no_exists, "tmdb:1", 1),
            BTreeSet::from([3, 4, 5, 6])
        );
        assert_eq!(get_season_episodes(&no_exists, "tmdb:1", 1), 6);
        assert_eq!(get_season_episodes(&no_exists, "tmdb:1", 2), 9999);
        assert_eq!(get_season_episodes(&no_exists, "tmdb:2", 1), 9999);
    }
}
