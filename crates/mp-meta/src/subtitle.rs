//! 副标题季集提取与日式番剧「第N期」误判修正。
//!
//! 综合移植上游 `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later）`init_subtitle` /
//! `init_episode_range_fin` 与 Python `app/domain/meta/metabase.py::refine_subtitle_period_episode`。

use crate::cn2an::cn_number_to_i64;
use crate::identity::MediaType;
use crate::model::MetaInfo;
use crate::patterns::{
    JAPANESE_KANA_RE, SUBTITLE_EPISODE_ALL_RE, SUBTITLE_EPISODE_BETWEEN_RE,
    SUBTITLE_EPISODE_RANGE_FIN_RE, SUBTITLE_EPISODE_RE, SUBTITLE_HAS_SEASON_EPISODE_RE,
    SUBTITLE_PERIOD_RE, SUBTITLE_SEASON_ALL_RE, SUBTITLE_SEASON_RE, TITLE_EPISODE_GUARD_RE,
    TITLE_EPISODE_RE,
};

/// 从副标题或主标题原文中提取中英文季集和完结集数范围。
pub(crate) fn init_subtitle(meta: &mut MetaInfo, title_text: &str) {
    if title_text.is_empty() {
        return;
    }
    let padded = format!(" {title_text} ");
    if let Some(cap) = TITLE_EPISODE_RE.captures(&padded) {
        if let Some(episode) = cap
            .get(1)
            .and_then(|item| item.as_str().parse::<i64>().ok())
        {
            if episode >= 10_000 {
                return;
            }
            if meta.begin_episode.is_none() {
                meta.begin_episode = Some(episode);
                meta.total_episode = 1;
            }
            meta.media_type = MediaType::Tv;
            meta.subtitle_flag = true;
        }
        return;
    }

    if !SUBTITLE_HAS_SEASON_EPISODE_RE.is_match(&padded) {
        init_episode_range_fin(meta, &padded);
        return;
    }

    if apply_subtitle_season_all(meta, &padded) {
        return;
    }
    apply_subtitle_season(meta, &padded);
    if apply_subtitle_episode_between(meta, &padded) {
        return;
    }
    if apply_subtitle_episode(meta, &padded, title_text) {
        return;
    }
    if apply_subtitle_episode_all(meta, &padded) {
        return;
    }
    init_episode_range_fin(meta, &padded);
}

/// 解析「全X季 / 共X季」，命中时终止后续副标题匹配。
fn apply_subtitle_season_all(meta: &mut MetaInfo, padded: &str) -> bool {
    let Some(cap) = SUBTITLE_SEASON_ALL_RE.captures(padded) else {
        return false;
    };
    if let Some(total) = cap.get(1).and_then(|item| cn_number_to_i64(item.as_str()))
        && meta.begin_season.is_none()
        && meta.begin_episode.is_none()
    {
        meta.total_season = total;
        meta.begin_season = Some(1);
        meta.end_season = Some(total);
        meta.media_type = MediaType::Tv;
        meta.subtitle_flag = true;
    }
    true
}

/// 解析「第X季 / 第X-Y季」。
fn apply_subtitle_season(meta: &mut MetaInfo, padded: &str) {
    let Some(cap) = SUBTITLE_SEASON_RE.captures(padded) else {
        return;
    };
    let Some(seasons) = cap.get(1).map(|item| {
        item.as_str()
            .to_uppercase()
            .replace('S', "")
            .trim()
            .to_string()
    }) else {
        return;
    };
    let mut parts = seasons.split('-');
    let begin = parts.next().and_then(|item| cn_number_to_i64(item.trim()));
    let end = parts.next().and_then(|item| cn_number_to_i64(item.trim()));
    if begin.is_some_and(|value| value <= 100) && end.is_none_or(|value| value <= 100) {
        if meta.begin_season.is_none() {
            meta.begin_season = begin;
            meta.total_season = 1;
        }
        if meta.begin_season.is_some()
            && meta.end_season.is_none()
            && end != meta.begin_season
            && end.is_some()
        {
            meta.end_season = end;
            meta.total_season =
                meta.end_season.unwrap_or_default() - meta.begin_season.unwrap_or_default() + 1;
        }
        meta.media_type = MediaType::Tv;
        meta.subtitle_flag = true;
    }
}

