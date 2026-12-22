//! 资源排序、按真实名称去重与种子季集匹配纯函数。
//!
//! 对齐 Python `app/application/torrent/download.py`：
//! - `TorrentHelper.sort_torrents`（按 `ljust(200, ' ')` 字符宽度拼装排序键并稳定降序排序）
//! - `TorrentHelper.sort_group_torrents`（先排序再按 `title_year` / `title_year + season_episode` 去重）
//! - `TorrentHelper.match_season_episodes`（按季子集与单季集号交集校验匹配关系）

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::hash::BuildHasher;

use mp_meta::{MediaType, MetaInfo};
use serde::{Deserialize, Serialize};

use crate::model::TorrentSnapshot;

/// 默认种子排序优先级规则（与 Python `SystemConfigKey.TorrentsPriority` 缺省值一致）。
pub const DEFAULT_TORRENTS_PRIORITY: &[&str] = &["torrent", "upload", "seeder"];

/// 参与资源排序与去重的媒体摘要信息（对应 Python `MediaInfo` 排序所需最小字段）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SortMediaInfo {
    /// 媒体主标题。
    pub title: Option<String>,
    /// 媒体年份字符串。
    pub year: Option<String>,
    /// 媒体类型（电影/电视剧/合集/未知）。
    #[serde(rename = "type", default)]
    pub media_type: MediaType,
}

impl SortMediaInfo {
    /// 返回带年份的媒体标题（对应 Python `MediaInfo.title_year`）。
    #[must_use]
    pub fn title_year(&self) -> String {
        let Some(title) = self.title.as_deref().filter(|value| !value.is_empty()) else {
            return String::new();
        };
        match self.year.as_deref().filter(|value| !value.is_empty()) {
            Some(year) => format!("{title} ({year})"),
            None => title.to_string(),
        }
    }
}

/// 排序与分组去重上下文项（对应 Python `Context` 中 `meta_info`、`media_info`、`torrent_info` 三元组）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SortContext<T = String> {
    /// 关联的外部标识或载荷（供调用方保留原对象索引/引用）。
    pub payload: T,
    /// 种子标题识别元信息。
    pub meta_info: Option<MetaInfo>,
    /// 识别关联的媒体信息。
    pub media_info: Option<SortMediaInfo>,
    /// 种子属性快照。
    pub torrent_info: Option<TorrentSnapshot>,
}

/// 生成与 Python `TorrentHelper.sort_torrents` 逐字符等价的排序键。
///
/// 标题按 Unicode 标量字符数右补空格至 200 位（不截断超长标题），
/// 各项数值字段按固定宽度左补 `'0'`，末段附加季数（3 位）与集数（无集数为 `"9999"`，否则 4 位）。
/// `site_uploads` 按 `Display` 写入，调用方可以给出与 Python `str(upload)` 相同的写法。
#[must_use]
pub fn torrent_sort_key<T, V: Display, S: BuildHasher>(
    context: &SortContext<T>,
    priority_rule: Option<&[String]>,
    site_uploads: &HashMap<String, V, S>,
) -> String {
    let default_meta = MetaInfo::default();
    let default_torrent = TorrentSnapshot::default();
    let meta = context.meta_info.as_ref().unwrap_or(&default_meta);
    let torrent = context.torrent_info.as_ref().unwrap_or(&default_torrent);

    let raw_title = match context.media_info.as_ref() {
        Some(media) => media.title.as_deref().unwrap_or("None").to_string(),
        None => meta.name(),
    };
    let mut key = ljust_chars(&raw_title, 200, ' ');

    let site_order = rjust_chars(&(999 - torrent.site_order).to_string(), 3, '0');
    let upload_value = torrent
        .site_name
        .as_deref()
        .and_then(|name| site_uploads.get(name))
        .map_or_else(|| "0".to_string(), V::to_string);
    let site_upload = rjust_chars(&upload_value, 30, '0');
    let torrent_order = rjust_chars(&torrent.pri_order.to_string(), 3, '0');
    let torrent_seeders = rjust_chars(&torrent.seeders.to_string(), 10, '0');

    let rules: Vec<&str> = match priority_rule.filter(|rules| !rules.is_empty()) {
        Some(custom) => custom.iter().map(String::as_str).collect(),
        None => DEFAULT_TORRENTS_PRIORITY.to_vec(),
    };

    for rule in rules {
        match rule {
            "torrent" => key.push_str(&torrent_order),
            "site" => key.push_str(&site_order),
            "upload" => key.push_str(&site_upload),
            "seeder" => key.push_str(&torrent_seeders),
            _ => {}
        }
    }

    let season_len = rjust_chars(&meta.season_list().len().to_string(), 3, '0');
    let episode_list = meta.episode_list();
    if episode_list.is_empty() {
        key.push_str(&season_len);
        key.push_str("9999");
    } else {
        key.push_str(&season_len);
        key.push_str(&rjust_chars(&episode_list.len().to_string(), 4, '0'));
    }

    key
}

/// 按多维度优先级键对资源上下文执行稳定降序排序（等价于 Python `TorrentHelper.sort_torrents`）。
///
/// 当两条记录排序键完全相同时，保留原输入相对顺序。
#[must_use]
pub fn sort_torrents<T: Clone, V: Display, S: BuildHasher>(
    torrents: &[SortContext<T>],
    priority_rule: Option<&[String]>,
    site_uploads: &HashMap<String, V, S>,
) -> Vec<SortContext<T>> {
    if torrents.is_empty() {
        return Vec::new();
    }
    let mut keyed: Vec<(String, SortContext<T>)> = torrents
        .iter()
        .cloned()
        .map(|ctx| (torrent_sort_key(&ctx, priority_rule, site_uploads), ctx))
        .collect();
    // `slice::sort_by` 保证稳定排序：降序比较相等时保持原顺序，与 Python `sorted(..., reverse=True)` 等价。
    keyed.sort_by(|left, right| right.0.cmp(&left.0));
    keyed.into_iter().map(|(_, ctx)| ctx).collect()
}

