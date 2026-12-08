//! 普通影视标题解析器（对应 `MetaVideo` 分支）。
//!
//! 移植自上游 `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later）`src/metainfo/parser.rs`
//! 的普通影视词元顺序解析管线，并复用 [`crate::pinyin`]、[`crate::release_group`]、
//! [`crate::customization`]、[`crate::variant`] 与 [`crate::subtitle`]。

use std::collections::HashMap;

use fancy_regex::Captures;

use crate::customization::match_customization_with_regex;
use crate::identity::MediaType;
use crate::model::{MetaInfo, MetaKind, is_chinese};
use crate::options::ParseOptions;
use crate::patterns::{
    AUDIO_ENCODE_PATTERN, BRACKET_DOT_TITLE_RE, BRACKET_RESOURCE_RE, CRC32_BRACKET_RE, DATE_RE,
    DESCRIPTION_SPLIT_RE, DIY_RE, DIY_TITLE_RE, EFFECT_PATTERN, EPISODE_PATTERN,
    EXPLICIT_EPISODE_OVERRIDE_RE, FILE_SIZE_RE, FIRST_BRACKET_RE, FPS_PATTERN,
    NAME_MOVIE_WORDS_PATTERN, NAME_NO_CHINESE_PATTERN, NAME_NOSTRING_PATTERN, PART_PATTERN,
    RESOURCES_PIX_PATTERN, RESOURCES_PIX_PATTERN2, RESOURCES_TYPE_PATTERN, ROMAN_NUMERALS_PATTERN,
    SEASON_FULL_RE, SEASON_PATTERN, SEASON_SUFFIX_RE, SOURCE_PATTERN, SPACE_RE, TOKEN_SPLIT_RE,
    VIDEO_ENCODE_PATTERN, YEAR_RANGE_RE,
};
use crate::pinyin::is_pinyin_like;
use crate::release_group::match_release_group_with_regex;
use crate::subtitle::init_subtitle;
use crate::variant::match_content_variant;

/// 词元顺序游标。
pub(crate) struct TokenCursor {
    tokens: Vec<String>,
    index: usize,
}

impl TokenCursor {
    /// 按 MoviePilot 分词规则拆分字符串。
    pub(crate) fn new(text: &str) -> Self {
        let tokens = TOKEN_SPLIT_RE
            .split(text)
            .filter(|item| !item.is_empty())
            .flat_map(split_dot_token)
            .collect();
        Self { tokens, index: 0 }
    }

    /// 返回当前位置词元（不推进游标）。
    fn cur(&self) -> Option<String> {
        self.tokens.get(self.index).cloned()
    }

    /// 返回上一个已处理词元。
    fn prev(&self) -> Option<String> {
        self.index
            .checked_sub(2)
            .and_then(|index| self.tokens.get(index))
            .cloned()
    }

    /// 取出当前位置词元并将游标前进一步。
    fn get_next(&mut self) -> Option<String> {
        let token = self.cur();
        if token.is_some() {
            self.index += 1;
        }
        token
    }

    /// 预读当前位置之后的下一个词元。
    fn peek(&self) -> Option<String> {
        self.tokens.get(self.index + 1).cloned()
    }
}

/// 拆分点号词元（保留整词命中音频编码正则的词元）。
fn split_dot_token(token: &str) -> Vec<String> {
    if AUDIO_ENCODE_PATTERN.is_match(token) {
        return vec![token.to_string()];
    }
    token
        .split('.')
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

/// 普通影视词元顺序解析时的上一词元分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VideoTokenKind {
    EnglishName,
    ChineseName,
    NameSeasonWord,
    Part,
    Year,
    Pix,
    Season,
    SeasonMarker,
    Episode,
    EpisodeMarker,
    Source,
    Effect,
    VideoEncode,
    VideoBit,
    AudioEncode,
    Fps,
}

/// 普通影视词元顺序解析期间的瞬态状态。
#[derive(Default)]
struct VideoState {
    sources: Vec<String>,
    effects: Vec<String>,
    token_index: usize,
    stop_name: bool,
    stop_cn_name: bool,
    last_token: String,
    last_kind: Option<VideoTokenKind>,
    pending_name: String,
    /// 当前起始集号是否由 2-3 位裸数字启发式猜测得出，供后续显式季集覆盖。
    bare_digit_episode: bool,
}

impl VideoState {
    fn advance(&mut self) {
        self.token_index += 1;
    }

    fn remember(&mut self, kind: VideoTokenKind, token: Option<String>) {
        self.last_kind = Some(kind);
        if let Some(token) = token {
            self.last_token = token;
        }
    }
}

