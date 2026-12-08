//! 动漫标题解析器（对应 `MetaAnime` 分支）。
//!
//! 移植自上游 `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later）`src/metainfo/parser.rs`
//! 的动漫解析与 `anitomy-pure` 后处理逻辑。

use anitomy_pure::Parser;
use anitomy_pure::elements::{Category, Elements};

use crate::cn2an::is_chinese_char;
use crate::customization::match_customization_with_regex;
use crate::identity::MediaType;
use crate::model::{MetaInfo, MetaKind, is_all_chinese, is_chinese};
use crate::options::ParseOptions;
use crate::patterns::{
    ANIME_CATEGORY_LABEL_RE, ANIME_CATEGORY_RE, ANIME_EN_CN_SEASON_RE, ANIME_NAME_NOSTRING_RE,
    ANIME_PREPARE_4K_RE, ANIME_PREPARE_BRACKET_DIGIT_RE, ANIME_PREPARE_CATEGORY_PREFIX_RE,
    ANIME_PREPARE_CUT_RE, ANIME_PREPARE_CUT_REPLACE_RE, ANIME_PREPARE_MIXED_CHINESE_RE,
    ANIME_PREPARE_TV_RE, BRACKET_CONTENT_RE, BRACKET_RESOURCE_RE, CHANNEL_AUDIO_RE,
    CHINESE_CHARS_RE, EPISODE_PATTERN, EPISODE_VERSION_SUFFIX_RE, FIRST_BRACKET_RE, FPS_PATTERN,
    KEYWORD_MEDIA_PREFIX_RE, KEYWORD_META_SUFFIX_RE, RESOURCES_PIX_PATTERN, RESOURCES_PIX_PATTERN2,
    SEASON_EPISODE_CN_RE, SEASON_PATTERN, SPACE_RE, SUBTITLE_KEYWORD_RE, TV_EPISODE_HINT_RE,
    TV_EPISODE_RANGE_HINT_RE, VIDEO_ENCODE_PATTERN,
};
use crate::release_group::match_release_group_with_regex;
use crate::subtitle::init_subtitle;
use crate::variant::match_content_variant;
use crate::video::{strip_file_size, to_title_case};

/// 解析动漫标题。
pub(crate) fn parse_anime(
    title: &str,
    subtitle: Option<&str>,
    isfile: bool,
    options: &ParseOptions,
) -> MetaInfo {
    let mut meta = MetaInfo::new(MetaKind::Anime, title, subtitle, isfile);
    if title.is_empty() {
        return meta;
    }
    let prepared = prepare_anime_title(title);
    let parsed = Parser::new(&prepared).parse().ok();
    let parsed_origin = Parser::new(title).parse().ok();
    let origin_name = parsed_origin
        .as_ref()
        .and_then(|elements| first_element(elements, Category::AnimeTitle));
    let origin_release_group = parsed_origin
        .as_ref()
        .and_then(|elements| first_element(elements, Category::ReleaseGroup));
    let matched_release_group =
        match_release_group_with_regex(title, options.release_group_regex.as_ref());
    let preferred_release_group = matched_release_group
        .clone()
        .or_else(|| preferred_leading_anime_release_group(title))
        .or_else(|| origin_release_group.clone());

    if let Some(elements) = parsed.as_ref() {
        if let Some(name) = resolve_anime_name(
            elements,
            title,
            &prepared,
            origin_name.as_deref(),
            origin_release_group.as_deref(),
            matched_release_group.as_deref(),
        ) {
            split_anime_name(&mut meta, &name, title, &prepared);
            restore_anime_slash_en_name(&mut meta, title);
        }
        finalize_anime_names(&mut meta);
        apply_anime_season_episode(&mut meta, elements, title);
        apply_anime_media_terms(&mut meta, elements, title, preferred_release_group, options);

        let org_string = meta.org_string.clone().unwrap_or_default();
        init_subtitle(&mut meta, &org_string);
        if !meta.subtitle_flag
            && let Some(sub) = subtitle
        {
            init_subtitle(&mut meta, sub);
        }
    }
    if meta.media_type == MediaType::Unknown && meta.name_opt().is_none() {
        meta.media_type = MediaType::Tv;
    }
    meta
}

