//! 媒体标题与路径统一识别入口（[`parse_metainfo`] / [`parse_metainfo_path`] / [`is_anime`]）。
//!
//! 串联自定义识别词展开与预处理、显式媒体身份标签提取、媒体文件扩展名判定、
//! 普通影视/动漫双分支识别、显式字段覆写、未应用识别词原名还原、
//! 日式番剧「第N期」副标题修正以及路径多级合并。

use std::path::Path;
use std::sync::Arc;

use crate::anime::parse_anime;
use crate::identity::{ExplicitMetaInfo, MediaType, find_metainfo};
use crate::model::{MetaInfo, is_all_chinese};
use crate::options::ParseOptions;
use crate::patterns::{
    ANIME_BRACKET_RE, ANIME_DASH_EPISODE_RE, ANIME_SQUARE_BRACKET_RE,
    AUXILIARY_CN_STEM_FULLMATCH_RE, DISC_FOLDER_RE, PARENT_LATIN_TITLE_RE, SEASON_EPISODE_CN_RE,
    VIDEO_SEASON_EPISODE_RE,
};
use crate::subtitle::refine_subtitle_period_episode;
use crate::video::parse_video;
use crate::words::PreparedWords;

/// 根据集数命名特征判断应路由至动漫解析器还是普通影视解析器。
///
/// 分辨率括号（如 `[1080p]`、`【2160p】`）本身不构成动漫集数证据。
#[must_use]
pub fn is_anime(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if ANIME_BRACKET_RE.is_match(name) || ANIME_DASH_EPISODE_RE.is_match(name) {
        return true;
    }
    if VIDEO_SEASON_EPISODE_RE.is_match(name) {
        return false;
    }
    ANIME_SQUARE_BRACKET_RE.is_match(name)
}

/// 根据标题和可选副标题识别完整媒体元数据（等价于 Python `MetaInfo`）。
///
/// - `custom_words` 为 `None` 或空切片时沿用 `options` 中的全局自定义识别词；
/// - `custom_words` 非空时默认覆盖全局识别词，若含 `@global` 则在首个 `@global` 处原地展开全局识别词。
#[must_use]
pub fn parse_metainfo(
    title: &str,
    subtitle: Option<&str>,
    custom_words: Option<&[String]>,
    options: &ParseOptions,
) -> MetaInfo {
    let words = options.resolve_words(custom_words);
    build_meta_info(title, subtitle, &words, options, true)
}

/// 根据文件路径识别完整媒体元数据，并依次合并父目录与祖父目录元数据（等价于 Python `MetaInfoPath`）。
#[must_use]
pub fn parse_metainfo_path(
    path: &str,
    custom_words: Option<&[String]>,
    options: &ParseOptions,
) -> MetaInfo {
    let words = options.resolve_words(custom_words);
    let path_ref = Path::new(path);
    let file_name = path_ref
        .file_name()
        .and_then(|item| item.to_str())
        .unwrap_or_default();
    let stem = path_ref
        .file_stem()
        .and_then(|item| item.to_str())
        .unwrap_or(file_name);
    let parent_name = path_ref
        .parent()
        .and_then(Path::file_name)
        .and_then(|item| item.to_str())
        .unwrap_or_default();
    let root_name = path_ref
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|item| item.to_str())
        .unwrap_or_default();

    let mut file_meta = build_meta_info(file_name, None, &words, options, true);
    let parents =
        [parent_name, root_name].map(|name| build_meta_info(name, None, &words, options, true));
    // 多碟原盘的“Disc 1”目录自己认不出剧集，上级认得出时名称与季都用上级的（官方 0550826ab）。
    let disc_of_series = file_meta.media_type == MediaType::Unknown
        && !file_meta.isfile
        && disc_number(file_name).is_some()
        && parents.iter().any(|meta| meta.media_type == MediaType::Tv);
    if disc_of_series || should_use_parent_title_for_file_stem(stem, parent_name, &file_meta) {
        clear_parsed_title_for_parent_merge(&mut file_meta);
    }
    for parent in &parents {
        if disc_of_series
            || file_meta.media_type == MediaType::Tv
            || parent.media_type != MediaType::Tv
        {
            file_meta.merge(parent);
        }
    }

    file_meta
}