/// 解析普通影视标题。
pub(crate) fn parse_video(
    title: &str,
    subtitle: Option<&str>,
    isfile: bool,
    options: &ParseOptions,
) -> MetaInfo {
    let mut meta = MetaInfo::new(MetaKind::Video, title, subtitle, isfile);
    if title.is_empty() {
        return meta;
    }
    let original_title = title.to_string();

    if isfile && title.chars().all(|ch| ch.is_ascii_digit()) && title.len() < 5 {
        meta.begin_episode = title.parse::<i64>().ok();
        meta.total_episode = 1;
        meta.media_type = MediaType::Tv;
        return meta;
    }
    if let Some(cap) = SEASON_FULL_RE.captures(title) {
        meta.media_type = MediaType::Tv;
        meta.begin_season = cap
            .get(1)
            .and_then(|item| item.as_str().parse::<i64>().ok());
        if meta.begin_season.is_some() {
            meta.total_season = 1;
        }
        return meta;
    }

    let working_title = preprocess_video_title(title);
    let mut state = VideoState::default();
    let mut tokens = TokenCursor::new(&working_title);
    while let Some(current) = tokens.get_next() {
        state.advance();
        parse_video_token(
            &mut meta,
            &mut state,
            &current,
            &mut tokens,
            isfile,
            options,
        );
    }

    finalize_video_meta(&mut meta, &mut state, &original_title, subtitle, options);
    meta
}

/// 预处理普通影视标题：剥离首段无关方括号、年份区间、文件大小、日期和 CRC32 校验码。
fn preprocess_video_title(title: &str) -> String {
    let mut working = title.to_string();
    if let Some(cap) = FIRST_BRACKET_RE.captures(&working)
        && let Some(content) = cap.get(1)
    {
        let end = cap.get(0).map_or(0, |item| item.end());
        if BRACKET_DOT_TITLE_RE.is_match(content.as_str())
            && BRACKET_RESOURCE_RE.is_match(content.as_str())
        {
            working = format!("{}{}", content.as_str(), &working[end..]);
        } else {
            working = working[end..].to_string();
        }
    }
    working = YEAR_RANGE_RE.replace_all(&working, "$1$2").to_string();
    working = strip_file_size(&working);
    working = DATE_RE.replace_all(&working, "").to_string();
    strip_crc32_checksum(&working)
}

/// 完成普通影视识别的收尾整理：特效/片源汇总、副标题季集、名称规范化与制作组/占位符/变体匹配。
fn finalize_video_meta(
    meta: &mut MetaInfo,
    state: &mut VideoState,
    original_title: &str,
    subtitle: Option<&str>,
    options: &ParseOptions,
) {
    if !state.effects.is_empty() {
        state.effects.reverse();
        meta.resource_effect = Some(state.effects.join(" "));
    }
    if !state.sources.is_empty() {
        meta.resource_type = Some(state.sources.join(" "));
    }
    if meta
        .resource_type
        .as_deref()
        .is_some_and(|value| value.contains("BluRay"))
        && (subtitle.is_some_and(|value| DIY_RE.is_match(value))
            || DIY_TITLE_RE.is_match(original_title))
    {
        meta.resource_type = meta
            .resource_type
            .as_ref()
            .map(|value| format!("{value} DIY"));
    }

    let org_string = meta.org_string.clone().unwrap_or_default();
    init_subtitle(meta, &org_string);
    if !meta.subtitle_flag
        && let Some(sub) = subtitle
    {
        init_subtitle(meta, sub);
    }

    let cn_name = meta.cn_name.take();
    meta.cn_name = fix_video_name(meta, cn_name);
    let en_name = meta.en_name.take();
    meta.en_name = fix_video_name(meta, en_name).map(|name| to_title_case(&name));
    if meta
        .part
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("PART"))
    {
        meta.part = None;
    }

    if meta.cn_name.is_none()
        && let Some(en_name) = meta.en_name.as_deref()
        && let Some(sub) = subtitle
        && is_pinyin_like(en_name)
        && let Some(cn_name) = get_title_from_description(sub)
        && cn_name.chars().count() == en_name.split_whitespace().count()
    {
        meta.cn_name = Some(cn_name);
    }

    meta.resource_team =
        match_release_group_with_regex(original_title, options.release_group_regex.as_ref());
    meta.customization =
        match_customization_with_regex(original_title, options.customization_regex.as_ref(), "@");
    meta.content_variant =
        match_content_variant(original_title, options.content_variant_rules.as_ref());
    if meta.video_bit.is_none() {
        meta.video_bit =
            MetaInfo::extract_video_bit(meta.video_encode.as_deref().unwrap_or_default());
    }
}