/// 多阶段筛选动漫主标题，避免字幕组名、分辨率、语言或分类标签覆盖真实片名。
fn resolve_anime_name(
    elements: &Elements,
    original_title: &str,
    prepared: &str,
    origin_name: Option<&str>,
    origin_release_group: Option<&str>,
    matched_release_group: Option<&str>,
) -> Option<String> {
    let mut name = first_element(elements, Category::AnimeTitle);
    if should_replace_anime_name(name.as_deref(), origin_release_group, matched_release_group)
        && let Some(candidate) = origin_name.filter(|value| {
            !should_retry_anime_name(Some(value))
                && origin_release_group.is_none_or(|group| !value.eq_ignore_ascii_case(group))
                && matched_release_group.is_none_or(|group| !value.eq_ignore_ascii_case(group))
        })
    {
        name = Some(candidate.to_string());
    }
    if should_replace_anime_name(name.as_deref(), origin_release_group, matched_release_group)
        && let Some(candidate) = prepared_release_group_title(prepared, matched_release_group)
    {
        name = Some(candidate);
    }
    if should_replace_anime_name(name.as_deref(), origin_release_group, matched_release_group)
        && let Some(candidate) = preferred_anime_name_from_brackets(
            original_title,
            origin_release_group,
            matched_release_group,
        )
    {
        name = Some(candidate);
    }
    if should_replace_anime_name(name.as_deref(), origin_release_group, matched_release_group) {
        name = Parser::new(&format!("[ANIME]{prepared}"))
            .parse()
            .ok()
            .as_ref()
            .and_then(|res| first_element(res, Category::AnimeTitle));
    }
    if should_replace_anime_name(name.as_deref(), origin_release_group, matched_release_group) {
        name = FIRST_BRACKET_RE
            .captures(prepared)
            .and_then(|cap| cap.get(1).map(|item| item.as_str().trim().to_string()));
    }
    name
}

/// 清洗动漫中英文名。
fn finalize_anime_names(meta: &mut MetaInfo) {
    if let Some(cn_name) = meta.cn_name.take() {
        let cleaned = clean_anime_cn_name(&cn_name);
        if !cleaned.is_empty() {
            meta.cn_name = Some(cleaned);
        }
    }
    if let Some(en_name) = meta.en_name.clone() {
        let fixed = clean_anime_en_name(&en_name);
        if !fixed.is_empty() {
            meta.en_name = Some(to_title_case(&fixed));
        }
    }
}

/// 提取动漫年份、季、集与媒体类型。
fn apply_anime_season_episode(meta: &mut MetaInfo, elements: &Elements, original_title: &str) {
    if let Some(year) = first_element(elements, Category::AnimeYear)
        .filter(|value| value.chars().all(|ch| ch.is_ascii_digit()))
    {
        meta.year = Some(year);
    }
    let seasons = all_elements(elements, Category::AnimeSeason);
    if let Some((begin, end)) = range_from_values(&seasons) {
        meta.begin_season = Some(begin);
        if end == begin {
            meta.total_season = 1;
        } else {
            meta.end_season = Some(end);
            meta.total_season = end - begin + 1;
        }
        meta.media_type = MediaType::Tv;
    }
    let episodes = all_elements(elements, Category::EpisodeNumber);
    if let Some((begin, end)) = range_from_values(&episodes) {
        meta.begin_episode = Some(begin);
        if end == begin {
            meta.total_episode = 1;
        } else {
            meta.end_episode = Some(end);
            meta.total_episode = end - begin + 1;
        }
        meta.media_type = MediaType::Tv;
    }
    if let Some(episode) = tv_episode_hint(original_title) {
        meta.begin_episode = Some(episode);
        meta.end_episode = None;
        meta.total_episode = 1;
        meta.media_type = MediaType::Tv;
    }
    if let Some((begin, end)) = tv_episode_range_hint(original_title) {
        meta.begin_episode = Some(begin);
        meta.end_episode = Some(end);
        meta.total_episode = end - begin + 1;
        meta.media_type = MediaType::Tv;
    }
    if meta.media_type == MediaType::Unknown {
        let anime_type = first_element(elements, Category::AnimeType);
        if anime_type
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case("TV"))
        {
            meta.media_type = MediaType::Tv;
        } else if !first_element(elements, Category::Source)
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case("WEBRip"))
        {
            meta.media_type = MediaType::Movie;
        }
    }
}

