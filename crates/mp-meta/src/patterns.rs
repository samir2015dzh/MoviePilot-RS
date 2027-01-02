//! 标题与路径识别使用的静态正则表达式集合。
//!
//! 移植自上游 `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later）`src/metainfo/patterns.rs`，
//! 并补齐 Python 参考解析器中的两处扩展：
//! - [`SEASON_FULL_RE`] 支持带年份的季目录全名（如 `Season 5 (2026)`、`S05 (2026)`）；
//! - [`SUBTITLE_PERIOD_RE`]、[`JAPANESE_KANA_RE`] 与 [`TITLE_EPISODE_GUARD_RE`] 支持日式番剧「第N期」副标题修正。

use std::sync::LazyLock;

use crate::regex::{Regex, RegexBuilder};

// 分辨率标签中的 p/i 不是集数证据，保持与 Python 解析入口相同的分类边界。
pub(crate) static ANIME_BRACKET_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"【(?!\d+[PI]】)[+0-9XVPI-]+】\s*【")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static ANIME_DASH_EPISODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"\s+-\s+[\dv]{1,4}\s+")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static VIDEO_SEASON_EPISODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"S\d{2}\s*-\s*S\d{2}|S\d{2}|\s+S\d{1,2}|EP?\d{2,4}\s*-\s*EP?\d{2,4}|EP?\d{2,4}|\s+EP?\d{1,4}",
    )
    .case_insensitive(true)
    .build()
    .unwrap()
});
pub(crate) static ANIME_SQUARE_BRACKET_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"\[(?!\d+[PI]])[+0-9XVPI-]+]\s*\[")
        .case_insensitive(true)
        .build()
        .unwrap()
});

/// 季目录全名正则：兼容 `Season 5`、`S05` 及带年份的 `Season 5 (2026)`、`S05 (2026)`。
pub(crate) static SEASON_FULL_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"^(?:Season\s+|S)(\d{1,3})(?:\s*\(\d{4}\))?$")
        .case_insensitive(true)
        .build()
        .unwrap()
});