/// 按固定优先级处理单个词元，首个命中的阶段终止后续识别。
fn parse_video_token(
    meta: &mut MetaInfo,
    state: &mut VideoState,
    token: &str,
    tokens: &mut TokenCursor,
    isfile: bool,
    options: &ParseOptions,
) {
    if is_crc32_token(token) {
        state.stop_name = true;
        return;
    }
    if init_part(meta, state, token, tokens)
        || init_name(meta, state, token, tokens)
        || init_year(meta, state, token)
        || init_resource_pix(meta, state, token)
        || init_season(meta, state, token, isfile)
        || init_episode(meta, state, token, isfile)
        || init_resource_type(meta, state, token)
        || init_web_source(meta, state, token, tokens, &options.streaming_platforms)
        || init_video_encode(meta, state, token)
        || init_video_bit(meta, state, token)
        || init_audio_encode(meta, state, token)
    {
        return;
    }
    init_fps(meta, state, token);
}

/// 判断前导零词元是否为片名组成部分（如 `Show 0 S01E01`）。
fn is_zero_title_token(token: &str, tokens: &TokenCursor) -> bool {
    if token != "0" {
        return false;
    }
    if tokens
        .prev()
        .is_some_and(|previous| previous.chars().all(|ch| ch.is_ascii_digit()))
    {
        return false;
    }
    tokens.cur().is_some_and(|next| {
        SEASON_PATTERN.is_match(&next)
            || EPISODE_PATTERN.is_match(&next)
            || (next.len() == 4 && next.chars().all(|ch| ch.is_ascii_digit()))
    })
}

/// 将暂存的 4 位待定数字/名称冲刷至英文名。
fn flush_pending_name(meta: &mut MetaInfo, state: &mut VideoState) {
    if state.pending_name.is_empty() {
        return;
    }
    if meta.cn_name.is_none() {
        if meta.en_name.is_none() {
            meta.en_name = Some(state.pending_name.clone());
        } else if Some(state.pending_name.as_str()) != meta.year.as_deref() {
            meta.en_name = Some(format!(
                "{} {}",
                meta.en_name.as_deref().unwrap_or_default(),
                state.pending_name
            ));
        }
        state.remember(VideoTokenKind::EnglishName, None);
    }
    state.pending_name.clear();
}

/// 处理普通影视标题名称词元。
fn init_name(
    meta: &mut MetaInfo,
    state: &mut VideoState,
    token: &str,
    tokens: &TokenCursor,
) -> bool {
    if token.is_empty() {
        return false;
    }
    flush_pending_name(meta, state);
    if state.stop_name {
        return false;
    }
    if token.eq_ignore_ascii_case("AKA") {
        state.stop_name = true;
        return true;
    }
    if ["共", "第", "季", "集", "话", "話", "期"].contains(&token) {
        state.remember(VideoTokenKind::NameSeasonWord, None);
        return false;
    }
    if is_chinese(token) {
        append_chinese_name(meta, state, token);
        return false;
    }
    let is_roman_digit =
        token.chars().any(|ch| "MDCLXVI".contains(ch)) && ROMAN_NUMERALS_PATTERN.is_match(token);
    if token.chars().all(|ch| ch.is_ascii_digit()) || is_roman_digit {
        return handle_numeric_name_token(meta, state, token, tokens, is_roman_digit);
    }
    if SEASON_PATTERN.is_match(token) {
        if meta
            .en_name
            .as_deref()
            .is_some_and(|value| SEASON_SUFFIX_RE.is_match(value))
        {
            meta.en_name = Some(format!("{} ", meta.en_name.as_deref().unwrap_or_default()));
        }
        state.stop_name = true;
    } else if EPISODE_PATTERN.is_match(token)
        || RESOURCES_TYPE_PATTERN.is_match(token)
        || RESOURCES_PIX_PATTERN.is_match(token)
    {
        state.stop_name = true;
    } else {
        if let Some(name) = meta.en_name.as_mut() {
            name.push(' ');
            name.push_str(token);
        } else {
            meta.en_name = Some(token.to_string());
        }
        state.remember(VideoTokenKind::EnglishName, None);
    }
    false
}

/// 追加中文名片段。
fn append_chinese_name(meta: &mut MetaInfo, state: &mut VideoState, token: &str) {
    state.remember(VideoTokenKind::ChineseName, None);
    if meta.cn_name.is_none() {
        meta.cn_name = Some(token.to_string());
    } else if !state.stop_cn_name {
        if NAME_MOVIE_WORDS_PATTERN.is_match(token)
            || (!NAME_NO_CHINESE_PATTERN.is_match(token)
                && !["共", "第", "季", "集", "话", "話", "期"]
                    .iter()
                    .any(|word| token.contains(word)))
        {
            meta.cn_name = Some(format!(
                "{} {token}",
                meta.cn_name.as_deref().unwrap_or_default()
            ));
        }
        state.stop_cn_name = true;
    }
}