/// 提取动漫分辨率、制作组、占位符、内容变体、音视频编码与帧率。
fn apply_anime_media_terms(
    meta: &mut MetaInfo,
    elements: &Elements,
    original_title: &str,
    preferred_release_group: Option<String>,
    options: &ParseOptions,
) {
    meta.resource_pix =
        first_element(elements, Category::VideoResolution).and_then(normalize_resource_pix);
    meta.resource_team = preferred_release_group;
    meta.customization =
        match_customization_with_regex(original_title, options.customization_regex.as_ref(), "@");
    meta.content_variant =
        match_content_variant(original_title, options.content_variant_rules.as_ref());
    meta.video_encode = first_element(elements, Category::VideoTerm);
    if meta
        .video_encode
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("HEVC"))
        && (original_title.contains("HEVC-10bit") || original_title.contains("yuv420p10"))
    {
        meta.video_encode = None;
    }
    meta.video_bit = MetaInfo::extract_video_bit(original_title)
        .or_else(|| MetaInfo::extract_video_bit(meta.video_encode.as_deref().unwrap_or_default()));
    meta.audio_encode = first_element(elements, Category::AudioTerm);
    if meta
        .audio_encode
        .as_deref()
        .is_some_and(|value| value.contains('_'))
    {
        meta.audio_encode = meta
            .audio_encode
            .as_deref()
            .and_then(|value| value.split('_').next())
            .map(str::to_string);
    }
    if meta.audio_encode.is_none() {
        meta.audio_encode = extract_channel_audio(original_title);
    }
    if let Some(value) = FPS_PATTERN
        .captures(original_title)
        .and_then(|cap| cap.get(1))
        .and_then(|item| item.as_str().parse::<i64>().ok())
    {
        meta.fps = Some(value);
    }
}

/// 从原始方括号内容中挑选最像动漫片名的候选项。
fn preferred_anime_name_from_brackets(
    title: &str,
    origin_release_group: Option<&str>,
    matched_release_group: Option<&str>,
) -> Option<String> {
    let mut best: Option<(i32, String)> = None;
    for captures in BRACKET_CONTENT_RE.captures_iter(title) {
        let Some(content) = captures.get(1).map(|item| item.as_str().trim()) else {
            continue;
        };
        if content.is_empty() || should_retry_anime_name(Some(content)) {
            continue;
        }
        let normalized = content.trim_matches(['[', ']']);
        if is_disqualified_bracket_candidate(
            normalized,
            origin_release_group,
            matched_release_group,
        ) {
            continue;
        }
        let score = score_bracket_title_candidate(normalized);
        let should_replace = best.as_ref().is_none_or(|(current_score, current_value)| {
            score > *current_score
                || (score == *current_score && normalized.len() > current_value.len())
        });
        if should_replace {
            best = Some((score, normalized.to_string()));
        }
    }
    best.map(|(_, value)| value)
}

/// 判断方括号内容是否属于编码、分辨率、发布组、字幕或分类标签。
fn is_disqualified_bracket_candidate(
    normalized: &str,
    origin_release_group: Option<&str>,
    matched_release_group: Option<&str>,
) -> bool {
    if normalized.split_whitespace().any(|part| {
        VIDEO_ENCODE_PATTERN.is_match(part) || MetaInfo::extract_video_bit(part).is_some()
    }) {
        return true;
    }
    let is_origin =
        origin_release_group.is_some_and(|value| normalized.eq_ignore_ascii_case(value));
    let is_matched =
        matched_release_group.is_some_and(|value| normalized.eq_ignore_ascii_case(value));
    if (is_origin || is_matched) && !is_likely_release_group_title(normalized) {
        return true;
    }
    if normalized.chars().all(|ch| ch.is_ascii_digit())
        || (normalized
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | ' '))
            && (RESOURCES_PIX_PATTERN.is_match(normalized)
                || RESOURCES_PIX_PATTERN2.is_match(normalized)
                || BRACKET_RESOURCE_RE.is_match(normalized)
                || SEASON_PATTERN.is_match(normalized)
                || EPISODE_PATTERN.is_match(normalized)))
    {
        return true;
    }
    is_likely_subtitle_label(normalized) || ANIME_CATEGORY_LABEL_RE.is_match(normalized)
}

