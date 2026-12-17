// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// 本文件是 anitopy 2.1.1（https://github.com/igorcmoura/anitopy，MPL-2.0）的 Rust 移植，按 MPL-2.0
// 第 3.1 条继续以 MPL-2.0 授权；MPL-2.0 与本仓库的 GPL-3.0 兼容（上游未声明 “Incompatible With
// Secondary Licenses”）。

//! `anitopy`（Python 动漫文件名解析库，MPL-2.0，Igor Cescon de Moura）的逐行移植。
//!
//! 集数定位模板的智能推荐（[`crate::recommend`]）以 `anitopy.parse(file_name)` 的 `episode_number` 为第一候选；
//! 识别模块 `mp-meta` 使用的 `anitomy-pure` 是另一套实现（分隔符、集数范围等结果不同），这里按 Python
//! `anitopy` 2.1 的默认选项（分隔符 ` _.&+,|`）逐函数移植，包括其在异常输入上的行为：
//!
//! - Python 抛出异常（例如在 `None` 上取属性、`int()` 失败、字符没有 Unicode 名称）时返回
//!   [`Error::Exception`]；Python 会死循环的少数输入返回 [`Error::NonTerminating`]（有意差异：Python
//!   接口在这些输入上一直不返回）；
//! - Python 返回 `None`（去掉扩展名后为空、分词后没有记号）时返回 `Ok(None)`；
//! - 记号按插入顺序编号，`Tokens.get_index`/`find_previous`/`find_next` 的语义（包括首个记号向前查找时
//!   Python 切片 `tokens[-1::-1]` 回绕到整个列表）保持一致。

use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use std::collections::HashMap;
use unicode_normalization::UnicodeNormalization;

use crate::py::{self, BigInt};

/// 解析失败（调用方均按“未解析出集数”处理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Python 解析中会抛出异常（在 `None` 上取属性、`int()` 失败、字符没有 Unicode 名称等）。
    Exception,
    /// Python 会陷入死循环（例如 `[G] Title 01 -.mkv` 的集标题查找）；这里检测到后直接返回。
    NonTerminating,
}

type R<T> = Result<T, Error>;

const EXC: Error = Error::Exception;

/// 元素类别（`ElementCategory`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum Category {
    AnimeSeason,
    AnimeSeasonPrefix,
    AnimeTitle,
    AnimeType,
    AnimeYear,
    AudioTerm,
    DeviceCompatibility,
    EpisodeNumber,
    EpisodeNumberAlt,
    EpisodePrefix,
    EpisodeTitle,
    FileChecksum,
    FileExtension,
    FileName,
    Language,
    Other,
    ReleaseGroup,
    ReleaseInformation,
    ReleaseVersion,
    Source,
    Subtitles,
    VideoResolution,
    VideoTerm,
    VolumeNumber,
    VolumePrefix,
    Unknown,
}

impl Category {
    /// 结果字典中的键。
    #[must_use]
    pub fn value(self) -> &'static str {
        match self {
            Self::AnimeSeason => "anime_season",
            Self::AnimeSeasonPrefix => "anime_season_prefix",
            Self::AnimeTitle => "anime_title",
            Self::AnimeType => "anime_type",
            Self::AnimeYear => "anime_year",
            Self::AudioTerm => "audio_term",
            Self::DeviceCompatibility => "device_compatibility",
            Self::EpisodeNumber => "episode_number",
            Self::EpisodeNumberAlt => "episode_number_alt",
            Self::EpisodePrefix => "episode_prefix",
            Self::EpisodeTitle => "episode_title",
            Self::FileChecksum => "file_checksum",
            Self::FileExtension => "file_extension",
            Self::FileName => "file_name",
            Self::Language => "language",
            Self::Other => "other",
            Self::ReleaseGroup => "release_group",
            Self::ReleaseInformation => "release_information",
            Self::ReleaseVersion => "release_version",
            Self::Source => "source",
            Self::Subtitles => "subtitles",
            Self::VideoResolution => "video_resolution",
            Self::VideoTerm => "video_term",
            Self::VolumeNumber => "volume_number",
            Self::VolumePrefix => "volume_prefix",
            Self::Unknown => "unknown",
        }
    }

    fn is_searchable(self) -> bool {
        matches!(
            self,
            Self::AnimeSeasonPrefix
                | Self::AnimeType
                | Self::AudioTerm
                | Self::DeviceCompatibility
                | Self::EpisodePrefix
                | Self::FileChecksum
                | Self::Language
                | Self::Other
                | Self::ReleaseGroup
                | Self::ReleaseInformation
                | Self::ReleaseVersion
                | Self::Source
                | Self::Subtitles
                | Self::VideoResolution
                | Self::VideoTerm
                | Self::VolumePrefix
        )
    }

    fn is_singular(self) -> bool {
        !matches!(
            self,
            Self::AnimeSeason
                | Self::AnimeType
                | Self::AudioTerm
                | Self::DeviceCompatibility
                | Self::EpisodeNumber
                | Self::Language
                | Self::Other
                | Self::ReleaseInformation
                | Self::Source
                | Self::VideoTerm
        )
    }
}

/// 解析结果：类别 → 值列表（按 Python 字典插入顺序；`get_dictionary` 中单值列表折叠为该值）。
pub type Elements = IndexMap<Category, Vec<String>>;

// ---------------------------------------------------------------------------
// 关键字（keyword.py）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct KeywordOption {
    identifiable: bool,
    searchable: bool,
    valid: bool,
}

#[derive(Debug, Clone, Copy)]
struct Keyword {
    category: Category,
    options: KeywordOption,
}

const DEFAULT: KeywordOption = KeywordOption {
    identifiable: true,
    searchable: true,
    valid: true,
};
const INVALID: KeywordOption = KeywordOption {
    identifiable: true,
    searchable: true,
    valid: false,
};
const UNIDENTIFIABLE: KeywordOption = KeywordOption {
    identifiable: false,
    searchable: true,
    valid: true,
};
const UNIDENTIFIABLE_INVALID: KeywordOption = KeywordOption {
    identifiable: false,
    searchable: true,
    valid: false,
};
const UNIDENTIFIABLE_UNSEARCHABLE: KeywordOption = KeywordOption {
    identifiable: false,
    searchable: false,
    valid: true,
};

#[derive(Default)]
struct KeywordManager {
    file_extensions: HashMap<&'static str, Keyword>,
    keys: HashMap<&'static str, Keyword>,
}

impl KeywordManager {
    fn container(&mut self, category: Category) -> &mut HashMap<&'static str, Keyword> {
        if category == Category::FileExtension {
            &mut self.file_extensions
        } else {
            &mut self.keys
        }
    }

    fn add(&mut self, category: Category, options: KeywordOption, keywords: &[&'static str]) {
        let container = self.container(category);
        for keyword in keywords {
            if keyword.is_empty() || container.contains_key(keyword) {
                continue;
            }
            container.insert(keyword, Keyword { category, options });
        }
    }

    fn find(&self, string: &str, category: Category) -> Option<Keyword> {
        let container = if category == Category::FileExtension {
            &self.file_extensions
        } else {
            &self.keys
        };
        let keyword = *container.get(string)?;
        if category != Category::Unknown && keyword.category != category {
            return None;
        }
        Some(keyword)
    }
}