/// 处理标题中的纯数字与罗马数字词元。
fn handle_numeric_name_token(
    meta: &mut MetaInfo,
    state: &mut VideoState,
    token: &str,
    tokens: &TokenCursor,
    is_roman_digit: bool,
) -> bool {
    if state.last_kind == Some(VideoTokenKind::NameSeasonWord) {
        return false;
    }
    if meta.name_opt().is_some() {
        if token.starts_with('0') && !is_zero_title_token(token, tokens) {
            return false;
        }
        let is_ascii_digits = token.chars().all(|ch| ch.is_ascii_digit());
        if is_ascii_digits
            && state.last_kind == Some(VideoTokenKind::ChineseName)
            && token.parse::<i64>().is_ok_and(|value| value < 1900)
        {
            return false;
        }
        if (is_ascii_digits && token.len() < 4) || is_roman_digit {
            if state.last_kind == Some(VideoTokenKind::ChineseName) {
                meta.cn_name = Some(format!(
                    "{} {token}",
                    meta.cn_name.as_deref().unwrap_or_default()
                ));
            } else if state.last_kind == Some(VideoTokenKind::EnglishName) {
                meta.en_name = Some(format!(
                    "{} {token}",
                    meta.en_name.as_deref().unwrap_or_default()
                ));
            }
            return true;
        }
        if token.len() == 4 && state.pending_name.is_empty() {
            state.pending_name = token.to_string();
        }
    } else if state.pending_name.is_empty() {
        state.pending_name = token.to_string();
    }
    false
}

/// 识别 `Part`/`CD`/`DVD`/`Disk`/`Disc` 等分段。
fn init_part(
    meta: &mut MetaInfo,
    state: &mut VideoState,
    token: &str,
    tokens: &mut TokenCursor,
) -> bool {
    if meta.name_opt().is_none() {
        return false;
    }
    if meta.year.is_none()
        && meta.begin_season.is_none()
        && meta.begin_episode.is_none()
        && meta.resource_pix.is_none()
        && meta.resource_type.is_none()
    {
        return false;
    }
    if let Some(cap) = PART_PATTERN.captures(token) {
        if meta.part.is_none() {
            meta.part = cap.get(1).map(|item| item.as_str().to_string());
        }
        if let Some(next_value) = tokens.cur() {
            let next_upper = next_value.to_uppercase();
            if (next_value.chars().all(|ch| ch.is_ascii_digit())
                && (next_value.len() == 1
                    || (next_value.len() == 2 && next_value.starts_with('0'))))
                || ["A", "B", "C", "I", "II", "III"].contains(&next_upper.as_str())
            {
                meta.part = Some(format!(
                    "{}{next_value}",
                    meta.part.as_deref().unwrap_or_default()
                ));
                tokens.get_next();
            }
        }
        state.remember(VideoTokenKind::Part, None);
        return true;
    }
    false
}

/// 识别 4 位年份。
fn init_year(meta: &mut MetaInfo, state: &mut VideoState, token: &str) -> bool {
    if meta.name_opt().is_none() || !token.chars().all(|ch| ch.is_ascii_digit()) || token.len() != 4
    {
        return false;
    }
    let Some(year) = token
        .parse::<i64>()
        .ok()
        .filter(|value| *value > 1900 && *value < 2050)
    else {
        return false;
    };
    if let Some(existing) = meta.year.clone() {
        if let Some(en_name) = meta.en_name.as_mut() {
            *en_name = format!("{} {existing}", en_name.trim());
        } else if let Some(cn_name) = meta.cn_name.as_mut() {
            *cn_name = format!("{cn_name} {existing}");
        }
    } else if meta
        .en_name
        .as_deref()
        .is_some_and(|value| SEASON_SUFFIX_RE.is_match(value))
    {
        meta.en_name = Some(format!("{} ", meta.en_name.as_deref().unwrap_or_default()));
    }
    meta.year = Some(year.to_string());
    state.remember(VideoTokenKind::Year, None);
    state.stop_name = true;
    true
}

/// 识别分辨率。
fn init_resource_pix(meta: &mut MetaInfo, state: &mut VideoState, token: &str) -> bool {
    if meta.name_opt().is_none() {
        return false;
    }
    if let Some(cap) = RESOURCES_PIX_PATTERN.captures(token) {
        state.remember(VideoTokenKind::Pix, None);
        state.stop_name = true;
        if meta.resource_pix.is_none() {
            let value = cap
                .get(1)
                .or_else(|| cap.get(2))
                .map(|item| item.as_str().to_lowercase());
            meta.resource_pix = value.map(|mut item| {
                if item.chars().all(|ch| ch.is_ascii_digit()) && !item.ends_with(['k', 'p', 'i']) {
                    item.push('p');
                }
                item
            });
        }
        true
    } else if let Some(cap) = RESOURCES_PIX_PATTERN2.captures(token) {
        state.remember(VideoTokenKind::Pix, None);
        state.stop_name = true;
        if meta.resource_pix.is_none() {
            meta.resource_pix = cap.get(1).map(|item| item.as_str().to_lowercase());
        }
        true
    } else {
        false
    }
}