/// 先排序再按真实媒体名称与季集控重，仅保留每组最优首条（等价于 Python `TorrentHelper.sort_group_torrents`）。
///
/// - 缺少 `meta_info` 或 `media_info` 的条目会被跳过；
/// - 电视剧控重键为 `"{title_year}{season_episode}"`，电影及其他类型为 `title_year`。
#[must_use]
pub fn sort_group_torrents<T: Clone, V: Display, S: BuildHasher>(
    torrents: &[SortContext<T>],
    priority_rule: Option<&[String]>,
    site_uploads: &HashMap<String, V, S>,
) -> Vec<SortContext<T>> {
    if torrents.is_empty() {
        return Vec::new();
    }
    let sorted = sort_torrents(torrents, priority_rule, site_uploads);
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for context in sorted {
        let (Some(meta), Some(media)) = (context.meta_info.as_ref(), context.media_info.as_ref())
        else {
            continue;
        };
        let dedup_key = if media.media_type == MediaType::Tv {
            format!("{}{}", media.title_year(), meta.season_episode())
        } else {
            media.title_year()
        };
        if seen.insert(dedup_key) {
            result.push(context);
        }
    }
    result
}

/// 判断种子识别出的季集信息是否命中所需季集集合（等价于 Python `TorrentHelper.match_season_episodes`）。
///
/// - `meta.season_list()` 为空时按第 1 季 `[1]` 处理；
/// - 种子覆盖的全部季号均须属于 `season_episodes` 的键集合；
/// - 若种子无具体集号（整季包）则视为匹配；
/// - 若种子仅覆盖单个季且该季的需求集列表非空，则要求至少有一集相交。
#[must_use]
pub fn match_season_episodes<S: BuildHasher>(
    meta: &MetaInfo,
    season_episodes: &HashMap<i64, Vec<i64>, S>,
) -> bool {
    let mut torrent_seasons = meta.season_list();
    if torrent_seasons.is_empty() {
        torrent_seasons.push(1);
    }
    if !torrent_seasons
        .iter()
        .all(|season| season_episodes.contains_key(season))
    {
        return false;
    }
    let torrent_episodes = meta.episode_list();
    if torrent_episodes.is_empty() {
        return true;
    }
    if torrent_seasons.len() == 1
        && let Some(need_episodes) = season_episodes.get(&torrent_seasons[0])
        && !need_episodes.is_empty()
    {
        let needed: HashSet<i64> = need_episodes.iter().copied().collect();
        if !torrent_episodes.iter().any(|ep| needed.contains(ep)) {
            return false;
        }
    }
    true
}

/// 按 Unicode 字符数左对齐补齐（等价于 Python `str.ljust(width, fill)`）。
fn ljust_chars(value: &str, width: usize, fill: char) -> String {
    let char_count = value.chars().count();
    if char_count >= width {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + (width - char_count) * fill.len_utf8());
    out.push_str(value);
    for _ in 0..(width - char_count) {
        out.push(fill);
    }
    out
}

/// 按 Unicode 字符数右对齐补齐（等价于 Python `str.rjust(width, fill)`）。
fn rjust_chars(value: &str, width: usize, fill: char) -> String {
    let char_count = value.chars().count();
    if char_count >= width {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + (width - char_count) * fill.len_utf8());
    for _ in 0..(width - char_count) {
        out.push(fill);
    }
    out.push_str(value);
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use mp_meta::{MediaType, MetaInfo};

    use super::{
        SortContext, SortMediaInfo, match_season_episodes, sort_group_torrents, sort_torrents,
    };
    use crate::model::TorrentSnapshot;

    #[test]
    fn sorts_stably_and_deduplicates_groups() {
        let mut meta = MetaInfo::default();
        meta.media_type = MediaType::Movie;
        meta.en_name = Some("Dune".to_string());
        let media = SortMediaInfo {
            title: Some("Dune".to_string()),
            year: Some("2024".to_string()),
            media_type: MediaType::Movie,
        };
        let items = vec![
            SortContext {
                payload: "first",
                meta_info: Some(meta.clone()),
                media_info: Some(media.clone()),
                torrent_info: Some(TorrentSnapshot {
                    pri_order: 100,
                    seeders: 10,
                    ..TorrentSnapshot::default()
                }),
            },
            SortContext {
                payload: "second",
                meta_info: Some(meta),
                media_info: Some(media),
                torrent_info: Some(TorrentSnapshot {
                    pri_order: 100,
                    seeders: 10,
                    ..TorrentSnapshot::default()
                }),
            },
        ];
        let uploads: HashMap<String, i64> = HashMap::new();
        let sorted = sort_torrents(&items, None, &uploads);
        assert_eq!(
            sorted.iter().map(|c| c.payload).collect::<Vec<_>>(),
            vec!["first", "second"]
        );
        let grouped = sort_group_torrents(&items, None, &uploads);
        assert_eq!(
            grouped.iter().map(|c| c.payload).collect::<Vec<_>>(),
            vec!["first"]
        );
    }

    #[test]
    fn matches_season_episodes_including_discrete_gaps() {
        let mut meta = MetaInfo::default();
        meta.media_type = MediaType::Tv;
        meta.begin_season = Some(1);
        meta.set_episode_list(&[1, 3, 5]);

        let gap_only = HashMap::from([(1, vec![2, 4])]);
        assert!(!match_season_episodes(&meta, &gap_only));

        let hit = HashMap::from([(1, vec![3])]);
        assert!(match_season_episodes(&meta, &hit));
    }
}