static KEYWORDS: LazyLock<KeywordManager> = LazyLock::new(|| {
    use Category as C;
    let mut m = KeywordManager::default();
    m.add(
        C::AnimeSeasonPrefix,
        UNIDENTIFIABLE,
        &["S", "SAISON", "SEASON"],
    );
    m.add(
        C::AnimeType,
        UNIDENTIFIABLE,
        &[
            "GEKIJOUBAN",
            "MOVIE",
            "OAD",
            "OAV",
            "ONA",
            "OVA",
            "SPECIAL",
            "SPECIALS",
            "TV",
        ],
    );
    m.add(C::AnimeType, UNIDENTIFIABLE_UNSEARCHABLE, &["SP"]);
    m.add(
        C::AnimeType,
        UNIDENTIFIABLE_INVALID,
        &[
            "ED", "ENDING", "NCED", "NCOP", "OP", "OPENING", "PREVIEW", "PV",
        ],
    );
    m.add(
        C::AudioTerm,
        DEFAULT,
        &[
            "2.0CH",
            "2CH",
            "5.1",
            "5.1CH",
            "DTS",
            "DTS-ES",
            "DTS5.1",
            "TRUEHD5.1",
            "AAC",
            "AACX2",
            "AACX3",
            "AACX4",
            "AC3",
            "EAC3",
            "E-AC-3",
            "FLAC",
            "FLACX2",
            "FLACX3",
            "FLACX4",
            "LOSSLESS",
            "MP3",
            "OGG",
            "VORBIS",
            "DUALAUDIO",
            "DUAL AUDIO",
            "DUAL-AUDIO",
            "MULTIAUDIO",
            "MULTI AUDIO",
            "MULTI-AUDIO",
        ],
    );
    m.add(
        C::DeviceCompatibility,
        DEFAULT,
        &["IPAD3", "IPHONE5", "IPOD", "PS3", "XBOX", "XBOX360"],
    );
    m.add(C::DeviceCompatibility, UNIDENTIFIABLE, &["ANDROID"]);
    m.add(
        C::EpisodePrefix,
        DEFAULT,
        &[
            "EP", "EP.", "EPS", "EPS.", "EPISODE", "EPISODE.", "EPISODES", "CAPITULO", "EPISODIO",
            "FOLGE",
        ],
    );
    // Python 源码写作 `'\x7B2C'`（即 `{2C`，原意是 `第`），按实际取值保留。
    m.add(C::EpisodePrefix, INVALID, &["E", "{2C"]);
    m.add(
        C::FileExtension,
        DEFAULT,
        &[
            "3GP", "AVI", "DIVX", "FLV", "M2TS", "MKV", "MOV", "MP4", "MPG", "OGM", "RM", "RMVB",
            "TS", "WEBM", "WMV",
        ],
    );
    m.add(
        C::FileExtension,
        INVALID,
        &[
            "AAC", "AIFF", "FLAC", "M4A", "MP3", "MKA", "OGG", "WAV", "WMA", "7Z", "RAR", "ZIP",
            "ASS", "SRT",
        ],
    );
    m.add(
        C::Language,
        DEFAULT,
        &[
            "ENG", "ENGLISH", "ESPANOL", "JAP", "PT-BR", "SPANISH", "VOSTFR",
        ],
    );
    m.add(C::Language, UNIDENTIFIABLE, &["ESP", "ITA"]);
    m.add(
        C::Other,
        DEFAULT,
        &[
            "REMASTER",
            "REMASTERED",
            "UNCENSORED",
            "UNCUT",
            "TS",
            "VFR",
            "WIDESCREEN",
            "WS",
        ],
    );
    m.add(C::ReleaseGroup, DEFAULT, &["THORA"]);
    m.add(
        C::ReleaseInformation,
        DEFAULT,
        &["BATCH", "COMPLETE", "PATCH", "REMUX"],
    );
    m.add(C::ReleaseInformation, UNIDENTIFIABLE, &["END", "FINAL"]);
    m.add(C::ReleaseVersion, DEFAULT, &["V0", "V1", "V2", "V3", "V4"]);
    m.add(
        C::Source,
        DEFAULT,
        &[
            "BD",
            "BDRIP",
            "BLURAY",
            "BLU-RAY",
            "DVD",
            "DVD5",
            "DVD9",
            "DVD-R2J",
            "DVDRIP",
            "DVD-RIP",
            "R2DVD",
            "R2J",
            "R2JDVD",
            "R2JDVDRIP",
            "HDTV",
            "HDTVRIP",
            "TVRIP",
            "TV-RIP",
            "WEBCAST",
            "WEBRIP",
        ],
    );
    m.add(
        C::Subtitles,
        DEFAULT,
        &[
            "ASS",
            "BIG5",
            "DUB",
            "DUBBED",
            "HARDSUB",
            "HARDSUBS",
            "RAW",
            "SOFTSUB",
            "SOFTSUBS",
            "SUB",
            "SUBBED",
            "SUBTITLED",
            "MULTIPLE SUBTITLE",
            "MULTI SUBS",
            "MULTI-SUBS",
        ],
    );
    m.add(
        C::VideoTerm,
        DEFAULT,
        &[
            "23.976FPS",
            "24FPS",
            "29.97FPS",
            "30FPS",
            "60FPS",
            "120FPS",
            "8BIT",
            "8-BIT",
            "10BIT",
            "10BITS",
            "10-BIT",
            "10-BITS",
            "HI10",
            "HI10P",
            "HI444",
            "HI444P",
            "HI444PP",
            "H264",
            "H265",
            "H.264",
            "H.265",
            "X264",
            "X265",
            "X.264",
            "AVC",
            "HEVC",
            "HEVC2",
            "DIVX",
            "DIVX5",
            "DIVX6",
            "XVID",
            "AVI",
            "RMVB",
            "WMV",
            "WMV3",
            "WMV9",
            "HQ",
            "LQ",
            "HD",
            "SD",
        ],
    );
    m.add(C::VolumePrefix, DEFAULT, &["VOL", "VOL.", "VOLUME"]);
    m
});

/// `KeywordManager.normalize`：NFKD 后去掉组合字符并转大写。
fn normalize(string: &str) -> String {
    let without_accents: String = string
        .nfkd()
        .filter(|c| unicode_normalization::char::canonical_combining_class(*c) == 0)
        .collect();
    without_accents.to_uppercase()
}

/// 字符串中子串首次出现的字符下标（`str.find`）。
fn find_char_index(chars: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    chars
        .windows(needle.len())
        .position(|window| window == needle)
}

// ---------------------------------------------------------------------------
// 记号（token.py）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenCategory {
    Unknown,
    Bracket,
    Delimiter,
    Identifier,
    Invalid,
}

mod flags {
    pub const NONE: u32 = 0;
    pub const BRACKET: u32 = 1 << 0;
    pub const NOT_BRACKET: u32 = 1 << 1;
    pub const DELIMITER: u32 = 1 << 2;
    pub const NOT_DELIMITER: u32 = 1 << 3;
    pub const IDENTIFIER: u32 = 1 << 4;
    pub const NOT_IDENTIFIER: u32 = 1 << 5;
    pub const UNKNOWN: u32 = 1 << 6;
    pub const NOT_UNKNOWN: u32 = 1 << 7;
    pub const VALID: u32 = 1 << 8;
    pub const NOT_VALID: u32 = 1 << 9;
    pub const ENCLOSED: u32 = 1 << 10;
    pub const NOT_ENCLOSED: u32 = 1 << 11;
    pub const MASK_CATEGORIES: u32 = BRACKET
        | NOT_BRACKET
        | DELIMITER
        | NOT_DELIMITER
        | IDENTIFIER
        | NOT_IDENTIFIER
        | UNKNOWN
        | NOT_UNKNOWN
        | VALID
        | NOT_VALID;
    pub const MASK_ENCLOSED: u32 = ENCLOSED | NOT_ENCLOSED;
}

#[derive(Debug, Clone)]
struct Token {
    id: usize,
    category: TokenCategory,
    content: String,
    enclosed: bool,
}

impl Token {
    fn check_flags(&self, flags: u32) -> bool {
        let check_flag = |flag: u32| (flags & flag) == flag;
        if flags & flags::MASK_ENCLOSED != 0 {
            let success = if check_flag(flags::ENCLOSED) {
                self.enclosed
            } else {
                !self.enclosed
            };
            if !success {
                return false;
            }
        }
        if flags & flags::MASK_CATEGORIES != 0 {
            let check_category = |fe: u32, fn_: u32, cat: TokenCategory| {
                if check_flag(fe) {
                    self.category == cat
                } else if check_flag(fn_) {
                    self.category != cat
                } else {
                    false
                }
            };
            return check_category(flags::BRACKET, flags::NOT_BRACKET, TokenCategory::Bracket)
                || check_category(
                    flags::DELIMITER,
                    flags::NOT_DELIMITER,
                    TokenCategory::Delimiter,
                )
                || check_category(
                    flags::IDENTIFIER,
                    flags::NOT_IDENTIFIER,
                    TokenCategory::Identifier,
                )
                || check_category(flags::UNKNOWN, flags::NOT_UNKNOWN, TokenCategory::Unknown)
                || check_category(flags::NOT_VALID, flags::VALID, TokenCategory::Invalid);
        }
        true
    }
}