/// 识别季。
fn init_season(meta: &mut MetaInfo, state: &mut VideoState, token: &str, isfile: bool) -> bool {
    let mut captures = SEASON_PATTERN.captures_iter(token).peekable();
    if captures.peek().is_some() {
        state.remember(VideoTokenKind::Season, None);
        meta.media_type = MediaType::Tv;
        state.stop_name = true;
        for cap in captures {
            let value = (1..=3).find_map(|index| {
                cap.get(index)
                    .and_then(|item| item.as_str().parse::<i64>().ok())
            });
            if let Some(season) = value {
                if meta.begin_season.is_none() {
                    meta.begin_season = Some(season);
                    meta.total_season = 1;
                } else if season > meta.begin_season.unwrap_or_default() {
                    meta.end_season = Some(season);
                    meta.total_season = season - meta.begin_season.unwrap_or_default() + 1;
                    if isfile && meta.total_season > 1 {
                        meta.end_season = None;
                        meta.total_season = 1;
                    }
                }
            }
        }
        false
    } else if token.chars().all(|ch| ch.is_ascii_digit()) {
        if state.last_kind == Some(VideoTokenKind::SeasonMarker)
            && meta.begin_season.is_none()
            && token.len() < 3
        {
            meta.begin_season = token.parse::<i64>().ok();
            meta.total_season = 1;
            state.remember(VideoTokenKind::Season, None);
            state.stop_name = true;
            meta.media_type = MediaType::Tv;
            true
        } else {
            false
        }
    } else if token.eq_ignore_ascii_case("SEASON") && meta.begin_season.is_none() {
        state.remember(VideoTokenKind::SeasonMarker, None);
        false
    } else if meta.media_type == MediaType::Tv && meta.begin_season.is_none() {
        meta.begin_season = Some(1);
        false
    } else {
        false
    }
}

/// 识别集。
fn init_episode(meta: &mut MetaInfo, state: &mut VideoState, token: &str, isfile: bool) -> bool {
    if is_crc32_token(token) {
        return false;
    }
    let mut captures = EPISODE_PATTERN.captures_iter(token).peekable();
    if captures.peek().is_some() {
        state.remember(VideoTokenKind::Episode, None);
        state.stop_name = true;
        meta.media_type = MediaType::Tv;
        // 仅当后续词元完整匹配显式季集格式时，才覆盖此前由片名裸数字启发式暂猜的集号。
        if state.bare_digit_episode && EXPLICIT_EPISODE_OVERRIDE_RE.is_match(token) {
            meta.begin_episode = None;
            meta.end_episode = None;
            meta.total_episode = 0;
            state.bare_digit_episode = false;
        }
        for cap in captures {
            let value = (1..=4).find_map(|index| {
                cap.get(index)
                    .and_then(|item| item.as_str().parse::<i64>().ok())
            });
            if let Some(episode) = value {
                if meta.begin_episode.is_none() {
                    meta.begin_episode = Some(episode);
                    meta.total_episode = 1;
                } else if episode > meta.begin_episode.unwrap_or_default() {
                    meta.end_episode = Some(episode);
                    meta.total_episode = episode - meta.begin_episode.unwrap_or_default() + 1;
                    if isfile && meta.total_episode > 2 {
                        meta.end_episode = None;
                        meta.total_episode = 1;
                    }
                }
            }
        }
        true
    } else if token.chars().all(|ch| ch.is_ascii_digit()) {
        handle_numeric_episode_token(meta, state, token, isfile)
    } else if token.eq_ignore_ascii_case("EPISODE") {
        state.remember(VideoTokenKind::EpisodeMarker, None);
        false
    } else {
        false
    }
}

/// 处理纯数字集号词元（含结束集、2-3 位裸数字猜测与 `EPISODE` 后继数字）。
fn handle_numeric_episode_token(
    meta: &mut MetaInfo,
    state: &mut VideoState,
    token: &str,
    isfile: bool,
) -> bool {
    let value = token.parse::<i64>().ok();
    if meta.begin_episode.is_some()
        && meta.end_episode.is_none()
        && token.len() < 5
        && value.unwrap_or_default() > meta.begin_episode.unwrap_or_default()
        && state.last_kind == Some(VideoTokenKind::Episode)
    {
        meta.end_episode = value;
        meta.total_episode =
            meta.end_episode.unwrap_or_default() - meta.begin_episode.unwrap_or_default() + 1;
        if isfile && meta.total_episode > 2 {
            meta.end_episode = None;
            meta.total_episode = 1;
        }
        meta.media_type = MediaType::Tv;
        true
    } else if meta.begin_episode.is_none()
        && token.len() > 1
        && token.len() < 4
        && state.last_kind != Some(VideoTokenKind::Year)
        && state.last_kind != Some(VideoTokenKind::VideoEncode)
        && token != state.pending_name
    {
        meta.begin_episode = value;
        meta.total_episode = 1;
        state.bare_digit_episode = true;
        state.remember(VideoTokenKind::Episode, None);
        state.stop_name = true;
        meta.media_type = MediaType::Tv;
        true
    } else if state.last_kind == Some(VideoTokenKind::EpisodeMarker)
        && meta.begin_episode.is_none()
        && token.len() < 5
    {
        meta.begin_episode = value;
        meta.total_episode = 1;
        state.bare_digit_episode = false;
        state.remember(VideoTokenKind::Episode, None);
        state.stop_name = true;
        meta.media_type = MediaType::Tv;
        true
    } else {
        false
    }
}