/// 盘片目录名里的盘号：`Disc1`、`disk 02`、`DVD-3`、`CD_004`、`S01D02`。
#[must_use]
pub fn disc_number(name: &str) -> Option<u32> {
    let found = DISC_FOLDER_RE.captures(name)?;
    found.get(1).or_else(|| found.get(2))?.as_str().parse().ok()
}

/// 判断纯中文辅助文件名（如 `双语字幕.ass`）是否应清空文件名片名、交由含拉丁片名的父目录提供。
#[must_use]
pub fn should_use_parent_title_for_file_stem(
    stem: &str,
    parent_dir_name: &str,
    file_meta: &MetaInfo,
) -> bool {
    if !file_meta.isfile || stem.is_empty() || parent_dir_name.is_empty() {
        return false;
    }
    if file_meta.media_id.is_some() {
        return false;
    }
    if !PARENT_LATIN_TITLE_RE.is_match(parent_dir_name) {
        return false;
    }
    if !is_all_chinese(stem) || stem.chars().count() > 16 {
        return false;
    }
    if !AUXILIARY_CN_STEM_FULLMATCH_RE.is_match(stem) {
        return false;
    }
    !SEASON_EPISODE_CN_RE.is_match(stem)
}

/// 清空文件识别出的中英文名称与原始名称，让后续父目录合并接管片名。
pub fn clear_parsed_title_for_parent_merge(meta: &mut MetaInfo) {
    meta.cn_name = None;
    meta.en_name = None;
    meta.original_name = None;
}

/// 执行单次标题识别管线（预处理 → 分支解析 → 显式标签覆写 → 副标题期数修正 → 还原 `original_name`）。
fn build_meta_info(
    title: &str,
    subtitle: Option<&str>,
    words: &Arc<PreparedWords>,
    options: &ParseOptions,
    with_original_name: bool,
) -> MetaInfo {
    let words_result = words.apply(title, subtitle);
    let explicit_result = find_metainfo(&words_result.title);
    let mut parsed_title = explicit_result.title;
    let mut isfile = false;
    if let Some((stem, suffix)) = split_suffix(&parsed_title)
        && options.media_exts.contains(&suffix.to_ascii_lowercase())
    {
        parsed_title = stem;
        isfile = true;
    }

    let mut meta = if is_anime(&parsed_title) {
        parse_anime(
            &parsed_title,
            words_result.subtitle.as_deref(),
            isfile,
            options,
        )
    } else {
        parse_video(
            &parsed_title,
            words_result.subtitle.as_deref(),
            isfile,
            options,
        )
    };

    meta.title = title.to_string();
    meta.apply_words = words_result.apply_words;
    apply_explicit_metainfo(&mut meta, &explicit_result.metainfo);
    refine_subtitle_period_episode(&mut meta, None);

    if with_original_name {
        if meta.apply_words.is_empty() {
            meta.original_name = meta.name_opt();
        } else {
            let empty_words = Arc::new(PreparedWords::new(&[]));
            let original_meta = build_meta_info(title, subtitle, &empty_words, options, false);
            meta.original_name = Some(
                original_meta
                    .name_opt()
                    .unwrap_or_else(|| meta.name_opt().unwrap_or_default()),
            );
        }
    }

    meta
}

/// 将显式媒体标签覆写到识别结果上（用户显式声明拥有最高优先级）。
fn apply_explicit_metainfo(meta: &mut MetaInfo, explicit: &ExplicitMetaInfo) {
    if let (Some(source), Some(id)) = (explicit.media_source, explicit.media_id.as_ref()) {
        meta.media_source = Some(source);
        meta.media_id = Some(id.clone());
    }
    if let Some(media_type) = explicit.media_type {
        meta.media_type = media_type;
    }
    if let Some(episode_group) = explicit.episode_group.as_ref() {
        meta.episode_group = Some(episode_group.clone());
    }
    if let Some(begin_season) = explicit.begin_season {
        meta.begin_season = Some(begin_season);
    }
    if let Some(end_season) = explicit.end_season {
        meta.end_season = Some(end_season);
    }
    if let Some(total_season) = explicit.total_season {
        meta.total_season = total_season;
    }
    if let Some(begin_episode) = explicit.begin_episode {
        meta.begin_episode = Some(begin_episode);
    }
    if let Some(end_episode) = explicit.end_episode {
        meta.end_episode = Some(end_episode);
    }
    if let Some(total_episode) = explicit.total_episode {
        meta.total_episode = total_episode;
    }
}