/// 记号的标识（Python 中按对象身份比较）。
type Tid = usize;

/// 一次解析的全部状态（Python 的 `Elements`/`Tokens` 单例）。
struct State {
    tokens: Vec<Token>,
    next_id: usize,
    elements: Elements,
    check_alt_number: bool,
    delimiters: Vec<char>,
}

const DASHES: &str = "-\u{2010}\u{2011}\u{2012}\u{2013}\u{2014}\u{2015}";
const ANIME_YEAR_MIN: i64 = 1900;
const ANIME_YEAR_MAX: i64 = 2050;
const EPISODE_NUMBER_MAX: i64 = ANIME_YEAR_MIN - 1;
const VOLUME_NUMBER_MAX: i64 = 20;

fn python_re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("anitopy 正则")
}

static RESOLUTION_RE: LazyLock<Regex> =
    LazyLock::new(|| python_re(r"^\d{3,4}([pP]|([xX\u{00D7}]\d{3,4}))\n?\z"));
static SINGLE_EPISODE_RE: LazyLock<Regex> = LazyLock::new(|| python_re(r"^(\d{1,3})[vV](\d)\n?\z"));
static MULTI_EPISODE_RE: LazyLock<Regex> =
    LazyLock::new(|| python_re(r"^(\d{1,3})(?:[vV](\d))?[-~&+](\d{1,3})(?:[vV](\d))?\n?\z"));
static SEASON_EPISODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    python_re(
        r"(?i)^S?(\d{1,2})(?:-S?(\d{1,2}))?(?:x|[ ._-x]?E)(\d{1,3})(?:-E?(\d{1,3}))?(?:[vV](\d))?\n?\z",
    )
});
static FRACTIONAL_RE: LazyLock<Regex> = LazyLock::new(|| python_re(r"^\d+\.5\n?\z"));
static NUMBER_SIGN_RE: LazyLock<Regex> =
    LazyLock::new(|| python_re(r"^#(\d{1,3})(?:[-~&+](\d{1,3}))?(?:[vV](\d))?\n?\z"));
static JAPANESE_COUNTER_RE: LazyLock<Regex> =
    LazyLock::new(|| python_re("^(\\d{1,3})\u{8A71}\\n?\\z"));
static SINGLE_VOLUME_RE: LazyLock<Regex> = LazyLock::new(|| python_re(r"^(\d{1,2})[vV](\d)\n?\z"));
static MULTI_VOLUME_RE: LazyLock<Regex> =
    LazyLock::new(|| python_re(r"^(\d{1,2})[-~&+](\d{1,2})(?:[vV](\d))?\n?\z"));

fn group(caps: &regex::Captures<'_>, index: usize) -> Option<String> {
    caps.get(index).map(|m| m.as_str().to_owned())
}

fn str2int(text: &str) -> BigInt {
    py::big_int(text).unwrap_or_else(|| BigInt::from_i64(0))
}

/// `int(text)`：失败时 Python 抛出 `ValueError`。
fn int(text: &str) -> R<BigInt> {
    py::big_int(text).ok_or(EXC)
}

fn is_valid_episode_number(number: &str) -> bool {
    str2int(number) <= BigInt::from_i64(EPISODE_NUMBER_MAX)
}

/// `find_number_in_string`：首个数字字符的下标。
fn find_number_in_string(text: &str) -> Option<usize> {
    text.chars().position(py::char_isdigit)
}

/// `find_non_number_in_string`。
fn find_non_number_in_string(text: &str) -> Option<usize> {
    text.chars().position(|c| !py::char_isdigit(c))
}

fn chars_from(text: &str, start: Option<usize>) -> String {
    match start {
        Some(start) => text.chars().skip(start).collect(),
        None => text.to_owned(),
    }
}

fn chars_until(text: &str, end: Option<usize>) -> String {
    match end {
        Some(end) => text.chars().take(end).collect(),
        None => text.to_owned(),
    }
}

fn is_crc32(text: &str) -> bool {
    text.chars().count() == 8 && text.chars().all(|c| "1234567890abcdefABCDEF".contains(c))
}

fn is_dash_character(text: &str) -> bool {
    let mut chars = text.chars();
    matches!((chars.next(), chars.next()), (Some(c), None) if DASHES.contains(c))
}

fn is_mostly_latin_string(text: &str) -> R<bool> {
    let total = text.chars().count();
    if total == 0 {
        return Ok(false);
    }
    let mut latin = 0usize;
    for c in text.chars() {
        if py::is_latin_named(c).ok_or(EXC)? {
            latin += 1;
        }
    }
    #[allow(clippy::cast_precision_loss)]
    Ok(latin as f64 / total as f64 >= 0.5)
}

fn ordinal_number(text: &str) -> Option<&'static str> {
    Some(match text {
        "1st" | "First" => "1",
        "2nd" | "Second" => "2",
        "3rd" | "Third" => "3",
        "4th" | "Fourth" => "4",
        "5th" | "Fifth" => "5",
        "6th" | "Sixth" => "6",
        "7th" | "Seventh" => "7",
        "8th" | "Eighth" => "8",
        "9th" | "Ninth" => "9",
        _ => return None,
    })
}

impl State {
    // ---- Elements ----

    fn insert(&mut self, category: Category, content: impl Into<String>) {
        self.elements
            .entry(category)
            .or_default()
            .push(content.into());
    }

    fn erase(&mut self, category: Category) {
        self.elements.shift_remove(&category);
    }

    fn remove(&mut self, category: Category, content: &str) -> R<()> {
        let values = self.elements.get_mut(&category).ok_or(EXC)?;
        let position = values.iter().position(|v| v == content).ok_or(EXC)?;
        values.remove(position);
        if values.is_empty() {
            self.elements.shift_remove(&category);
        }
        Ok(())
    }

    fn contains(&self, category: Category) -> bool {
        self.elements.get(&category).is_some_and(|v| !v.is_empty())
    }

    fn get(&self, category: Category) -> Vec<String> {
        self.elements.get(&category).cloned().unwrap_or_default()
    }

    // ---- Tokens ----

    fn add_token(&mut self, category: TokenCategory, content: String, enclosed: bool) {
        let id = self.next_id;
        self.next_id += 1;
        self.tokens.push(Token {
            id,
            category,
            content,
            enclosed,
        });
    }

    fn index(&self, id: Tid) -> R<usize> {
        self.tokens.iter().position(|t| t.id == id).ok_or(EXC)
    }

    fn tok(&self, id: Tid) -> &Token {
        self.tokens
            .iter()
            .find(|t| t.id == id)
            .expect("记号仍在列表中")
    }

    fn tok_mut(&mut self, id: Tid) -> &mut Token {
        self.tokens
            .iter_mut()
            .find(|t| t.id == id)
            .expect("记号仍在列表中")
    }

    fn category(&self, id: Tid) -> TokenCategory {
        self.tok(id).category
    }

    fn set_category(&mut self, id: Tid, category: TokenCategory) {
        self.tok_mut(id).category = category;
    }

    fn content(&self, id: Tid) -> String {
        self.tok(id).content.clone()
    }