/// 对候选动漫方括号标题打分。
fn score_bracket_title_candidate(normalized: &str) -> i32 {
    let mut score = 0;
    if normalized.chars().any(|ch| ch.is_ascii_alphabetic()) {
        score += 3;
    }
    if is_chinese(normalized) {
        score += 2;
    }
    if normalized.contains('/') {
        score += 4;
        if normalized
            .split('/')
            .any(|part| part.chars().any(|ch| ch.is_ascii_alphabetic()))
        {
            score += 4;
        }
    }
    if normalized.split_whitespace().count() > 1 {
        score += 1;
    }
    if normalized.len() >= 4 {
        score += 1;
    }
    score
}

/// 当 `anitomy` 将唯一标题误归为发布组时，从预处理后的首个方括号恢复标题。
fn prepared_release_group_title(
    prepared: &str,
    matched_release_group: Option<&str>,
) -> Option<String> {
    let candidate = FIRST_BRACKET_RE
        .captures(prepared)
        .and_then(|cap| cap.get(1).map(|item| item.as_str().trim().to_string()))?;
    if candidate.is_empty()
        || matched_release_group.is_some_and(|group| candidate.eq_ignore_ascii_case(group))
        || !is_likely_release_group_title(&candidate)
    {
        return None;
    }
    Some(candidate)
}

/// 动漫标题预处理，对齐 `MetaAnime` 的清洗规则。
fn prepare_anime_title(title: &str) -> String {
    if title.is_empty() {
        return title.to_string();
    }
    let mut title = title
        .replace('【', "[")
        .replace('】', "]")
        .trim()
        .to_string();
    if let Some(mat) = ANIME_PREPARE_CUT_RE.find(&title) {
        if mat.end() < title.len().saturating_sub(1) {
            title = ANIME_PREPARE_CUT_REPLACE_RE
                .replace_all(&title, "")
                .to_string();
        } else if let Some(index) = title.rfind('[') {
            title = title[..index].to_string();
        }
    }
    let first_item = title.split(']').next().unwrap_or_default();
    if !first_item.is_empty() && ANIME_CATEGORY_RE.is_match(first_item) {
        title = ANIME_PREPARE_CATEGORY_PREFIX_RE
            .replace_all(&title, "")
            .trim()
            .to_string();
    }
    title = strip_file_size(&title);
    title = ANIME_PREPARE_TV_RE.replace_all(&title, "[$1").to_string();
    title = ANIME_PREPARE_4K_RE.replace_all(&title, "2160p").to_string();
    let names = title.split(']').collect::<Vec<_>>();
    if names.len() > 1 && !title.contains("- ") {
        let mut titles = Vec::new();
        for mut name in names {
            if name.is_empty() {
                continue;
            }
            let mut left = "";
            if let Some(stripped) = name.strip_prefix('[') {
                left = "[";
                name = stripped;
            }
            if name.contains('/') {
                let parts = name.split('/').collect::<Vec<_>>();
                let picked = parts
                    .last()
                    .filter(|item| !item.trim().is_empty())
                    .unwrap_or(&parts[0])
                    .trim();
                titles.push(format!("{left}{picked}"));
            } else if !name.is_empty() {
                let mut cleaned = name.trim().to_string();
                if is_chinese(&cleaned)
                    && !is_all_chinese(&cleaned)
                    && !ANIME_PREPARE_BRACKET_DIGIT_RE.is_match(&cleaned)
                {
                    cleaned = ANIME_PREPARE_MIXED_CHINESE_RE
                        .replace_all(&cleaned, "")
                        .trim()
                        .to_string();
                    if cleaned.is_empty() || cleaned.chars().all(|ch| ch.is_ascii_digit()) {
                        continue;
                    }
                }
                if cleaned == "[" {
                    titles.push(String::new());
                } else {
                    titles.push(format!("{left}{cleaned}"));
                }
            }
        }
        return titles.join("]");
    }
    title
}