/// 按出现顺序追加片源标记并忽略大小写重复项。
fn append_resource_source(state: &mut VideoState, source: &str) {
    let source_name = match source.to_uppercase().as_str() {
        "BLURAY" => "BluRay",
        "HDTV" => "HDTV",
        "UHDTV" => "UHDTV",
        "HDDVD" => "HDDVD",
        "WEBRIP" => "WEBRip",
        "DVDRIP" => "DVDRip",
        "BDRIP" => "BDRIP",
        "BLU" => "BLU",
        "WEB" => "WEB",
        "BD" => "BD",
        "HDRIP" => "HDRip",
        "REMUX" => "REMUX",
        "UHD" => "UHD",
        "WEBDL" | "WEB-DL" => "WEB-DL",
        _ => source,
    };
    if !state
        .sources
        .iter()
        .any(|item| item.eq_ignore_ascii_case(source_name))
    {
        state.sources.push(source_name.to_string());
    }
}

/// 将拆分的片源前缀替换为完整规范名称。
fn replace_last_resource_source(state: &mut VideoState, source: &str, replacement: &str) {
    if state
        .sources
        .last()
        .is_some_and(|item| item.eq_ignore_ascii_case(source))
    {
        state.sources.pop();
    }
    append_resource_source(state, replacement);
}

/// 识别片源和特效。
fn init_resource_type(meta: &mut MetaInfo, state: &mut VideoState, token: &str) -> bool {
    if meta.name_opt().is_none() {
        return false;
    }
    let upper = token.to_uppercase();
    if upper == "DL" && state.last_kind == Some(VideoTokenKind::Source) && state.last_token == "WEB"
    {
        replace_last_resource_source(state, "WEB", "WEB-DL");
        return true;
    }
    if upper == "RAY"
        && state.last_kind == Some(VideoTokenKind::Source)
        && state.last_token == "BLU"
    {
        replace_last_resource_source(state, "BLU", "BluRay");
        return true;
    }
    if upper == "WEBDL" {
        append_resource_source(state, "WEB-DL");
        return true;
    }
    if let Some(cap) = SOURCE_PATTERN.captures(token) {
        state.stop_name = true;
        if let Some(source) = cap.get(1).map(|item| item.as_str()) {
            append_resource_source(state, source);
            state.remember(VideoTokenKind::Source, Some(source.to_uppercase()));
        } else {
            state.remember(VideoTokenKind::Source, None);
        }
        true
    } else if let Some(cap) = EFFECT_PATTERN.captures(token) {
        state.stop_name = true;
        if let Some(effect) = cap.get(1).map(|item| item.as_str().to_string()) {
            if !state.effects.contains(&effect) {
                state.effects.push(effect.clone());
            }
            state.remember(VideoTokenKind::Effect, Some(effect.to_uppercase()));
        } else {
            state.remember(VideoTokenKind::Effect, None);
        }
        true
    } else {
        false
    }
}

/// 识别流媒体平台。
fn init_web_source(
    meta: &mut MetaInfo,
    state: &mut VideoState,
    token: &str,
    tokens: &mut TokenCursor,
    streaming_platforms: &HashMap<String, String>,
) -> bool {
    if meta.name_opt().is_none() {
        return false;
    }
    let mut platform_name = streaming_platforms.get(&token.to_uppercase()).cloned();
    let mut query_range = 1usize;
    let prev_token = state
        .token_index
        .checked_sub(2)
        .and_then(|idx| tokens.tokens.get(idx))
        .cloned();
    let next_token = tokens.peek();
    if platform_name.is_none() {
        'outer: for (adjacent, is_next) in [(prev_token, false), (next_token, true)] {
            let Some(adjacent) = adjacent else {
                continue;
            };
            for separator in [" ", "-"] {
                let combined = if is_next {
                    format!("{token}{separator}{adjacent}")
                } else {
                    format!("{adjacent}{separator}{token}")
                };
                if let Some(name) = streaming_platforms.get(&combined.to_uppercase()) {
                    platform_name = Some(name.clone());
                    query_range = 2;
                    if is_next {
                        tokens.get_next();
                    }
                    break 'outer;
                }
            }
        }
    }
    let Some(platform_name) = platform_name else {
        return false;
    };
    let match_start = state.token_index.saturating_sub(query_range);
    let match_end = state.token_index.saturating_sub(1);
    let start = match_start.saturating_sub(query_range);
    let end = usize::min(tokens.tokens.len(), match_end + 1 + query_range);
    let web_tokens = ["WEB", "DL", "WEBDL", "WEBRIP"];
    if tokens.tokens[start..end]
        .iter()
        .any(|item| web_tokens.contains(&item.to_uppercase().as_str()))
    {
        meta.web_source = Some(platform_name);
        true
    } else {
        false
    }
}