pub(crate) static FIRST_BRACKET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\[【](.+?)[\]】]").unwrap());
pub(crate) static BRACKET_CONTENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\[【](.+?)[\]】]").unwrap());
pub(crate) static BRACKET_DOT_TITLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z]+\..+(?:19|20)\d{2}").unwrap());
pub(crate) static BRACKET_RESOURCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(?:2160|1080|720|480)[PIpi]|4K|UHD|Blu[\-.]?ray|REMUX|WEB[\-.]?DL|HDTV")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static YEAR_RANGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([\s.]+)(\d{4})-(\d{4})").unwrap());
pub(crate) static FILE_SIZE_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"[0-9.]+\s*[MGT]i?B(?![A-Z]+)")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static DATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d{4}[\s._-]\d{1,2}[\s._-]\d{1,2}").unwrap());
pub(crate) static CRC32_BRACKET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[([0-9A-Fa-f]{8})\]|\(([0-9A-Fa-f]{8})\)|【([0-9A-Fa-f]{8})】").unwrap()
});
pub(crate) static DIY_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"DIY")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static DIY_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"-DIY@")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static SPACE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
pub(crate) static SEASON_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"SEASON$")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static SEASON_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"S(\d{3})|^S(\d{1,3})$|S(\d{1,3})E")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static EPISODE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"EP?(\d{2,4})$|^EP?(\d{1,4})$|^S\d{1,2}EP?(\d{1,4})$|S\d{2}EP?(\d{2,4})")
        .case_insensitive(true)
        .build()
        .unwrap()
});
/// 整词匹配显式 `SxxEyy`/`Exx`/`EPxx` 季集标记，避免非季集子串误清空前置裸数字集号猜测。
pub(crate) static EXPLICIT_EPISODE_OVERRIDE_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"^(?:S\d{1,2})?EP?\d{1,4}(?:-?EP?\d{1,4})*$")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static PART_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"(^PART[0-9ABI]{0,2}$|^CD[0-9]{0,2}$|^DVD[0-9]{0,2}$|^DISK[0-9]{0,2}$|^DISC[0-9]{0,2}$)",
    )
    .case_insensitive(true)
    .build()
    .unwrap()
});
pub(crate) static ROMAN_NUMERALS_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?=[MDCLXVI])M*(C[MD]|D?C{0,3})(X[CL]|L?X{0,3})(I[XV]|V?I{0,3})$").unwrap()
});
pub(crate) static SOURCE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(^BLURAY$|^HDTV$|^UHDTV$|^HDDVD$|^WEBRIP$|^DVDRIP$|^BDRIP$|^BLU$|^WEB$|^BD$|^HDRip$|^REMUX$|^UHD$)")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static EFFECT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"(^SDR$|^HDR\d*$|^HDRVIVID$|^DOLBY$|^DOVI$|^DV$|^3D$|^REPACK$|^HLG$|^HDR10(\+|Plus)$|^HDR10P$|^VIVID$|^EDR$|^HQ$)",
    )
    .case_insensitive(true)
    .build()
    .unwrap()
});
pub(crate) static RESOURCES_TYPE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"(^BLURAY$|^HDTV$|^UHDTV$|^HDDVD$|^WEBRIP$|^DVDRIP$|^BDRIP$|^BLU$|^WEB$|^BD$|^HDRip$|^REMUX$|^UHD$)|(^SDR$|^HDR\d*$|^HDRVIVID$|^DOLBY$|^DOVI$|^DV$|^3D$|^REPACK$|^HLG$|^HDR10(\+|Plus)$|^HDR10P$|^VIVID$|^EDR$|^HQ$)",
    )
    .case_insensitive(true)
    .build()
    .unwrap()
});
pub(crate) static NAME_NO_CHINESE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r".*版|.*字幕")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static NAME_MOVIE_WORDS_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"剧场版|劇場版|电影版|電影版")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static NAME_NOSTRING_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"^PTS|^JADE|^AOD|^CHC|^[A-Z]{1,4}TV[\-0-9UVHDK]*|\d{1,2}th|\d{1,2}bit|IMAX|^3D|\s+3D|\s+DC$|[第\s共]+[0-9一二三四五六七八九十\-\s]+季|[第\s共]+[0-9一二三四五六七八九十百零\-\s]+[集话話]|连载|日剧|美剧|电视剧|动画片|动漫|欧美|西德|日韩|超高清|高清|无水印|下载|蓝光|翡翠台|梦幻天堂·龙网|★?\d*月?新番|最终季|合集|[多中国英葡法俄日韩德意西印泰台港粤双文语简繁体特效内封官译外挂]+字幕|版本|出品|台版|港版|\w+字幕组|\w+字幕社|未删减版|UNCUT$|UNRATE$|WITH EXTRAS$|RERIP$|SUBBED$|PROPER$|REPACK$|SEASON$|EPISODE$|Complete$|Extended$|Extended Version$|S\d{2}\s*-\s*S\d{2}|S\d{2}|\s+S\d{1,2}|EP?\d{2,4}\s*-\s*EP?\d{2,4}|EP?\d{2,4}|\s+EP?\d{1,4}|CD[\s.]*[1-9]|DVD[\s.]*[1-9]|DISK[\s.]*[1-9]|DISC[\s.]*[1-9]|[248]K|\d{3,4}[PIX]+|CD[\s.]*[1-9]|DVD[\s.]*[1-9]|DISK[\s.]*[1-9]|DISC[\s.]*[1-9]|\s+GB",
    )
    .case_insensitive(true)
    .build()
    .unwrap()
});
pub(crate) static RESOURCES_PIX_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"^[SBUHD]*(\d{3,4}[PI]+)|\d{3,4}X(\d{3,4})")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static RESOURCES_PIX_PATTERN2: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(^[248]+K)")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static VIDEO_ENCODE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(^(H26[45])$|^(x26[45])$|^AVC$|^HEVC$|^VC\d?$|^MPEG\d?$|^Xvid$|^DivX$|^AV1$|^HDR\d*$|^AVS(\+|[23])$)")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static AUDIO_ENCODE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(^DTS\d?$|^DTSHD$|^DTSHDMA$|^Atmos$|^TrueHD\d?$|^AC3$|^\dAudios?$|^DDP\d?$|^DD\+\d?$|^DD\d?$|^LPCM\d?$|^AAC\d?$|^FLAC\d?$|^HD\d?$|^MA\d?$|^HR\d?$|^Opus\d?$|^Vorbis\d?$|^AV[3S]A$)")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static FPS_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(\d{2,3})(?=FPS)")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static VIDEO_BIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(?<![A-Za-z0-9])(?P<bit>8|10|12|16)[\s._-]*bits?(?![A-Za-z0-9])")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static TITLE_EPISODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"Episode\s+(\d{1,4})")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static SUBTITLE_HAS_SEASON_EPISODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"[全第季集话話期幕]")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static SUBTITLE_SEASON_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(?<!(?:不包含|不包括|不含)\s*)(?<![全共]\s*)[第\s]+([0-9一二三四五六七八九十S\-]+)\s*季(?!\s*[全共])")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static SUBTITLE_SEASON_ALL_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"[全共]\s*([0-9一二三四五六七八九十]+)\s*季")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static SUBTITLE_EPISODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"(?<!(?:不包含|不包括|不含)\s*)(?<![全共]\s*)[第\s]+([0-9一二三四五六七八九十百零EP]+)\s*[集话話期幕](?!\s*[全共])",
    )
    .case_insensitive(true)
    .build()
    .unwrap()
});
pub(crate) static SUBTITLE_EPISODE_BETWEEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"[第]*\s*([0-9一二三四五六七八九十百零]+)\s*[集话話期幕]?\s*-\s*第*\s*([0-9一二三四五六七八九十百零]+)\s*[集话話期幕]")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static SUBTITLE_EPISODE_ALL_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"([0-9一二三四五六七八九十百零]+)\s*集\s*全|[全共]\s*([0-9一二三四五六七八九十百零]+)\s*[集话話期幕]")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static SUBTITLE_EPISODE_RANGE_FIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"(?<!\d)\[?\s*(\d{1,4})\s*-\s*(\d{1,4})\s*(?:(?:Fin|End)(?![a-z0-9])|完结(?![\u{4e00}-\u{9fff}]))(?:\s*\](?!\d)|(?!\s*(?:\]\d|\d))\s*)",
    )
    .case_insensitive(true)
    .build()
    .unwrap()
});
/// 副标题「第N期」提取正则，供日式番剧季号修正使用。
pub(crate) static SUBTITLE_PERIOD_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"(?<!(?:不包含|不包括|不含)\s*)(?<![全共]\s*)[第\s]+([0-9一二三四五六七八九十百零]+)\s*期(?!\s*[全共])",
    )
    .case_insensitive(true)
    .build()
    .unwrap()
});
/// 日语平假名与片假名检测正则，用于区分日番「第N期」与中文综艺期数。
pub(crate) static JAPANESE_KANA_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\u{3040}-\u{30ff}]").unwrap());
/// 主标题显式集号守卫正则，防止副标题中的完结集数范围覆盖单集主标题。
pub(crate) static TITLE_EPISODE_GUARD_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"(?:S\d{1,2}\s*E\d{1,4}|(?<![A-Za-z0-9])EP?\d{1,4}(?![A-Za-z0-9])|Episode\s+\d{1,4}|第\s*[0-9一二三四五六七八九十百零]+\s*[集话話幕]|(?<!\d)\s-\s*(?!19\d\d\b|20\d\d\b)\d{1,3}(?=\s|\[|$)|\[0*\d{1,3}(?:v\d)?\])",
    )
    .case_insensitive(true)
    .build()
    .unwrap()
});
pub(crate) static DESCRIPTION_SPLIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\s/|]+").unwrap());
pub(crate) static ANIME_NAME_NOSTRING_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"S\d{2}\s*-\s*S\d{2}|S\d{2}|\s+S\d{1,2}|EP?\d{2,4}\s*-\s*EP?\d{2,4}|EP?\d{2,4}|\s+EP?\d{1,4}|\s+GB")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static ANIME_CATEGORY_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"[动漫画纪录片电影视连续剧集日美韩中港台海外亚洲华语大陆综艺原盘高清]{2,}|TV|Animation|Movie|Documentar|Anime")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static ANIME_PREPARE_CUT_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"新番|月?番|[日美国][漫剧]")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static AUXILIARY_CN_STEM_FULLMATCH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(双语|字幕|特效|内封|外挂|官译|简体|繁体|繁中|简中|中英|简英|多语|国英|台粤|音轨|评论|国配|台配|粤语|韩语|日语|杜比|全景声|无损|中字|国语|原声)+$").unwrap()
});
/// 盘片目录名；盘号在第 1 或第 2 组。
pub(crate) static DISC_FOLDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|[^A-Za-z0-9])(?:(?:disc|disk|dvd|cd)[\s._-]*0*(\d{1,3})|S\d{1,3}D0*(\d{1,3}))(?:[^A-Za-z0-9]|$)",
    )
    .unwrap()
});
pub(crate) static PARENT_LATIN_TITLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z]{2,}").unwrap());
pub(crate) static SEASON_EPISODE_CN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[第共]\s*[0-9一二三四五六七八九十百零]+\s*[季集话話]").unwrap());
pub(crate) static SUBTITLE_KEYWORD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(字幕|双语|雙語|简体|繁体|简繁|繁日|中日|国语|国配|招募|片源|翻译|翻譯|校对|校對|内封|外挂|中字)")
        .unwrap()
});
pub(crate) static ANIME_CATEGORY_LABEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    // 分类词必须占据整个标签，片名中的 Movie、TV、动画等词不应触发标题回退。
    RegexBuilder::new(
        r"^[★☆\s]*(?:(?:\d{2,4}年)?(?:\d{1,2}月|月)?新?番|(?:\d{2,4}年)?(?:日剧|美剧)|动漫|动画(?:片)?|Animations?(?:\(动画片\))?|Anime|Movie|TV(?:\s+(?:Series|\d{1,4}(?:-\d{1,4})?(?:\s+Fin)?))?)[★☆\s]*$",
    )
    .case_insensitive(true)
    .build()
    .unwrap()
});
pub(crate) static TV_EPISODE_HINT_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"TV\s+(\d{1,4})")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static TV_EPISODE_RANGE_HINT_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"TV\s+(\d{1,4})\s*-\s*(\d{1,4})")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static CHANNEL_AUDIO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|[^0-9])(?P<channel>[567]\.1)([^0-9]|$)").unwrap());
pub(crate) static ANIME_PREPARE_CUT_REPLACE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r".*番.|.*[日美国][漫剧].").unwrap());
pub(crate) static ANIME_PREPARE_CATEGORY_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^]]*]").unwrap());
pub(crate) static ANIME_PREPARE_TV_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"\[TV\s+(\d{1,4})")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static ANIME_PREPARE_4K_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"\[4k]")
        .case_insensitive(true)
        .build()
        .unwrap()
});
pub(crate) static ANIME_PREPARE_BRACKET_DIGIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[\d+").unwrap());
pub(crate) static ANIME_PREPARE_MIXED_CHINESE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\d|#:：\-()（）\u{4e00}-\u{9fff}]").unwrap());
pub(crate) static ANIME_EN_CN_SEASON_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[第共]\s*[0-9一二三四五六七八九十百零]+\s*[季集话話]").unwrap());
pub(crate) static CHINESE_CHARS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\u{4e00}-\u{9fff}]+").unwrap());
pub(crate) static KEYWORD_MEDIA_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(电影|电视剧|动漫|\s+电影|\s+电视剧|\s+动漫)").unwrap());
pub(crate) static KEYWORD_META_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"第\s*[0-9一二三四五六七八九十]+\s*季|第\s*[0-9一二三四五六七八九十百零]+\s*集|[\s(]+(\d{4})[\s)]*").unwrap()
});
pub(crate) static EPISODE_VERSION_SUFFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"v\d+$").unwrap());
pub(crate) static TOKEN_SPLIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+|\(|\)|\[|]|-|【|】|/|～|;|&|\||#|_|「|」|~").unwrap());