/// 判断动漫名是否需要二次解析。
fn should_retry_anime_name(name: Option<&str>) -> bool {
    let Some(name) = name else {
        return true;
    };
    ["CHS&CHT", "MP4", "GB MP4", "WEB-DL"].contains(&name) || (name.len() < 5 && !is_chinese(name))
}

/// 判断候选动漫名是否为字幕、招募或分类标签。
pub(crate) fn is_likely_subtitle_label(name: &str) -> bool {
    name.is_empty() || SUBTITLE_KEYWORD_RE.is_match(name) || ANIME_CATEGORY_LABEL_RE.is_match(name)
}

/// 判断发布组字段是否实际更像多词英文片名。
fn is_likely_release_group_title(name: &str) -> bool {
    name.split_whitespace().count() > 1
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch.is_whitespace())
        && name.chars().any(|ch| ch.is_ascii_alphabetic())
}

/// 判断当前动漫名是否命中了发布组、字幕标签或无效短词。
fn should_replace_anime_name(
    name: Option<&str>,
    origin_release_group: Option<&str>,
    matched_release_group: Option<&str>,
) -> bool {
    if should_retry_anime_name(name) {
        return true;
    }
    let Some(name) = name else {
        return true;
    };
    if is_likely_subtitle_label(name) {
        return true;
    }
    [origin_release_group, matched_release_group]
        .into_iter()
        .flatten()
        .any(|release_group| name.eq_ignore_ascii_case(release_group))
}

/// 拆分动漫中英文名。
fn split_anime_name(meta: &mut MetaInfo, name: &str, original_title: &str, prepared: &str) {
    let mut name = name.to_string();
    let mut split_flag = true;
    if name.contains('/') {
        let names = name.split('/').collect::<Vec<_>>();
        if is_chinese(names[0]) {
            let cn_name = names[0].trim();
            meta.cn_name = Some(cn_name.to_string());
            if names.len() > 1 {
                let en_name = names[1].trim();
                if should_keep_anime_cn_name(cn_name, en_name, original_title, prepared) {
                    meta.en_name = Some(en_name.to_string());
                } else {
                    meta.cn_name = None;
                    meta.en_name = Some(en_name.to_string());
                }
            }
            split_flag = false;
        } else if names.last().is_some_and(|item| is_chinese(item)) {
            let cn_name = names.last().map(|item| item.trim()).unwrap_or_default();
            meta.cn_name = Some(cn_name.to_string());
            if names.len() > 1 {
                let en_name = names[0].trim();
                if should_keep_anime_cn_name(cn_name, en_name, original_title, prepared) {
                    meta.en_name = Some(en_name.to_string());
                } else {
                    meta.cn_name = None;
                    meta.en_name = Some(en_name.to_string());
                }
            }
            split_flag = false;
        } else if let Some(last) = names.last() {
            name = (*last).to_string();
        }
    }
    if split_flag {
        split_whitespace_anime_name(meta, &name);
    }
    meta.cn_name = meta
        .cn_name
        .as_ref()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    meta.en_name = meta
        .en_name
        .as_ref()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
}

/// 按空格拆分混合中英文动漫名。
fn split_whitespace_anime_name(meta: &mut MetaInfo, name: &str) {
    let mut lastword_type = "";
    for mut word in name.split_whitespace().map(str::to_string) {
        if word.is_empty() {
            continue;
        }
        if word.ends_with(']') {
            word.pop();
        }
        if word.chars().all(|ch| ch.is_ascii_digit()) {
            if lastword_type == "cn" {
                meta.cn_name = Some(format!(
                    "{} {word}",
                    meta.cn_name.as_deref().unwrap_or_default()
                ));
            } else if lastword_type == "en" {
                meta.en_name = Some(format!(
                    "{} {word}",
                    meta.en_name.as_deref().unwrap_or_default()
                ));
            }
        } else if is_chinese(&word) {
            meta.cn_name = Some(format!(
                "{} {word}",
                meta.cn_name.as_deref().unwrap_or_default()
            ));
            lastword_type = "cn";
        } else {
            meta.en_name = Some(format!(
                "{} {word}",
                meta.en_name.as_deref().unwrap_or_default()
            ));
            lastword_type = "en";
        }
    }
}