    /// `Tokens.get_list(flags, begin, end)`。
    fn get_list(&self, flags: Option<u32>, begin: Option<Tid>, end: Option<Tid>) -> R<Vec<Tid>> {
        let begin_index = match begin {
            None => 0,
            Some(id) => self.index(id)?,
        };
        let end_index = match end {
            None => self.tokens.len(),
            Some(id) => self.index(id)?,
        };
        let stop = (end_index + 1).min(self.tokens.len());
        if begin_index >= stop {
            return Ok(Vec::new());
        }
        Ok(self.tokens[begin_index..stop]
            .iter()
            .filter(|t| flags.is_none_or(|f| t.check_flags(f)))
            .map(|t| t.id)
            .collect())
    }

    /// `Tokens.find(flags)`。
    fn find(&self, flags: u32) -> Option<Tid> {
        self.tokens
            .iter()
            .find(|t| t.check_flags(flags))
            .map(|t| t.id)
    }

    /// `Tokens.find_previous`：`token` 为首个记号时 Python 切片 `tokens[-1::-1]` 回绕为整个列表倒序。
    fn find_previous(&self, token: Option<Tid>, flags: u32) -> R<Option<Tid>> {
        let candidates: Vec<&Token> = match token {
            None => self.tokens.iter().rev().collect(),
            Some(id) => {
                let index = self.index(id)?;
                if index == 0 {
                    self.tokens.iter().rev().collect()
                } else {
                    self.tokens[..index].iter().rev().collect()
                }
            }
        };
        Ok(candidates
            .into_iter()
            .find(|t| t.check_flags(flags))
            .map(|t| t.id))
    }

    /// `Tokens.find_next`。
    fn find_next(&self, token: Option<Tid>, flags: u32) -> R<Option<Tid>> {
        let start = match token {
            None => 0,
            Some(id) => self.index(id)? + 1,
        };
        Ok(self
            .tokens
            .get(start..)
            .unwrap_or_default()
            .iter()
            .find(|t| t.check_flags(flags))
            .map(|t| t.id))
    }

    /// `Tokens.distance`。
    fn distance(&self, begin: Option<Tid>, end: Option<Tid>) -> R<i64> {
        let begin_index = match begin {
            None => 0,
            Some(id) => self.index(id)?,
        };
        let end_index = match end {
            None => self.tokens.len(),
            Some(id) => self.index(id)?,
        };
        let to_i64 = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        Ok(to_i64(end_index) - to_i64(begin_index))
    }

    // ---- 分词（tokenizer.py） ----

    fn tokenize(&mut self, filename: &str) -> R<bool> {
        const BRACKETS: [(char, char); 7] = [
            ('(', ')'),
            ('[', ']'),
            ('{', '}'),
            ('\u{300C}', '\u{300D}'),
            ('\u{300E}', '\u{300F}'),
            ('\u{3010}', '\u{3011}'),
            ('\u{FF08}', '\u{FF09}'),
        ];
        let mut text: Vec<char> = filename.chars().collect();
        let mut is_bracket_open = false;
        let mut matching_bracket: Option<char> = None;
        while !text.is_empty() {
            let bracket_index: Option<usize> = if is_bracket_open {
                matching_bracket.and_then(|m| text.iter().position(|c| *c == m))
            } else {
                let index = text
                    .iter()
                    .position(|c| BRACKETS.iter().any(|(open, _)| open == c));
                // 找不到时 Python 以 `text[-1]` 查找配对括号（不会是左括号）。
                let probe = index.map_or(text[text.len() - 1], |i| text[i]);
                matching_bracket = BRACKETS
                    .iter()
                    .find(|(open, _)| *open == probe)
                    .map(|(_, close)| *close);
                index
            };
            if bracket_index != Some(0) {
                let before: String = match bracket_index {
                    Some(i) => text[..i].iter().collect(),
                    None => text.iter().collect(),
                };
                self.tokenize_by_preidentified(&before, is_bracket_open)?;
            }
            if let Some(index) = bracket_index {
                self.add_token(TokenCategory::Bracket, text[index].to_string(), true);
                is_bracket_open = !is_bracket_open;
                text = text[index + 1..].to_vec();
            } else {
                text.clear();
            }
        }
        Ok(!self.tokens.is_empty())
    }

    /// `keyword_manager.peek`：预识别的固定关键字（插入元素并返回排序后的区间）。
    fn peek(&mut self, text: &[char]) -> Vec<(usize, usize)> {
        const ENTRIES: [(Category, &[&str]); 5] = [
            (Category::AudioTerm, &["Dual Audio", "Multi Audio"]),
            (Category::VideoTerm, &["H264", "H.264", "h264", "h.264"]),
            (Category::VideoResolution, &["480p", "720p", "1080p"]),
            (Category::Subtitles, &["Multiple Subtitle", "Multi Subs"]),
            (Category::Source, &["Blu-Ray"]),
        ];
        let mut found = Vec::new();
        for (category, keywords) in ENTRIES {
            for keyword in keywords {
                let needle: Vec<char> = keyword.chars().collect();
                if let Some(begin) = find_char_index(text, &needle) {
                    self.insert(category, *keyword);
                    found.push((begin, begin + needle.len()));
                }
            }
        }
        found.sort_unstable();
        found
    }

    fn tokenize_by_preidentified(&mut self, text: &str, enclosed: bool) -> R<()> {
        let chars: Vec<char> = text.chars().collect();
        let preidentified = self.peek(&chars);
        let mut last_end = 0usize;
        for (begin, end) in preidentified {
            if last_end != begin {
                let between = py::char_slice(&chars, last_end, begin);
                self.tokenize_by_delimiters(&between, enclosed)?;
            }
            self.add_token(
                TokenCategory::Identifier,
                py::char_slice(&chars, begin, end),
                enclosed,
            );
            last_end = end;
        }
        if last_end != chars.len() {
            let rest = py::char_slice(&chars, last_end, chars.len());
            self.tokenize_by_delimiters(&rest, enclosed)?;
        }
        Ok(())
    }

    fn tokenize_by_delimiters(&mut self, text: &str, enclosed: bool) -> R<()> {
        let mut pieces: Vec<String> = Vec::new();
        let mut current = String::new();
        for c in text.chars() {
            if self.delimiters.contains(&c) {
                pieces.push(std::mem::take(&mut current));
                pieces.push(c.to_string());
            } else {
                current.push(c);
            }
        }
        pieces.push(current);
        for piece in pieces {
            if piece.is_empty() {
                continue;
            }
            let is_delimiter = {
                let delims: String = self.delimiters.iter().collect();
                delims.contains(piece.as_str())
            };
            let category = if is_delimiter {
                TokenCategory::Delimiter
            } else {
                TokenCategory::Unknown
            };
            self.add_token(category, piece, enclosed);
        }
        self.validate_delimiter_tokens()
    }

    fn is_delimiter_token(&self, token: Option<Tid>) -> bool {
        token.is_some_and(|id| self.category(id) == TokenCategory::Delimiter)
    }

    fn is_unknown_token(&self, token: Option<Tid>) -> bool {
        token.is_some_and(|id| self.category(id) == TokenCategory::Unknown)
    }

    fn is_single_character_token(&self, token: Option<Tid>) -> bool {
        self.is_unknown_token(token)
            && token.is_some_and(|id| {
                let content = &self.tok(id).content;
                content.chars().count() == 1 && content != "-"
            })
    }

    /// `append_token_to`：`append_to` 为 `None` 时 Python 抛出异常。
    fn append_token_to(&mut self, token: Tid, append_to: Option<Tid>) -> R<()> {
        let target = append_to.ok_or(EXC)?;
        let content = self.content(token);
        self.tok_mut(target).content.push_str(&content);
        self.set_category(token, TokenCategory::Invalid);
        Ok(())
    }