/// 识别视频编码。
fn init_video_encode(meta: &mut MetaInfo, state: &mut VideoState, token: &str) -> bool {
    if meta.name_opt().is_none()
        || (meta.year.is_none()
            && meta.resource_pix.is_none()
            && meta.resource_type.is_none()
            && meta.begin_season.is_none()
            && meta.begin_episode.is_none())
    {
        return false;
    }
    if let Some(cap) = VIDEO_ENCODE_PATTERN.captures(token) {
        state.stop_name = true;
        if meta.video_encode.is_none() {
            let value = cap
                .get(2)
                .map(|item| item.as_str().to_uppercase())
                .or_else(|| cap.get(3).map(|item| item.as_str().to_lowercase()))
                .or_else(|| cap.get(1).map(|item| item.as_str().to_uppercase()));
            meta.video_encode.clone_from(&value);
            state.remember(VideoTokenKind::VideoEncode, Some(value.unwrap_or_default()));
        } else if meta.video_encode.as_deref() == Some("10bit") {
            if let Some(value) = cap.get(1).map(|item| item.as_str().to_uppercase()) {
                meta.video_encode = Some(format!("{value} 10bit"));
                state.remember(VideoTokenKind::VideoEncode, Some(value));
            }
        } else {
            state.remember(VideoTokenKind::VideoEncode, None);
        }
        true
    } else if ["H", "X"].contains(&token.to_uppercase().as_str()) {
        state.stop_name = true;
        let last_token = if token.eq_ignore_ascii_case("H") {
            token.to_uppercase()
        } else {
            token.to_lowercase()
        };
        state.remember(VideoTokenKind::VideoEncode, Some(last_token));
        true
    } else if state.last_kind == Some(VideoTokenKind::VideoEncode)
        && ((["264", "265"].contains(&token) && ["H", "X"].contains(&state.last_token.as_str()))
            || (token.chars().all(|ch| ch.is_ascii_digit())
                && ["VC", "MPEG"].contains(&state.last_token.as_str())))
    {
        meta.video_encode = Some(format!("{}{token}", state.last_token));
        false
    } else if token.eq_ignore_ascii_case("10BIT") {
        state.remember(VideoTokenKind::VideoEncode, None);
        meta.video_encode = Some(if let Some(existing) = meta.video_encode.as_ref() {
            format!("{existing} 10bit")
        } else {
            "10bit".to_string()
        });
        false
    } else {
        false
    }
}

/// 识别视频位深。
fn init_video_bit(meta: &mut MetaInfo, state: &mut VideoState, token: &str) -> bool {
    if meta.name_opt().is_none()
        || (meta.year.is_none()
            && meta.resource_pix.is_none()
            && meta.resource_type.is_none()
            && meta.begin_season.is_none()
            && meta.begin_episode.is_none())
    {
        return false;
    }
    if let Some(bit) = MetaInfo::extract_video_bit(token) {
        state.stop_name = true;
        state.remember(VideoTokenKind::VideoBit, None);
        if meta.video_bit.is_none() {
            meta.video_bit = Some(bit);
        }
        true
    } else {
        false
    }
}