/// 判断斜杠分隔的动漫标题是否应保留中文名。
fn should_keep_anime_cn_name(
    cn_name: &str,
    en_name: &str,
    original_title: &str,
    prepared: &str,
) -> bool {
    let cleaned_cn = clean_anime_cn_name(cn_name);
    !cn_name.is_empty()
        && !en_name.is_empty()
        && !cleaned_cn.is_empty()
        && is_all_chinese_title(&cleaned_cn)
        && en_name.chars().any(|ch| ch.is_ascii_alphabetic())
        && !contains_episode_or_release_label(&cleaned_cn)
        && !prepared_from_bracket_slash_title(original_title, prepared)
}

/// 判断预处理是否已从方括号斜杠标题中取出了右侧标题。
fn prepared_from_bracket_slash_title(original_title: &str, prepared: &str) -> bool {
    original_title.contains('[')
        && original_title.contains('/')
        && !prepared.contains('/')
        && BRACKET_CONTENT_RE
            .captures_iter(original_title)
            .filter_map(|cap| cap.get(1).map(|item| item.as_str()))
            .any(|content| content.contains('/'))
}

/// 从原始标题恢复斜杠英文片名，弥补 `anitomy` 丢失连字符的行为。
fn restore_anime_slash_en_name(meta: &mut MetaInfo, original_title: &str) {
    let Some(candidate) = slash_en_title_from_original(original_title) else {
        return;
    };
    let candidate_key = normalize_ascii_key(&candidate);
    if candidate_key.is_empty() {
        return;
    }
    let Some(en_name) = meta.en_name.as_deref() else {
        return;
    };
    if normalize_ascii_key(en_name) == candidate_key {
        meta.en_name = Some(candidate);
    }
}

/// 从含斜杠的发布名里截取斜杠后的拉丁标题片段。
fn slash_en_title_from_original(original_title: &str) -> Option<String> {
    let rest = original_title.split('/').nth(1)?.trim();
    if rest.is_empty() {
        return None;
    }
    let end = [" - ", " [", "[", "]", "("]
        .iter()
        .filter_map(|pattern| rest.find(pattern))
        .min()
        .unwrap_or(rest.len());
    let candidate = rest[..end].trim();
    candidate
        .chars()
        .any(|ch| ch.is_ascii_alphabetic())
        .then(|| candidate.to_string())
}

/// 生成忽略空格与标点的 ASCII 等价比较键。
fn normalize_ascii_key(value: &str) -> String {
    value
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect()
}

/// 判断中文标题片段是否仅含中文和常见标题标点。
fn is_all_chinese_title(value: &str) -> bool {
    value.chars().all(|ch| {
        ch.is_whitespace()
            || is_chinese_char(ch)
            || matches!(
                ch,
                '：' | ':' | '！' | '!' | '？' | '?' | '·' | '・' | '《' | '》' | '「' | '」'
            )
    })
}

/// 判断片段是否含季集、字幕或分类标签。
fn contains_episode_or_release_label(value: &str) -> bool {
    SEASON_EPISODE_CN_RE.is_match(value)
        || SUBTITLE_KEYWORD_RE.is_match(value)
        || ANIME_CATEGORY_LABEL_RE.is_match(value)
}

/// 清洗动漫英文名。
fn clean_anime_en_name(name: &str) -> String {
    let no_season = ANIME_EN_CN_SEASON_RE.replace_all(name, "").to_string();
    let no_cn = CHINESE_CHARS_RE.replace_all(&no_season, " ").to_string();
    ANIME_NAME_NOSTRING_RE
        .replace_all(&no_cn, "")
        .trim()
        .to_string()
}