/// 解析「第X-Y集 / 第X集-Y集」，成功写入时返回 `true`。
fn apply_subtitle_episode_between(meta: &mut MetaInfo, padded: &str) -> bool {
    let Some(cap) = SUBTITLE_EPISODE_BETWEEN_RE.captures(padded) else {
        return false;
    };
    let begin = cap.get(1).and_then(|item| cn_number_to_i64(item.as_str()));
    let end = cap.get(2).and_then(|item| cn_number_to_i64(item.as_str()));
    if begin.is_some_and(|value| value < 10_000) && end.is_some_and(|value| value < 10_000) {
        if meta.begin_episode.is_none() {
            meta.begin_episode = begin;
            meta.total_episode = 1;
        }
        if meta.begin_episode.is_some() && meta.end_episode.is_none() && end != meta.begin_episode {
            meta.end_episode = end;
            meta.total_episode =
                meta.end_episode.unwrap_or_default() - meta.begin_episode.unwrap_or_default() + 1;
        }
        meta.media_type = MediaType::Tv;
        meta.subtitle_flag = true;
        return true;
    }
    false
}

/// 解析「第X集 / 第X话 / 第X期 / 第X幕」，成功写入时执行期数修正并返回 `true`。
fn apply_subtitle_episode(meta: &mut MetaInfo, padded: &str, raw_text: &str) -> bool {
    let Some(cap) = SUBTITLE_EPISODE_RE.captures(padded) else {
        return false;
    };
    let Some(episodes) = cap.get(1).map(|item| {
        item.as_str()
            .to_uppercase()
            .replace(['E', 'P'], "")
            .trim()
            .to_string()
    }) else {
        return false;
    };
    let mut parts = episodes.split('-');
    let begin = parts.next().and_then(|item| cn_number_to_i64(item.trim()));
    let end = parts.next().and_then(|item| cn_number_to_i64(item.trim()));
    if begin.is_some_and(|value| value < 10_000) && end.is_none_or(|value| value < 10_000) {
        if meta.begin_episode.is_none() {
            meta.begin_episode = begin;
            meta.total_episode = 1;
        }
        if meta.begin_episode.is_some()
            && meta.end_episode.is_none()
            && end != meta.begin_episode
            && end.is_some()
        {
            meta.end_episode = end;
            meta.total_episode =
                meta.end_episode.unwrap_or_default() - meta.begin_episode.unwrap_or_default() + 1;
        }
        meta.media_type = MediaType::Tv;
        meta.subtitle_flag = true;
        refine_subtitle_period_episode(meta, Some(raw_text));
        return true;
    }
    false
}

/// 解析「X集全 / 全X集 / 共X集」，命中时终止后续副标题匹配。
fn apply_subtitle_episode_all(meta: &mut MetaInfo, padded: &str) -> bool {
    let Some(cap) = SUBTITLE_EPISODE_ALL_RE.captures(padded) else {
        return false;
    };
    let total = cap
        .get(1)
        .or_else(|| cap.get(2))
        .and_then(|item| cn_number_to_i64(item.as_str()));
    if let Some(total) = total
        && meta.begin_episode.is_none()
    {
        meta.total_episode = total;
        meta.media_type = MediaType::Tv;
        meta.subtitle_flag = true;
    }
    true
}