/// 拆分文件名主干与带点后缀（对齐 Python `Path.stem` / `Path.suffix`）。
fn split_suffix(value: &str) -> Option<(String, String)> {
    let path = Path::new(value);
    let suffix = path.extension()?.to_str()?;
    let stem = path.file_stem()?.to_str()?;
    Some((stem.to_string(), format!(".{suffix}")))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::anime::is_likely_subtitle_label;
    use crate::identity::{MediaSource, MediaType};
    use crate::model::MetaInfo;
    use crate::options::{ParseOptions, ParseOptionsInput};
    use crate::parser::{is_anime, parse_metainfo, parse_metainfo_path};

    #[test]
    fn distinguishes_resolution_brackets_from_episode_evidence() {
        for (left, right) in [("[", "]"), ("【", "】")] {
            for resolution in ["720p", "1080p", "1080i", "2160P", "1080I"] {
                assert!(!is_anime(&format!(
                    "某片名 2026-{left}{resolution}{right}{left}BDRIP{right}"
                )));
            }
            for episode in ["01", "01-12", "01v2", "I", "IV", "1080"] {
                assert!(is_anime(&format!(
                    "某番剧{left}{episode}{right}{left}1080p{right}"
                )));
            }
        }
    }

    #[test]
    fn parses_season_dir_with_year_natively() {
        let options = ParseOptions::default_shared();
        for (title, expected_season) in [
            ("Season 5 (2026)", 5),
            ("S05 (2026)", 5),
            ("Season 12 (2024)", 12),
        ] {
            let meta = parse_metainfo(title, None, None, &options);
            assert_eq!(meta.media_type, MediaType::Tv, "title={title}");
            assert_eq!(meta.begin_season, Some(expected_season), "title={title}");
            assert_eq!(meta.total_season, 1, "title={title}");
            assert_eq!(meta.year, None, "title={title}");
            assert_eq!(meta.name(), "", "title={title}");
        }

        let path_meta =
            parse_metainfo_path("/tv/克拉克森的农场 (2021)/Season 5 (2026)/", None, &options);
        assert_eq!(path_meta.cn_name.as_deref(), Some("克拉克森的农场"));
        assert_eq!(path_meta.year.as_deref(), Some("2021"));
        assert_eq!(path_meta.begin_season, Some(5));
        assert_eq!(path_meta.media_type, MediaType::Tv);
    }

    #[test]
    fn ignores_crc32_checksum_without_dropping_real_episodes() {
        let options = ParseOptions::empty();
        for title in [
            "[AI-Raws] 機動戦士ガンダム 第08MS小隊 ノンクレジットOP (BD HEVC 1440x1080 FLAC)[B7858E21].mkv",
            "Show.2026.1080p.BD.FLAC.B7858E21.mkv",
            "Another.Show.2026.1080p.WEB-DL.[A1F2E005].mkv",
        ] {
            let parsed = parse_metainfo(title, None, None, &options);
            assert_eq!(parsed.begin_episode, None, "title={title}");
            assert_eq!(parsed.begin_season, None, "title={title}");
        }

        let ep = parse_metainfo("Show S01E21 [B7858E21].mkv", None, None, &options);
        assert_eq!(ep.media_type, MediaType::Tv);
        assert_eq!(ep.begin_season, Some(1));
        assert_eq!(ep.begin_episode, Some(21));
    }

    #[test]
    fn explicit_episode_overrides_bare_digit_guess() {
        let options = ParseOptions::empty();
        for (title, season, ep, ep_end) in [
            (
                "Mobile.Suit.Gundam.00.S01E25.2007.1080p.BluRay.x265.FLAC.2.0-FROGE.mkv",
                Some(1),
                Some(25),
                None,
            ),
            (
                "The.100.S02E05.1080p.WEB-DL.H264.mkv",
                Some(2),
                Some(5),
                None,
            ),
            ("Show.00.01.S01E25.1080p.mkv", Some(1), Some(25), None),
            ("Show.00.S01E01.S01E02.1080p.mkv", Some(1), Some(1), Some(2)),
        ] {
            let parsed = parse_metainfo(title, None, None, &options);
            assert_eq!(parsed.begin_season, season, "title={title}");
            assert_eq!(parsed.begin_episode, ep, "title={title}");
            assert_eq!(parsed.end_episode, ep_end, "title={title}");
        }
    }

    #[test]
    fn preserves_cross_token_video_transitions() {
        let options = ParseOptions::from_input(ParseOptionsInput {
            streaming_platforms: Some(HashMap::from([("AMZN".to_string(), "Amazon".to_string())])),
            ..ParseOptionsInput::default()
        });
        let parsed = parse_metainfo(
            "Show S01E01 2026 1080p AMZN WEB DL H 265 10bit DDP 5 1 60FPS",
            None,
            None,
            &options,
        );
        assert_eq!(parsed.begin_season, Some(1));
        assert_eq!(parsed.begin_episode, Some(1));
        assert_eq!(parsed.resource_type.as_deref(), Some("WEB-DL"));
        assert_eq!(parsed.web_source.as_deref(), Some("Amazon"));
        assert_eq!(parsed.video_encode.as_deref(), Some("H265 10bit"));
        assert_eq!(parsed.video_bit.as_deref(), Some("10bit"));
        assert_eq!(parsed.audio_encode.as_deref(), Some("DDP 5.1"));
        assert_eq!(parsed.fps, Some(60));
    }

    #[test]
    fn distinguishes_category_labels_from_title_words() {
        for label in [
            "Movie",
            "TV",
            "TV Series",
            "TV 01-26 Fin",
            "7月新番",
            "动画",
        ] {
            assert!(is_likely_subtitle_label(label), "{label}");
        }
        for title in [
            "Boku no Kokoro no Yabai Yatsu Movie",
            "The Movie Club",
            "动画之旅",
        ] {
            assert!(!is_likely_subtitle_label(title), "{title}");
        }
    }

    #[test]
    fn discrete_episode_list_and_atomic_identity_merge() {
        let mut meta = MetaInfo::default();
        meta.set_episode_list(&[5, 1, 3, 1]);
        assert_eq!(meta.begin_episode, Some(1));
        assert_eq!(meta.end_episode, Some(5));
        assert_eq!(meta.total_episode, 3);
        assert_eq!(meta.episode_list(), vec![1, 3, 5]);
        assert_eq!(meta.episodes(), "E01E03E05");
        assert_eq!(meta.episode_seqs(), "1-5");

        let mut target = MetaInfo::default();
        target.media_source = Some(MediaSource::TheMovieDb);
        target.media_id = None;
        let mut source = MetaInfo::default();
        source.media_source = Some(MediaSource::Bangumi);
        source.media_id = Some("400602".to_string());
        source.episode_group = Some("group".to_string());
        target.merge(&source);
        assert_eq!(target.media_source, Some(MediaSource::Bangumi));
        assert_eq!(target.media_id.as_deref(), Some("400602"));
        assert_eq!(target.episode_group.as_deref(), Some("group"));
    }

    #[test]
    fn refines_japanese_period_episode_without_breaking_variety_shows() {
        let options = ParseOptions::default_shared();
        // 日番「第2期」+ [01-12Fin] → 修正为集数区间 1-12。
        let anime_fin = parse_metainfo(
            "Some Anime 2024 1080p WEB-DL",
            Some("推しの子 第2期 [01-12Fin]"),
            None,
            &options,
        );
        assert_eq!(anime_fin.begin_episode, Some(1));
        assert_eq!(anime_fin.end_episode, Some(12));
        assert_eq!(anime_fin.total_episode, 12);

        // 日番假名上下文中的「第2期」且无完结集数范围 → 转为第 2 季，清除误判单集。
        let anime_season = parse_metainfo(
            "Some Anime 2024 1080p WEB-DL",
            Some("推しの子 第2期 1080p"),
            None,
            &options,
        );
        assert_eq!(anime_season.begin_episode, None);
        assert_eq!(anime_season.begin_season, Some(2));
        assert_eq!(anime_season.total_season, 1);

        // 中文综艺「第2期」保持单集识别。
        let cn_variety = parse_metainfo(
            "Haha Show 2024 1080p WEB-DL",
            Some("哈哈哈哈哈 第2期"),
            None,
            &options,
        );
        assert_eq!(cn_variety.begin_episode, Some(2));
        assert_eq!(cn_variety.end_episode, None);
    }
}