/// 清洗动漫中文名。
fn clean_anime_cn_name(name: &str) -> String {
    let Some(keyword) = keyword_from_cn_name(name) else {
        return String::new();
    };
    ANIME_NAME_NOSTRING_RE
        .replace_all(&keyword, "")
        .trim()
        .to_string()
}

/// 从中文动漫名提取搜索主体关键字。
fn keyword_from_cn_name(name: &str) -> Option<String> {
    let mut content = KEYWORD_MEDIA_PREFIX_RE
        .replace_all(name, "")
        .trim()
        .to_string();
    content = KEYWORD_META_SUFFIX_RE
        .replace_all(&content, "")
        .trim()
        .to_string();
    if content.is_empty() {
        None
    } else {
        Some(SPACE_RE.replace_all(&content, " ").trim().to_string())
    }
}

/// 标准化分辨率字符串。
fn normalize_resource_pix(mut value: String) -> Option<String> {
    if value.contains(['x', 'X']) {
        value = value
            .split(['x', 'X'])
            .next_back()
            .map(|item| format!("{item}p"))
            .unwrap_or_default();
    } else {
        value = value.to_lowercase();
    }
    if value.chars().all(|ch| ch.is_ascii_digit()) {
        value.push('p');
    }
    (!value.is_empty()).then_some(value)
}

/// 从连续分类方括号中提取带连接符的首段字幕组名称。
fn preferred_leading_anime_release_group(title: &str) -> Option<String> {
    let candidate = FIRST_BRACKET_RE
        .captures(title)
        .and_then(|captures| captures.get(1))?
        .as_str()
        .trim();
    if !candidate.contains(['-', '@'])
        || !candidate.chars().any(|ch| ch.is_ascii_alphabetic())
        || !candidate
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '@'))
    {
        return None;
    }
    Some(candidate.to_string())
}

/// 从整段标题提取独立 `5.1`/`6.1`/`7.1` 声道标记。
fn extract_channel_audio(title: &str) -> Option<String> {
    CHANNEL_AUDIO_RE
        .captures(title)
        .and_then(|cap| cap.name("channel").map(|item| item.as_str().to_string()))
}

/// 从 `TV xx` 提取动漫集号。
fn tv_episode_hint(title: &str) -> Option<i64> {
    TV_EPISODE_HINT_RE
        .captures(title)
        .and_then(|cap| cap.get(1))
        .and_then(|item| item.as_str().parse::<i64>().ok())
}

/// 从 `TV xx-yy` 提取动漫集范围。
fn tv_episode_range_hint(title: &str) -> Option<(i64, i64)> {
    TV_EPISODE_RANGE_HINT_RE.captures(title).and_then(|cap| {
        let begin = cap.get(1)?.as_str().parse::<i64>().ok()?;
        let end = cap.get(2)?.as_str().parse::<i64>().ok()?;
        (end >= begin).then_some((begin, end))
    })
}

/// 从 `anitomy` 结果提取首个匹配字段。
fn first_element(elements: &Elements, category: Category) -> Option<String> {
    elements.find(category).map(|item| item.value)
}

/// 从 `anitomy` 结果提取全部匹配字段。
fn all_elements(elements: &Elements, category: Category) -> Vec<String> {
    elements
        .find_all(category)
        .unwrap_or_default()
        .into_iter()
        .map(|item| item.value)
        .collect()
}

/// 将多值季/集数字列表规整为起止范围。
fn range_from_values(values: &[String]) -> Option<(i64, i64)> {
    let nums = values
        .iter()
        .filter_map(|value| parse_episode_like_number(value))
        .collect::<Vec<_>>();
    match nums.as_slice() {
        [] => None,
        [one] => Some((*one, *one)),
        many => Some((*many.first().unwrap(), *many.last().unwrap())),
    }
}

/// 解析可能带 `v2` 等版本后缀的集号。
fn parse_episode_like_number(value: &str) -> Option<i64> {
    let stripped = EPISODE_VERSION_SUFFIX_RE.replace_all(value, "");
    stripped.parse::<i64>().ok()
}