/// 提取文本中形如 `01-26Fin` / `[01-38 END]` / `01-12完结` 的完结集数闭区间。
pub(crate) fn parse_subtitle_episode_range_fin(title_text: &str) -> Option<(i64, i64)> {
    let cap = SUBTITLE_EPISODE_RANGE_FIN_RE.captures(title_text)?;
    let begin = cap.get(1)?.as_str().parse::<i64>().ok()?;
    let end = cap.get(2)?.as_str().parse::<i64>().ok()?;
    if begin < 1 || begin > end || end >= 10_000 {
        return None;
    }
    // 两个数字都落在常见年份区间时视为年份范围而非集数（如 2019-2020完结）。
    if (1900..=2155).contains(&begin) && (1900..=2155).contains(&end) {
        return None;
    }
    Some((begin, end))
}

/// 识别 `01-26Fin`、`01-24 END`、`01-12完结` 等完结集数闭区间并写入元数据。
pub(crate) fn init_episode_range_fin(meta: &mut MetaInfo, title_text: &str) {
    let Some((begin, end)) = parse_subtitle_episode_range_fin(title_text) else {
        return;
    };
    if meta.begin_episode.is_none() {
        meta.begin_episode = Some(begin);
        meta.end_episode = Some(end);
        meta.total_episode = end - begin + 1;
        meta.media_type = MediaType::Tv;
        meta.subtitle_flag = true;
    }
}

/// 提取文本中形如「第2期」的正整数期号。
fn parse_subtitle_period_number(title_text: &str) -> Option<i64> {
    let cap = SUBTITLE_PERIOD_RE.captures(title_text)?;
    let period = cn_number_to_i64(cap.get(1)?.as_str().trim())?;
    (0 < period && period < 10_000).then_some(period)
}

/// 修正将日式番剧「第N期」误判为单集的问题，同时保留中文综艺「第N期」单集识别。
///
/// 对应 Python `app/domain/meta/metabase.py::refine_subtitle_period_episode`：
/// - 若存在明确完结集数范围（如 `[01-12Fin]`）且当前单集号来源于「第N期」，改以完结范围为准；
/// - 若「第N期」处于包含日语假名的上下文且无完结范围，则转为季号并清除误判单集号；
/// - 若检查副标题时主标题已显式声明集号，则不覆盖原单集结果。
pub fn refine_subtitle_period_episode(meta: &mut MetaInfo, source_text: Option<&str>) {
    if meta.begin_episode.is_none() || meta.end_episode.is_some() {
        return;
    }
    let subtitle_text = source_text.or(meta.subtitle.as_deref()).unwrap_or_default();
    let org_string = meta.org_string.as_deref().unwrap_or_default();
    if subtitle_text.trim().is_empty() && org_string.trim().is_empty() {
        return;
    }
    let padded_subtitle = format!(" {} ", subtitle_text.trim());
    let checking_subtitle = source_text.is_none_or(|text| text.trim() != org_string.trim());
    if checking_subtitle
        && !org_string.is_empty()
        && TITLE_EPISODE_GUARD_RE.is_match(&format!(" {org_string} "))
    {
        return;
    }
    let period_context = if source_text.is_none() && !org_string.is_empty() {
        format!("{padded_subtitle} {org_string} ")
    } else {
        padded_subtitle.clone()
    };
    let Some(period_num) = parse_subtitle_period_number(&period_context) else {
        return;
    };
    if meta.begin_episode != Some(period_num) {
        return;
    }
    if let Some((begin, end)) = parse_subtitle_episode_range_fin(&padded_subtitle) {
        meta.begin_episode = Some(begin);
        meta.end_episode = Some(end);
        meta.total_episode = end - begin + 1;
        meta.media_type = MediaType::Tv;
        return;
    }
    if JAPANESE_KANA_RE.is_match(&period_context) {
        meta.begin_episode = None;
        meta.end_episode = None;
        meta.total_episode = 0;
        if meta.begin_season.is_none() {
            meta.begin_season = Some(period_num);
            meta.total_season = 1;
        }
        meta.media_type = MediaType::Tv;
    }
}