/// 识别音频编码。
fn init_audio_encode(meta: &mut MetaInfo, state: &mut VideoState, token: &str) -> bool {
    if meta.name_opt().is_none()
        || (meta.year.is_none()
            && meta.resource_pix.is_none()
            && meta.resource_type.is_none()
            && meta.begin_season.is_none()
            && meta.begin_episode.is_none())
    {
        return false;
    }
    if let Some(cap) = AUDIO_ENCODE_PATTERN.captures(token) {
        state.stop_name = true;
        let matched = cap.get(1).map(|item| item.as_str()).unwrap_or_default();
        state.remember(VideoTokenKind::AudioEncode, Some(matched.to_uppercase()));
        if meta.audio_encode.is_none() {
            meta.audio_encode = cap.get(1).map(|item| item.as_str().to_string());
        } else if meta
            .audio_encode
            .as_deref()
            .is_some_and(|item| item.eq_ignore_ascii_case("DTS"))
        {
            meta.audio_encode = Some(format!(
                "{}-{matched}",
                meta.audio_encode.as_deref().unwrap_or_default()
            ));
        } else {
            meta.audio_encode = Some(format!(
                "{} {matched}",
                meta.audio_encode.as_deref().unwrap_or_default()
            ));
        }
        true
    } else if token.chars().all(|ch| ch.is_ascii_digit())
        && state.last_kind == Some(VideoTokenKind::AudioEncode)
    {
        if let Some(audio) = meta.audio_encode.clone() {
            meta.audio_encode = Some(if state.last_token.chars().all(|ch| ch.is_ascii_digit()) {
                format!("{audio}.{token}")
            } else if audio.chars().last().is_some_and(|ch| ch.is_ascii_digit()) {
                let (prefix, suffix) = audio.split_at(audio.len() - 1);
                format!("{prefix} {suffix}.{token}")
            } else {
                format!("{audio} {token}")
            });
        }
        state.last_token = token.to_string();
        false
    } else if token == "7³" && state.last_kind == Some(VideoTokenKind::AudioEncode) {
        if let Some(audio) = meta.audio_encode.clone() {
            meta.audio_encode = Some(format!("{audio} {token}"));
        }
        state.last_token = token.to_string();
        false
    } else {
        false
    }
}

/// 识别帧率。
fn init_fps(meta: &mut MetaInfo, state: &mut VideoState, token: &str) -> bool {
    if meta.name_opt().is_none() {
        return false;
    }
    if let Some(cap) = FPS_PATTERN.captures(token) {
        state.stop_name = true;
        state.remember(VideoTokenKind::Fps, None);
        if let Some(value) = cap
            .get(1)
            .and_then(|item| item.as_str().parse::<i64>().ok())
        {
            meta.fps = Some(value);
            state.last_token = format!("{value}FPS");
        }
        true
    } else {
        false
    }
}

/// 规范化普通影视名称，移除非标题噪声并将孤立短数字回退为集号。
fn fix_video_name(meta: &mut MetaInfo, name: Option<String>) -> Option<String> {
    let name = name?;
    let cleaned = NAME_NOSTRING_PATTERN.replace_all(&name, "");
    let cleaned = SPACE_RE.replace_all(cleaned.trim(), " ").to_string();
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.chars().all(|ch| ch.is_ascii_digit())
        && cleaned.parse::<i64>().is_ok_and(|value| value < 1800)
        && meta.year.is_none()
        && meta.begin_season.is_none()
        && meta.resource_pix.is_none()
        && meta.resource_type.is_none()
        && meta.audio_encode.is_none()
        && meta.video_encode.is_none()
    {
        let episode = cleaned.parse::<i64>().ok();
        if meta.begin_episode.is_none() {
            meta.begin_episode = episode;
            return None;
        }
        if episode.is_some_and(|value| meta.is_in_episode(value)) && meta.begin_season.is_none() {
            return None;
        }
    }
    Some(cleaned)
}

/// 从描述文本首段提取中文片名。
fn get_title_from_description(description: &str) -> Option<String> {
    DESCRIPTION_SPLIT_RE
        .split(description)
        .next()
        .filter(|value| is_chinese(value))
        .map(str::to_string)
}

/// 删除文件大小片段。
pub(crate) fn strip_file_size(value: &str) -> String {
    FILE_SIZE_RE.replace_all(value, "").to_string()
}

/// 判断词元是否为同时包含数字与十六进制字母的 8 位 CRC32 校验码。
pub(crate) fn is_crc32_token(token: &str) -> bool {
    token.len() == 8
        && token.chars().all(|ch| ch.is_ascii_hexdigit())
        && token.chars().any(|ch| ch.is_ascii_digit())
        && token.chars().any(|ch| ch.is_ascii_alphabetic())
}

/// 剥离括号内的 8 位十六进制 CRC32 校验码，保留纯数字日期与正常片名。
fn strip_crc32_checksum(value: &str) -> String {
    CRC32_BRACKET_RE
        .replace_all(value, |caps: &Captures<'_>| {
            let checksum = caps
                .get(1)
                .or_else(|| caps.get(2))
                .or_else(|| caps.get(3))
                .map(|item| item.as_str())
                .unwrap_or_default();
            if is_crc32_token(checksum) {
                String::new()
            } else {
                caps.get(0)
                    .map(|item| item.as_str().to_string())
                    .unwrap_or_default()
            }
        })
        .to_string()
}

/// 标题大小写格式化，对齐 Python `str.title` 的主要行为。
pub(crate) fn to_title_case(value: &str) -> String {
    let mut result = String::new();
    let mut new_word = true;
    for ch in value.chars() {
        if ch.is_alphanumeric() {
            if new_word {
                result.extend(ch.to_uppercase());
            } else {
                result.extend(ch.to_lowercase());
            }
            new_word = false;
        } else {
            result.push(ch);
            new_word = true;
        }
    }
    result
}