    fn validate_delimiter_tokens(&mut self) -> R<()> {
        let snapshot = self.get_list(None, None, None)?;
        for id in snapshot {
            if self.category(id) != TokenCategory::Delimiter {
                continue;
            }
            let delimiter = self.content(id);
            let prev = self.find_previous(Some(id), flags::VALID)?;
            let mut next = self.find_next(Some(id), flags::VALID)?;
            if delimiter != " " && delimiter != "_" {
                if self.is_single_character_token(prev) {
                    self.append_token_to(id, prev)?;
                    while self.is_unknown_token(next) {
                        let current = next.ok_or(EXC)?;
                        self.append_token_to(current, prev)?;
                        next = self.find_next(Some(current), flags::VALID)?;
                        if self.is_delimiter_token(next)
                            && next.is_some_and(|n| self.tok(n).content == delimiter)
                        {
                            let current = next.ok_or(EXC)?;
                            self.append_token_to(current, prev)?;
                            next = self.find_next(Some(current), flags::VALID)?;
                        }
                    }
                    continue;
                }
                if self.is_single_character_token(next) {
                    self.append_token_to(id, prev)?;
                    self.append_token_to(next.ok_or(EXC)?, prev)?;
                    continue;
                }
            }
            if self.is_unknown_token(prev) && self.is_delimiter_token(next) {
                let next_delimiter = self.content(next.ok_or(EXC)?);
                if delimiter != next_delimiter
                    && delimiter != ","
                    && (next_delimiter == " " || next_delimiter == "_")
                {
                    self.append_token_to(id, prev)?;
                }
            } else if self.is_delimiter_token(prev) && self.is_delimiter_token(next) {
                let prev_delimiter = self.content(prev.ok_or(EXC)?);
                let next_delimiter = self.content(next.ok_or(EXC)?);
                if prev_delimiter == next_delimiter && prev_delimiter != delimiter {
                    self.set_category(id, TokenCategory::Unknown);
                }
            }
            if (delimiter == "&" || delimiter == "+")
                && self.is_unknown_token(prev)
                && self.is_unknown_token(next)
            {
                let (p, n) = (prev.ok_or(EXC)?, next.ok_or(EXC)?);
                if py::isdigit(&self.tok(p).content) && py::isdigit(&self.tok(n).content) {
                    self.append_token_to(id, prev)?;
                    self.append_token_to(n, prev)?;
                }
            }
        }
        self.tokens.retain(|t| t.category != TokenCategory::Invalid);
        Ok(())
    }

    // ---- parser_helper.py ----

    fn check_anime_season_keyword(&mut self, token: Tid) -> R<bool> {
        let previous = self.find_previous(Some(token), flags::NOT_DELIMITER)?;
        if let Some(previous) = previous
            && let Some(number) = ordinal_number(&self.tok(previous).content)
        {
            self.insert(Category::AnimeSeason, number);
            self.set_category(previous, TokenCategory::Identifier);
            self.set_category(token, TokenCategory::Identifier);
            return Ok(true);
        }
        let next = self.find_next(Some(token), flags::NOT_DELIMITER)?;
        if let Some(next) = next
            && py::isdigit(&self.tok(next).content)
        {
            let content = self.content(next);
            self.insert(Category::AnimeSeason, content);
            self.set_category(token, TokenCategory::Identifier);
            self.set_category(next, TokenCategory::Identifier);
            return Ok(true);
        }
        Ok(false)
    }

    fn is_token_isolated(&self, token: Tid) -> R<bool> {
        let previous = self
            .find_previous(Some(token), flags::NOT_DELIMITER)?
            .ok_or(EXC)?;
        if self.category(previous) != TokenCategory::Bracket {
            return Ok(false);
        }
        let next = self
            .find_next(Some(token), flags::NOT_DELIMITER)?
            .ok_or(EXC)?;
        Ok(self.category(next) == TokenCategory::Bracket)
    }

    fn build_element(
        &mut self,
        category: Category,
        begin: Option<Tid>,
        end: Option<Tid>,
        keep_delimiters: bool,
    ) -> R<()> {
        let mut element = String::new();
        for id in self.get_list(None, begin, end)? {
            match self.category(id) {
                TokenCategory::Unknown => {
                    element.push_str(&self.tok(id).content);
                    self.set_category(id, TokenCategory::Identifier);
                }
                TokenCategory::Bracket => element.push_str(&self.tok(id).content),
                TokenCategory::Delimiter => {
                    let delimiter = self.content(id);
                    if keep_delimiters {
                        element.push_str(&delimiter);
                    } else if Some(id) != begin && Some(id) != end {
                        if delimiter == "," || delimiter == "&" {
                            element.push_str(&delimiter);
                        } else {
                            element.push(' ');
                        }
                    }
                }
                _ => {}
            }
        }
        let element = if keep_delimiters {
            element
        } else {
            py::strip_chars(&element, &format!(" {DASHES}")).to_owned()
        };
        if !element.is_empty() {
            self.insert(category, element);
        }
        Ok(())
    }

    // ---- parser_number.py ----

    fn set_episode_number(&mut self, number: &str, token: Tid, validate: bool) -> R<bool> {
        if validate && !is_valid_episode_number(number) {
            return Ok(false);
        }
        self.set_category(token, TokenCategory::Identifier);
        let mut category = Category::EpisodeNumber;
        if self.check_alt_number {
            let episode_number = self
                .get(Category::EpisodeNumber)
                .into_iter()
                .next()
                .ok_or(EXC)?;
            let (new, old) = (str2int(number), str2int(&episode_number));
            match new.cmp(&old) {
                std::cmp::Ordering::Greater => category = Category::EpisodeNumberAlt,
                std::cmp::Ordering::Less => {
                    self.remove(Category::EpisodeNumber, &episode_number)?;
                    self.insert(Category::EpisodeNumberAlt, episode_number);
                }
                std::cmp::Ordering::Equal => return Ok(false),
            }
        }
        self.insert(category, number);
        Ok(true)
    }

    fn set_alternative_episode_number(&mut self, number: &str, token: Tid) {
        self.insert(Category::EpisodeNumberAlt, number);
        self.set_category(token, TokenCategory::Identifier);
    }

    fn check_extent_keyword(&mut self, category: Category, token: Tid) -> R<bool> {
        let next = self
            .find_next(Some(token), flags::NOT_DELIMITER)?
            .ok_or(EXC)?;
        if self.category(next) == TokenCategory::Unknown
            && find_number_in_string(&self.tok(next).content).is_some()
        {
            let content = self.content(next);
            match category {
                Category::EpisodeNumber => {
                    if !self.match_episode_patterns(&content, next)? {
                        self.set_episode_number(&content, next, false)?;
                    }
                }
                Category::VolumeNumber => {
                    if !self.match_volume_patterns(&content, next)? {
                        self.set_volume_number(&content, next, false)?;
                    }
                }
                _ => return Ok(false),
            }
            self.set_category(token, TokenCategory::Identifier);
            return Ok(true);
        }
        Ok(false)
    }

    fn number_comes_after_prefix(&mut self, category: Category, token: Tid) -> R<bool> {
        let content = self.content(token);
        let number_begin = find_number_in_string(&content);
        let prefix = chars_until(&content, number_begin);
        if KEYWORDS.find(&normalize(&prefix), category).is_some() {
            let number = chars_from(&content, number_begin);
            match category {
                Category::EpisodePrefix => {
                    if self.match_episode_patterns(&number, token)? {
                        return Ok(true);
                    }
                    return self.set_episode_number(&number, token, false);
                }
                Category::VolumePrefix => {
                    if self.match_volume_patterns(&number, token)? {
                        return Ok(true);
                    }
                    return self.set_volume_number(&number, token, false);
                }
                Category::AnimeSeasonPrefix => return Ok(self.set_season_number(&number, token)),
                _ => {}
            }
        }
        Ok(false)
    }

    fn number_comes_before_another_number(&mut self, token: Tid) -> R<bool> {
        let Some(separator) = self.find_next(Some(token), flags::NOT_DELIMITER)? else {
            return Ok(false);
        };
        let separator_text = self.content(separator);
        if separator_text == "&" || separator_text == "of" {
            let other = self.find_next(Some(separator), flags::NOT_DELIMITER)?;
            if let Some(other) = other
                && py::isdigit(&self.tok(other).content)
            {
                let content = self.content(token);
                self.set_episode_number(&content, token, false)?;
                if separator_text == "&" {
                    let other_content = self.content(other);
                    self.set_episode_number(&other_content, token, false)?;
                }
                self.set_category(separator, TokenCategory::Identifier);
                self.set_category(other, TokenCategory::Identifier);
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn search_for_episode_patterns(&mut self, tokens: &[Tid]) -> R<bool> {
        for &token in tokens {
            let content = self.content(token);
            let numeric_front = content.chars().next().ok_or(EXC)?;
            if py::char_isdigit(numeric_front) {
                if self.number_comes_before_another_number(token)? {
                    return Ok(true);
                }
            } else {
                if self.number_comes_after_prefix(Category::EpisodePrefix, token)? {
                    return Ok(true);
                }
                if self.number_comes_after_prefix(Category::VolumePrefix, token)? {
                    continue;
                }
                if self.number_comes_after_prefix(Category::AnimeSeasonPrefix, token)? {
                    continue;
                }
            }
            let content = self.content(token);
            if self.match_episode_patterns(&content, token)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn match_single_episode_pattern(&mut self, word: &str, token: Tid) -> R<bool> {
        if let Some(caps) = SINGLE_EPISODE_RE.captures(word) {
            let (episode, version) = (group(&caps, 1), group(&caps, 2));
            self.set_episode_number(&episode.unwrap_or_default(), token, false)?;
            self.insert(Category::ReleaseVersion, version.unwrap_or_default());
            return Ok(true);
        }
        Ok(false)
    }

    fn match_multi_episode_pattern(&mut self, word: &str, token: Tid) -> R<bool> {
        if let Some(caps) = MULTI_EPISODE_RE.captures(word) {
            let lower = group(&caps, 1).unwrap_or_default();
            let upper = group(&caps, 3).unwrap_or_default();
            let (v1, v2) = (group(&caps, 2), group(&caps, 4));
            let lower_int = int(&lower)?;
            let upper_int = int(&upper)?;
            if lower_int < upper_int && self.set_episode_number(&lower, token, true)? {
                self.set_episode_number(&upper, token, false)?;
                if let Some(version) = v1.filter(|v| !v.is_empty()) {
                    self.insert(Category::ReleaseVersion, version);
                }
                if let Some(version) = v2.filter(|v| !v.is_empty()) {
                    self.insert(Category::ReleaseVersion, version);
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn match_season_and_episode_pattern(&mut self, word: &str, token: Tid) -> R<bool> {
        if let Some(caps) = SEASON_EPISODE_RE.captures(word) {
            let groups: Vec<Option<String>> = (1..=5).map(|i| group(&caps, i)).collect();
            self.insert(Category::AnimeSeason, groups[0].clone().unwrap_or_default());
            if let Some(season) = groups[1].clone().filter(|v| !v.is_empty()) {
                self.insert(Category::AnimeSeason, season);
            }
            self.set_episode_number(&groups[2].clone().unwrap_or_default(), token, false)?;
            if let Some(episode) = groups[3].clone().filter(|v| !v.is_empty()) {
                self.set_episode_number(&episode, token, false)?;
            }
            if let Some(version) = groups[4].clone().filter(|v| !v.is_empty()) {
                self.insert(Category::ReleaseVersion, version);
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn match_type_and_episode_pattern(&mut self, word: &str, token: Tid) -> R<bool> {
        let number_begin = find_number_in_string(word);
        let prefix = chars_until(word, number_begin);
        let Some(keyword) = KEYWORDS.find(&normalize(&prefix), Category::AnimeType) else {
            return Ok(false);
        };
        self.insert(Category::AnimeType, prefix.clone());
        let number = chars_from(word, number_begin);
        if self.match_episode_patterns(&number, token)?
            || self.set_episode_number(&number, token, true)?
        {
            let index = self.index(token)?;
            let enclosed = self.tok(token).enclosed;
            self.tok_mut(token).content = number;
            let id = self.next_id;
            self.next_id += 1;
            self.tokens.insert(
                index,
                Token {
                    id,
                    category: if keyword.options.identifiable {
                        TokenCategory::Identifier
                    } else {
                        TokenCategory::Unknown
                    },
                    content: prefix,
                    enclosed,
                },
            );
            return Ok(true);
        }
        Ok(false)
    }

    fn match_fractional_episode_pattern(&mut self, word: &str, token: Tid) -> R<bool> {
        if FRACTIONAL_RE.is_match(word) && self.set_episode_number(word, token, true)? {
            return Ok(true);
        }
        Ok(false)
    }

    fn match_partial_episode_pattern(&mut self, word: &str, token: Tid) -> R<bool> {
        let suffix = chars_from(word, find_non_number_in_string(word));
        let valid = suffix.chars().count() == 1 && "ABCabc".contains(suffix.as_str());
        if valid && self.set_episode_number(word, token, true)? {
            return Ok(true);
        }
        Ok(false)
    }

    fn match_number_sign_pattern(&mut self, word: &str, token: Tid) -> R<bool> {
        if !word.starts_with('#') {
            return Ok(false);
        }
        if let Some(caps) = NUMBER_SIGN_RE.captures(word) {
            let (first, second, version) = (group(&caps, 1), group(&caps, 2), group(&caps, 3));
            if self.set_episode_number(&first.unwrap_or_default(), token, true)? {
                if let Some(second) = second.filter(|v| !v.is_empty()) {
                    self.set_episode_number(&second, token, true)?;
                }
                if let Some(version) = version.filter(|v| !v.is_empty()) {
                    self.insert(Category::ReleaseVersion, version);
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn match_japanese_counter_pattern(&mut self, word: &str, token: Tid) -> R<bool> {
        if !word.ends_with('\u{8A71}') {
            return Ok(false);
        }
        if let Some(caps) = JAPANESE_COUNTER_RE.captures(word)
            && self.set_episode_number(&group(&caps, 1).unwrap_or_default(), token, false)?
        {
            return Ok(true);
        }
        Ok(false)
    }

    fn match_episode_patterns(&mut self, word: &str, token: Tid) -> R<bool> {
        if py::isdigit(word) {
            return Ok(false);
        }
        let word = py::strip_chars(word, " -").to_owned();
        let first = word.chars().next().ok_or(EXC)?;
        let last = word.chars().last().ok_or(EXC)?;
        let numeric_front = py::char_isdigit(first);
        let numeric_back = py::char_isdigit(last);
        if numeric_front && numeric_back && self.match_single_episode_pattern(&word, token)? {
            return Ok(true);
        }
        if numeric_front && numeric_back && self.match_multi_episode_pattern(&word, token)? {
            return Ok(true);
        }
        if numeric_back && self.match_season_and_episode_pattern(&word, token)? {
            return Ok(true);
        }
        if !numeric_front && self.match_type_and_episode_pattern(&word, token)? {
            return Ok(true);
        }
        if numeric_front && numeric_back && self.match_fractional_episode_pattern(&word, token)? {
            return Ok(true);
        }
        if numeric_front && !numeric_back && self.match_partial_episode_pattern(&word, token)? {
            return Ok(true);
        }
        if numeric_back && self.match_number_sign_pattern(&word, token)? {
            return Ok(true);
        }
        if numeric_front && self.match_japanese_counter_pattern(&word, token)? {
            return Ok(true);
        }
        Ok(false)
    }

    fn set_volume_number(&mut self, number: &str, token: Tid, validate: bool) -> R<bool> {
        if validate && int(number)? > BigInt::from_i64(VOLUME_NUMBER_MAX) {
            return Ok(false);
        }
        self.insert(Category::VolumeNumber, number);
        self.set_category(token, TokenCategory::Identifier);
        Ok(true)
    }

    fn match_volume_patterns(&mut self, word: &str, token: Tid) -> R<bool> {
        if py::isdigit(word) {
            return Ok(false);
        }
        let word = py::strip_chars(word, " -").to_owned();
        let first = word.chars().next().ok_or(EXC)?;
        let last = word.chars().last().ok_or(EXC)?;
        let numeric = py::char_isdigit(first) && py::char_isdigit(last);
        if numeric && let Some(caps) = SINGLE_VOLUME_RE.captures(&word) {
            let (volume, version) = (group(&caps, 1), group(&caps, 2));
            self.set_volume_number(&volume.unwrap_or_default(), token, false)?;
            self.insert(Category::ReleaseVersion, version.unwrap_or_default());
            return Ok(true);
        }
        if numeric && let Some(caps) = MULTI_VOLUME_RE.captures(&word) {
            let lower = group(&caps, 1).unwrap_or_default();
            let upper = group(&caps, 2).unwrap_or_default();
            let version = group(&caps, 3);
            if int(&lower)? < int(&upper)? && self.set_volume_number(&lower, token, true)? {
                self.set_volume_number(&upper, token, false)?;
                if let Some(version) = version.filter(|v| !v.is_empty()) {
                    self.insert(Category::ReleaseVersion, version);
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn set_season_number(&mut self, number: &str, token: Tid) -> bool {
        if !py::isdigit(number) {
            return false;
        }
        self.insert(Category::AnimeSeason, number);
        self.set_category(token, TokenCategory::Identifier);
        true
    }

    fn search_for_equivalent_numbers(&mut self, tokens: &[Tid]) -> R<bool> {
        for &token in tokens {
            if self.is_token_isolated(token)? || !is_valid_episode_number(&self.tok(token).content)
            {
                continue;
            }
            let next = self.find_next(Some(token), flags::NOT_DELIMITER)?;
            let Some(next) = next.filter(|n| self.category(*n) == TokenCategory::Bracket) else {
                continue;
            };
            let next = self.find_next(Some(next), flags::ENCLOSED | flags::NOT_DELIMITER)?;
            let Some(next) = next.filter(|n| self.category(*n) == TokenCategory::Unknown) else {
                continue;
            };
            if !self.is_token_isolated(next)?
                || !py::isdigit(&self.tok(next).content)
                || !is_valid_episode_number(&self.tok(next).content)
            {
                continue;
            }
            let a = int(&self.tok(token).content)?;
            let b = int(&self.tok(next).content)?;
            // `min`/`max` 在相等时都返回第一个参数。
            let episode = if b < a { next } else { token };
            let alt = if b > a { next } else { token };
            let episode_content = self.content(episode);
            self.set_episode_number(&episode_content, episode, false)?;
            let alt_content = self.content(alt);
            self.set_alternative_episode_number(&alt_content, alt);
            return Ok(true);
        }
        Ok(false)
    }

    fn search_for_separated_numbers(&mut self, tokens: &[Tid]) -> R<bool> {
        for &token in tokens {
            let previous = self
                .find_previous(Some(token), flags::NOT_DELIMITER)?
                .ok_or(EXC)?;
            if self.category(previous) == TokenCategory::Unknown
                && is_dash_character(&self.tok(previous).content)
            {
                let content = self.content(token);
                if self.set_episode_number(&content, token, true)? {
                    self.set_category(previous, TokenCategory::Identifier);
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn search_for_isolated_episode_numbers(&mut self, tokens: &[Tid]) -> R<bool> {
        for &token in tokens {
            if !self.tok(token).enclosed || !self.is_token_isolated(token)? {
                continue;
            }
            let content = self.content(token);
            if self.set_episode_number(&content, token, true)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn search_for_last_number(&mut self, tokens: &[Tid]) -> R<bool> {
        for &token in tokens {
            let index = self.index(token)?;
            if index == 0 || self.tok(token).enclosed {
                continue;
            }
            if self.tokens[..index]
                .iter()
                .all(|t| t.enclosed || t.category == TokenCategory::Delimiter)
            {
                continue;
            }
            let previous = self
                .find_previous(Some(token), flags::NOT_DELIMITER)?
                .ok_or(EXC)?;
            if self.category(previous) == TokenCategory::Unknown {
                let lower = self.tok(previous).content.to_lowercase();
                if lower == "movie" || lower == "part" {
                    continue;
                }
            }
            let content = self.content(token);
            if self.set_episode_number(&content, token, true)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // ---- parser.py ----

    fn search_for_keywords(&mut self) -> R<()> {
        for token in self.get_list(Some(flags::UNKNOWN), None, None)? {
            let mut word = py::strip_chars(&self.tok(token).content, " -").to_owned();
            if word.is_empty() {
                continue;
            }
            if word.chars().count() != 8 && py::isdigit(&word) {
                continue;
            }
            let mut category = Category::Unknown;
            let keyword = KEYWORDS.find(&normalize(&word), Category::Unknown);
            if let Some(keyword) = keyword {
                category = keyword.category;
                if !category.is_searchable() || !keyword.options.searchable {
                    continue;
                }
                if category.is_singular() && self.contains(category) {
                    continue;
                }
                match category {
                    Category::AnimeSeasonPrefix => {
                        self.check_anime_season_keyword(token)?;
                        continue;
                    }
                    Category::EpisodePrefix => {
                        if keyword.options.valid {
                            self.check_extent_keyword(Category::EpisodeNumber, token)?;
                        }
                        continue;
                    }
                    Category::ReleaseVersion => {
                        word = word.chars().skip(1).collect();
                    }
                    Category::VolumePrefix => {
                        self.check_extent_keyword(Category::VolumeNumber, token)?;
                        continue;
                    }
                    _ => {}
                }
            } else if !self.contains(Category::FileChecksum) && is_crc32(&word) {
                category = Category::FileChecksum;
            } else if !self.contains(Category::VideoResolution) && RESOLUTION_RE.is_match(&word) {
                category = Category::VideoResolution;
            }
            if category != Category::Unknown {
                self.insert(category, word);
                if keyword.is_none_or(|k| k.options.identifiable) {
                    self.set_category(token, TokenCategory::Identifier);
                }
            }
        }
        Ok(())
    }

    fn search_for_isolated_numbers(&mut self) -> R<()> {
        for token in self.get_list(Some(flags::UNKNOWN), None, None)? {
            if !py::isdigit(&self.tok(token).content) || !self.is_token_isolated(token)? {
                continue;
            }
            let content = self.content(token);
            let number = int(&content)?;
            if number >= BigInt::from_i64(ANIME_YEAR_MIN)
                && number <= BigInt::from_i64(ANIME_YEAR_MAX)
                && !self.contains(Category::AnimeYear)
            {
                self.insert(Category::AnimeYear, content);
                self.set_category(token, TokenCategory::Identifier);
                continue;
            }
            if [480, 720, 1080]
                .iter()
                .any(|v| number == BigInt::from_i64(*v))
                && !self.contains(Category::VideoResolution)
            {
                self.insert(Category::VideoResolution, content);
                self.set_category(token, TokenCategory::Identifier);
            }
        }
        Ok(())
    }

    fn search_for_episode_number(&mut self) -> R<()> {
        let tokens: Vec<Tid> = self
            .get_list(Some(flags::UNKNOWN), None, None)?
            .into_iter()
            .filter(|id| find_number_in_string(&self.tok(*id).content).is_some())
            .collect();
        if tokens.is_empty() {
            return Ok(());
        }
        self.check_alt_number = self.contains(Category::EpisodeNumber);
        if self.search_for_episode_patterns(&tokens)? {
            return Ok(());
        }
        if self.contains(Category::EpisodeNumber) {
            return Ok(());
        }
        let tokens: Vec<Tid> = tokens
            .into_iter()
            .filter(|id| py::isdigit(&self.tok(*id).content))
            .collect();
        if tokens.is_empty() {
            return Ok(());
        }
        if self.search_for_equivalent_numbers(&tokens)? {
            return Ok(());
        }
        if self.search_for_separated_numbers(&tokens)? {
            return Ok(());
        }
        if self.search_for_isolated_episode_numbers(&tokens)? {
            return Ok(());
        }
        self.search_for_last_number(&tokens)?;
        Ok(())
    }

    fn search_for_anime_title(&mut self) -> R<()> {
        let mut enclosed_title = false;
        let mut token_begin = self.find(flags::NOT_ENCLOSED | flags::UNKNOWN);
        if token_begin.is_none() {
            enclosed_title = true;
            token_begin = Some(self.tokens.first().ok_or(EXC)?.id);
            let mut skipped_previous_group = false;
            while token_begin.is_some() {
                token_begin = self.find_next(token_begin, flags::UNKNOWN)?;
                let Some(begin) = token_begin else {
                    break;
                };
                if is_mostly_latin_string(&self.tok(begin).content)? && skipped_previous_group {
                    break;
                }
                token_begin = self.find_next(token_begin, flags::BRACKET)?;
                skipped_previous_group = true;
            }
        }
        let Some(token_begin) = token_begin else {
            return Ok(());
        };
        let mut token_end = self.find_next(
            Some(token_begin),
            flags::IDENTIFIER
                | if enclosed_title {
                    flags::BRACKET
                } else {
                    flags::NONE
                },
        )?;
        if !enclosed_title {
            let mut last_bracket = token_end;
            let mut bracket_open = false;
            for id in self.get_list(Some(flags::BRACKET), Some(token_begin), token_end)? {
                last_bracket = Some(id);
                bracket_open = !bracket_open;
            }
            if bracket_open {
                token_end = last_bracket;
            }
        }
        if !enclosed_title {
            let mut token = self.find_previous(token_end, flags::NOT_DELIMITER)?;
            let mut steps = 0usize;
            loop {
                steps += 1;
                if steps > self.tokens.len() * 2 + 2 {
                    return Err(Error::NonTerminating);
                }
                let current = token.ok_or(EXC)?;
                if self.category(current) != TokenCategory::Bracket
                    || self.tok(current).content == ")"
                {
                    break;
                }
                token = self.find_previous(Some(current), flags::BRACKET)?;
                if let Some(found) = token {
                    token_end = Some(found);
                    token = self.find_previous(token_end, flags::NOT_DELIMITER)?;
                }
            }
        }
        let token_end = self.find_previous(token_end, flags::VALID)?;
        self.build_element(Category::AnimeTitle, Some(token_begin), token_end, false)
    }

    fn search_for_release_group(&mut self) -> R<()> {
        let mut token_end: Option<Tid> = None;
        loop {
            let token_begin = if token_end.is_some() {
                self.find_next(token_end, flags::ENCLOSED | flags::UNKNOWN)?
            } else {
                self.find(flags::ENCLOSED | flags::UNKNOWN)
            };
            let Some(token_begin) = token_begin else {
                return Ok(());
            };
            token_end = self.find_next(Some(token_begin), flags::BRACKET | flags::IDENTIFIER)?;
            let Some(end) = token_end else {
                return Ok(());
            };
            if self.category(end) != TokenCategory::Bracket {
                continue;
            }
            let previous = self.find_previous(Some(token_begin), flags::NOT_DELIMITER)?;
            if previous.is_some_and(|p| self.category(p) != TokenCategory::Bracket) {
                continue;
            }
            let end = self.find_previous(Some(end), flags::VALID)?;
            return self.build_element(Category::ReleaseGroup, Some(token_begin), end, true);
        }
    }

    fn search_for_episode_title(&mut self) -> R<()> {
        let mut token_end: Option<Tid> = None;
        loop {
            let token_begin = if token_end.is_some() {
                self.find_next(token_end, flags::NOT_ENCLOSED | flags::UNKNOWN)?
            } else {
                self.find(flags::NOT_ENCLOSED | flags::UNKNOWN)
            };
            let Some(token_begin) = token_begin else {
                return Ok(());
            };
            token_end = self.find_next(Some(token_begin), flags::BRACKET | flags::IDENTIFIER)?;
            if self.distance(Some(token_begin), token_end)? <= 2
                && is_dash_character(&self.tok(token_begin).content)
            {
                // `token_end` 为 `None` 时 Python 下一轮会从头找到同一个记号，永远循环。
                if token_end.is_none() {
                    return Err(Error::NonTerminating);
                }
                continue;
            }
            if let Some(end) = token_end
                && self.category(end) == TokenCategory::Bracket
            {
                token_end = self.find_previous(Some(end), flags::VALID)?;
            }
            return self.build_element(Category::EpisodeTitle, Some(token_begin), token_end, false);
        }
    }

    fn validate_elements(&mut self) -> R<()> {
        if self.contains(Category::AnimeType) && self.contains(Category::EpisodeTitle) {
            let episode_title = self
                .get(Category::EpisodeTitle)
                .into_iter()
                .next()
                .ok_or(EXC)?;
            for anime_type in self.get(Category::AnimeType) {
                if anime_type == episode_title {
                    self.erase(Category::EpisodeTitle);
                } else if episode_title.contains(&anime_type)
                    && KEYWORDS
                        .find(&normalize(&anime_type), Category::AnimeType)
                        .is_some()
                {
                    self.remove(Category::AnimeType, &anime_type)?;
                }
            }
        }
        Ok(())
    }

    fn parse(&mut self) -> R<bool> {
        self.search_for_keywords()?;
        self.search_for_isolated_numbers()?;
        self.search_for_episode_number()?;
        self.search_for_anime_title()?;
        if !self.contains(Category::ReleaseGroup) {
            self.search_for_release_group()?;
        }
        if self.contains(Category::EpisodeNumber) {
            self.search_for_episode_title()?;
        }
        self.validate_elements()?;
        Ok(!self.elements.is_empty())
    }
}

/// `Elements.get_dictionary()`：单值列表折叠为该值。
#[must_use]
pub fn dictionary(elements: &Elements) -> serde_json::Map<String, serde_json::Value> {
    elements
        .iter()
        .map(|(category, values)| {
            let value = if values.len() == 1 {
                serde_json::Value::String(values[0].clone())
            } else {
                serde_json::Value::Array(
                    values
                        .iter()
                        .cloned()
                        .map(serde_json::Value::String)
                        .collect(),
                )
            };
            (category.value().to_owned(), value)
        })
        .collect()
}

/// `remove_extension_from_filename`。
fn remove_extension(filename: &str) -> (String, Option<String>) {
    let Some((name, extension)) = filename.rsplit_once('.') else {
        return (filename.to_owned(), None);
    };
    if extension.chars().count() > 4 || !py::isalnum(extension) {
        return (filename.to_owned(), None);
    }
    if KEYWORDS
        .find(&normalize(extension), Category::FileExtension)
        .is_none()
    {
        return (filename.to_owned(), None);
    }
    (name.to_owned(), Some(extension.to_owned()))
}

/// `anitopy.parse(filename)`（默认选项）。
///
/// # Errors
///
/// Python 解析过程中抛出异常时返回 [`Error`]。
pub fn parse(filename: &str) -> Result<Option<Elements>, Error> {
    let mut state = State {
        tokens: Vec::new(),
        next_id: 0,
        elements: Elements::new(),
        check_alt_number: false,
        delimiters: " _.&+,|".chars().collect(),
    };
    state.insert(Category::FileName, filename);
    let (filename, extension) = remove_extension(filename);
    if let Some(extension) = extension.filter(|e| !e.is_empty()) {
        state.insert(Category::FileExtension, extension);
    }
    if filename.is_empty() {
        return Ok(None);
    }
    if !state.tokenize(&filename)? {
        return Ok(None);
    }
    if !state.parse()? {
        return Ok(None);
    }
    Ok(Some(state.elements))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn episode(name: &str) -> Option<Vec<String>> {
        parse(name)
            .ok()
            .flatten()
            .and_then(|e| e.get(&Category::EpisodeNumber).cloned())
    }

    #[test]
    fn parses_common_names() {
        assert_eq!(
            episode("[HorribleSubs] Boku no Hero Academia - 73 [1080p].mkv"),
            Some(vec!["73".into()])
        );
        assert_eq!(
            episode("Show.S01E01-E02.1080p.mkv"),
            Some(vec!["01".into(), "02".into()])
        );
        assert_eq!(episode("Anime 3 05.mkv"), Some(vec!["3".into()]));
        assert_eq!(episode("01.mkv"), None);
    }
}
