//! 集数定位模板推荐（Python `app/application/formatting.py` 的 `EpisodeFormatRuleHelper` 与
//! `app/chain/transfer/format.py` 的 `recommend_episode_format`）。
//!
//! 先按启用的自定义规则（系统配置 `EpisodeFormatRuleTable`）匹配样本文件名并生成模板；没有规则命中时智能分析：
//! 以 [`crate::anitopy`] 的集数为第一候选、正则兜底，与原生识别（`MetaInfoPath`）交叉校验，按集数前缀多数派
//! 选基准样本，生成 `{ep}` 模板，必要时在集数后插入 `{a}`/`{b}`/`{c}` 变量占位符，最后用 `FormatParser`
//! 回放校验。所有下标与 Python 一样按字符（码点）计算。

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use fancy_regex::Regex;
use mp_meta::{MetaInfo, ParseOptions, parse_metainfo_path};
use mp_storage::{FileItem, LocalStorage};
use mp_transfer_flow::files::{FileRules, name_text, path_text, posix};
use mp_transfer_flow::format::FormatParser;
use serde_json::{Map, Value};

use crate::anitopy;
use crate::py;

/// 字符区间（左闭右开，按码点计）。
pub type Span = (usize, usize);

const MIN_MEDIA_FILE_SIZE_BYTES: i64 = 100 * 1024 * 1024;
const MIN_AUTO_VALID_MEDIA_COVERAGE: f64 = 0.6;

/// Python `\s`（`str.isspace`）比 Rust Unicode `White_Space` 多出 U+001C..U+001F。
const PY_SPACE: &str = r"\s\x{1C}-\x{1F}";

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("集数推荐正则")
}

static EP_RANGE_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?<![A-Za-z0-9])[Ee][Pp]?(\d{1,4}(?:-[Ee]?[Pp]?\d{1,4})+)(?!\d)"));
static EP_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?<![A-Za-z0-9])[Ee][Pp]?(\d{1,4})(?!\d)"));
static SEASON_EP_RANGE_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"[Ss]\d{1,4}[Ee][Pp]?(\d{1,4}(?:-[Ee]?[Pp]?\d{1,4})+)(?!\d)"));
static SEASON_EP_RE: LazyLock<Regex> = LazyLock::new(|| re(r"[Ss]\d{1,4}[Ee][Pp]?(\d{1,4})(?!\d)"));
static HASH_EP_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?<!\d)#(\d{1,4})(?!\d)"));
static BRACKET_EP_RE: LazyLock<Regex> = LazyLock::new(|| re(r"[\[【](\d{1,4})[\]】]"));
static FALLBACK_BRACKET_EP_RE: LazyLock<Regex> = LazyLock::new(|| re(r"[\[【](\d{1,3})[\]】]"));
static FALLBACK_EPISODE_RE: LazyLock<Regex> = LazyLock::new(|| re(r"第(\d{1,4})[話话]"));
static FALLBACK_EPISODE_JI_RE: LazyLock<Regex> = LazyLock::new(|| re(r"第(\d{1,4})集"));
static FALLBACK_PERIOD_RE: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"。(\d{{1,4}})[{PY_SPACE}]")));
static CJK_EP_RE: LazyLock<Regex> = LazyLock::new(|| re(r"第(\d{1,4})(?:[話话集])"));
static SPECIAL_SAMPLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        concat!(
            r"(?i)\[(?:",
            r"SP\d+",
            r"|NC(?:OP|ED)(?:[_{s}-]*EP\d+)?(?:[{s}]+VER\.\d+)?",
            r"|OP",
            r"|ED",
            r"|MENU(?:\d+|OVA)?",
            r"|OVA(?:[{s}]+TRAILER)?",
            r"|OAD",
            r"|PV\d*",
            r"|CM(?:\d+| COLLECTION)?",
            r"|TRAILER",
            r"|WEB PREVIEW(?:[{s}]+\d+)?",
            r"|SERIES REVIEW",
            r"|TABLE GAME",
            r"|TV SPOTS?",
            r"|\d+\((?:OVA|OAD|SP)\d+\)",
            r")\]"
        ),
        s = PY_SPACE
    ))
});
static EP_PREFIX_STRIP_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[Ee][Pp]?").expect("集数前缀正则"));
static DIGITS_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\d{1,4}").expect("数字正则"));
static PCRE_NAMED_GROUP_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\(\?<([a-zA-Z_][a-zA-Z0-9_]*)>").expect("命名组正则"));

/// 集数定位规则（`EpisodeFormatRule`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeFormatRule {
    /// 显示名称。
    pub name: String,
    /// 是否启用。
    pub enabled: bool,
    /// 展示顺序。
    pub order: i64,
    /// 剧集名称匹配表达式。
    pub pattern: String,
    /// 最小文件大小（MiB）。
    pub min_file_size_mb: i64,
}

impl EpisodeFormatRule {
    /// pydantic 校验单条规则（宽松模式）；无效时为 `None`。
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        use mp_auth::lax;
        let Value::Object(item) = value else {
            return None;
        };
        let required_str = |key: &str| match item.get(key) {
            Some(Value::String(text)) => Some(text.clone()),
            _ => None,
        };
        let name = required_str("name")?;
        let pattern = required_str("pattern")?;
        let enabled = match item.get("enabled") {
            None => true,
            Some(value) => lax::lax_bool(value).ok()?,
        };
        let int_field = |key: &str| match item.get(key) {
            None => Some(0),
            Some(Value::Null) => None,
            Some(value) => lax::optional_int(Some(value)).ok().flatten(),
        };
        Some(Self {
            name,
            enabled,
            order: int_field("order")?,
            pattern,
            min_file_size_mb: int_field("min_file_size_mb")?,
        })
    }
}

/// `_get_episode_format_rules`：系统配置中的规则表，忽略无效项，只保留启用的规则并按 `order` 稳定排序。
#[must_use]
pub fn enabled_rules(table: Option<&Value>) -> Vec<EpisodeFormatRule> {
    let Some(Value::Array(items)) = table else {
        return Vec::new();
    };
    let mut rules: Vec<EpisodeFormatRule> = items
        .iter()
        .filter(|item| item.is_object())
        .filter_map(|item| {
            let rule = EpisodeFormatRule::from_value(item);
            if rule.is_none() {
                tracing::warn!("忽略无效的集数定位规则：{item}");
            }
            rule
        })
        .filter(|rule| rule.enabled)
        .collect();
    rules.sort_by_key(|rule| rule.order);
    rules
}

/// 推荐结果（`EpisodeFormatRecommendData`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Recommendation {
    /// 命中的规则名称（智能分析为 `智能分析`）。
    pub rule_name: String,
    /// 生成的定位模板。
    pub episode_format: String,
    /// 示例文件名。
    pub sample_file: String,
    /// 规则表达式。
    pub pattern: Option<String>,
    /// 命中规则的下标。
    pub rule_index: Option<i64>,
    /// 规则的最小文件大小。
    pub min_file_size_mb: Option<i64>,
    /// 有效样本数。
    pub sample_count: Option<i64>,
    /// 多数派样本数。
    pub majority_count: Option<i64>,
    /// 置信程度。
    pub confidence: Option<String>,
    /// 是否放宽了体积限制。
    pub size_filter_relaxed: Option<bool>,
    /// 原生识别一致的样本数。
    pub native_verified_count: Option<i64>,
    /// 使用原生识别回退的样本数。
    pub native_fallback_count: Option<i64>,
    /// 与原生识别冲突的样本数。
    pub native_conflict_count: Option<i64>,
    /// 主要原因。
    pub reason: Option<String>,
    /// 原因列表。
    pub reasons: Vec<String>,
    /// 结果说明。
    pub message: Option<String>,
}

impl Recommendation {
    /// 按响应模型字段顺序序列化。
    #[must_use]
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        let opt_str = |v: &Option<String>| v.clone().map_or(Value::Null, Value::String);
        let opt_int = |v: Option<i64>| v.map_or(Value::Null, Value::from);
        map.insert("rule_name".into(), Value::String(self.rule_name.clone()));
        map.insert(
            "episode_format".into(),
            Value::String(self.episode_format.clone()),
        );
        map.insert(
            "sample_file".into(),
            Value::String(self.sample_file.clone()),
        );
        map.insert("pattern".into(), opt_str(&self.pattern));
        map.insert("rule_index".into(), opt_int(self.rule_index));
        map.insert("min_file_size_mb".into(), opt_int(self.min_file_size_mb));
        map.insert("sample_count".into(), opt_int(self.sample_count));
        map.insert("majority_count".into(), opt_int(self.majority_count));
        map.insert("confidence".into(), opt_str(&self.confidence));
        map.insert(
            "size_filter_relaxed".into(),
            self.size_filter_relaxed.map_or(Value::Null, Value::Bool),
        );
        map.insert(
            "native_verified_count".into(),
            opt_int(self.native_verified_count),
        );
        map.insert(
            "native_fallback_count".into(),
            opt_int(self.native_fallback_count),
        );
        map.insert(
            "native_conflict_count".into(),
            opt_int(self.native_conflict_count),
        );
        map.insert("reason".into(), opt_str(&self.reason));
        map.insert(
            "reasons".into(),
            Value::Array(self.reasons.iter().cloned().map(Value::String).collect()),
        );
        map.insert("message".into(), opt_str(&self.message));
        Value::Object(map)
    }
}

/// 推荐失败的原因文案。
pub type RecommendResult = Result<Recommendation, String>;

/// 样本文件类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Media,
    Subtitle,
    Audio,
    Other,
}

impl Kind {
    fn priority(self) -> u8 {
        match self {
            Self::Media => 0,
            Self::Subtitle => 1,
            Self::Audio => 2,
            Self::Other => 9,
        }
    }
}

/// `_AutoRecommendSample`。
#[derive(Debug, Clone)]
struct Sample {
    file_name: String,
    ep_span: Span,
    expected_episode: String,
    source_kind: Kind,
    native_episode: Option<String>,
    native_verified: bool,
    used_native_fallback: bool,
}

/// 集数（anitopy 的 `episode_number` 可能是字符串或列表）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Episode {
    Text(String),
    List(Vec<String>),
}

impl Episode {
    fn truthy(&self) -> bool {
        match self {
            Self::Text(text) => !text.is_empty(),
            Self::List(items) => !items.is_empty(),
        }
    }
}

fn chars(text: &str) -> Vec<char> {
    text.chars().collect()
}

fn slice(text: &str, start: usize, end: usize) -> String {
    py::char_slice(&chars(text), start, end)
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

/// 正则匹配的字符区间。
fn char_span(text: &str, m: &fancy_regex::Match<'_>) -> Span {
    (
        py::char_index(text, m.start()),
        py::char_index(text, m.end()),
    )
}

/// `_escape_literal`：花括号加倍。
fn escape_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '{' || c == '}' {
            out.push(c);
        }
        out.push(c);
    }
    out
}

/// `_normalize_episode_value`。
fn normalize_episode_value(value: &Episode) -> String {
    let parts: Vec<String> = match value {
        Episode::List(items) => items.clone(),
        Episode::Text(text) => text.split('-').map(str::to_owned).collect(),
    };
    parts
        .iter()
        .filter(|part| !py::strip(part).is_empty())
        .map(|part| EP_PREFIX_STRIP_RE.replace(py::strip(part), "").into_owned())
        .collect::<Vec<_>>()
        .join("-")
}

fn normalize_text(value: &str) -> String {
    normalize_episode_value(&Episode::Text(value.to_owned()))
}

/// `_parse_episode_value`：起止集数（单集时结束为 `None`）。
fn parse_episode_value(expected: Option<&str>) -> (Option<i64>, Option<i64>) {
    let Some(expected) = expected.filter(|e| !e.is_empty()) else {
        return (None, None);
    };
    let mut parts = Vec::new();
    for part in expected.split('-') {
        let cleaned = EP_PREFIX_STRIP_RE.replace(py::strip(part), "");
        let Some(found) = DIGITS_RE.find(&cleaned) else {
            return (None, None);
        };
        let Some(number) = py::int(found.as_str()) else {
            return (None, None);
        };
        parts.push(number);
    }
    match parts.as_slice() {
        [] => (None, None),
        [single] => (Some(*single), None),
        [first, .., last] if first == last => (Some(*first), None),
        [first, .., last] => (Some(*first), Some(*last)),
    }
}

/// `_episode_value_equals`。
fn episode_value_equals(actual: Option<&str>, expected: Option<&str>) -> bool {
    match (actual, expected) {
        (Some(a), Some(e)) if !a.is_empty() && !e.is_empty() => {
            parse_episode_value(Some(a)) == parse_episode_value(Some(e))
        }
        _ => false,
    }
}

/// `_build_episode_candidates`：不同补零宽度与范围写法。
fn build_episode_candidates(value: &str) -> Vec<String> {
    let (start, end) = parse_episode_value(Some(value));
    let Some(start) = start else {
        return Vec::new();
    };
    let zfill = |n: i64, width: usize| {
        let text = n.to_string();
        let (sign, digits) = text
            .strip_prefix('-')
            .map_or(("", text.as_str()), |d| ("-", d));
        let pad = width.saturating_sub(text.len());
        format!("{sign}{}{digits}", "0".repeat(pad))
    };
    let mut candidates = Vec::new();
    for width in 1..5 {
        match end {
            None => candidates.push(zfill(start, width)),
            Some(end) => {
                let (s, e) = (zfill(start, width), zfill(end, width));
                candidates.push(format!("{s}-{e}"));
                candidates.push(format!("{s}-E{e}"));
                candidates.push(format!("{s}-EP{e}"));
            }
        }
    }
    let mut seen = HashSet::new();
    candidates.retain(|c| seen.insert(c.clone()));
    candidates
}

/// `_locate_episode`：三级策略反向定位集数在文件名中的字符区间。
fn locate_episode(file_name: &str, episode: Option<&str>) -> Option<Span> {
    let normalized = normalize_text(episode.unwrap_or("None"));
    for matcher in [
        &*EP_RANGE_RE,
        &*EP_PREFIX_RE,
        &*SEASON_EP_RANGE_RE,
        &*SEASON_EP_RE,
        &*HASH_EP_RE,
        &*BRACKET_EP_RE,
        &*CJK_EP_RE,
    ] {
        for caps in matcher.captures_iter(file_name).filter_map(Result::ok) {
            if let Some(group) = caps.get(1)
                && episode_value_equals(Some(group.as_str()), Some(&normalized))
            {
                return Some(char_span(file_name, &group));
            }
        }
    }
    let delimiters = format!(r"{PY_SPACE}._\-\[\]【】()「」『』《》〈〉〔〕");
    for candidate in build_episode_candidates(&normalized) {
        let pattern = format!(
            r"(?:\A|(?<=[{delimiters}])){}(?=\n?\z|[{delimiters}])",
            fancy_regex::escape(&candidate)
        );
        let Ok(token) = Regex::new(&pattern) else {
            continue;
        };
        if let Some(last) = token.find_iter(file_name).filter_map(Result::ok).last() {
            return Some(char_span(file_name, &last));
        }
    }
    None
}

/// `_extract_episode_fallback`。
fn extract_episode_fallback(file_name: &str) -> Option<String> {
    let first = |re: &Regex| {
        re.captures(file_name)
            .ok()
            .flatten()
            .and_then(|caps| caps.get(1).map(|m| m.as_str().to_owned()))
    };
    let last = |re: &Regex| {
        re.captures_iter(file_name)
            .filter_map(Result::ok)
            .last()
            .and_then(|caps| caps.get(1).map(|m| m.as_str().to_owned()))
    };
    first(&SEASON_EP_RANGE_RE)
        .or_else(|| first(&SEASON_EP_RE))
        .or_else(|| last(&HASH_EP_RE))
        .or_else(|| last(&FALLBACK_BRACKET_EP_RE))
        .or_else(|| first(&FALLBACK_EPISODE_RE))
        .or_else(|| first(&FALLBACK_EPISODE_JI_RE))
        .or_else(|| first(&FALLBACK_PERIOD_RE))
}

/// `_is_special_sample`。
fn is_special_sample(file_name: &str) -> bool {
    SPECIAL_SAMPLE_RE.is_match(file_name).unwrap_or(false)
}

/// anitopy 的 `episode_number`（解析失败或无结果时为 `None`）。
fn anitopy_episode(file_name: &str) -> Option<Episode> {
    if let Ok(Some(elements)) = anitopy::parse(file_name) {
        let values = elements.get(&anitopy::Category::EpisodeNumber)?;
        Some(if values.len() == 1 {
            Episode::Text(values[0].clone())
        } else {
            Episode::List(values.clone())
        })
    } else {
        tracing::warn!("anitopy 解析失败：{file_name}");
        None
    }
}

/// `_should_prefer_fallback_episode`。
fn should_prefer_fallback(
    file_name: &str,
    anitopy_episode: Option<&Episode>,
    fallback_episode: Option<&str>,
) -> bool {
    let (Some(anitopy_episode), Some(fallback)) = (
        anitopy_episode.filter(|e| e.truthy()),
        fallback_episode.filter(|e| !e.is_empty()),
    ) else {
        return false;
    };
    if file_name.is_empty() {
        return false;
    }
    let normalized_anitopy = normalize_episode_value(anitopy_episode);
    let normalized_fallback = normalize_text(fallback);
    if episode_value_equals(Some(&normalized_anitopy), Some(&normalized_fallback)) {
        return false;
    }
    if parse_episode_value(Some(&normalized_anitopy)).1.is_some() {
        return false;
    }
    match (
        locate_episode(file_name, Some(&normalized_anitopy)),
        locate_episode(file_name, Some(&normalized_fallback)),
    ) {
        (Some(a), Some(f)) => a.1 <= f.0,
        _ => false,
    }
}

/// `_should_degrade_native_conflict`。
fn should_degrade_native_conflict(file_name: &str, normalized: &str, native: &str) -> bool {
    if file_name.is_empty() || normalized.is_empty() || native.is_empty() {
        return false;
    }
    match (
        locate_episode(file_name, Some(normalized)),
        locate_episode(file_name, Some(native)),
    ) {
        (Some(auto), Some(native)) => native.1 <= auto.0,
        _ => false,
    }
}

/// `_extract_episode_with_native_fallback` 的结果。
struct Extracted {
    normalized: Option<String>,
    native: Option<String>,
    used_native_fallback: bool,
    native_verified: bool,
}

/// 模板推荐器。
pub struct EpisodeFormatRecommender<'a> {
    /// 扩展名配置。
    pub rules: &'a FileRules,
    /// 原生识别选项（`MetaInfoPath`）。
    pub parse_options: &'a ParseOptions,
}

impl std::fmt::Debug for EpisodeFormatRecommender<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EpisodeFormatRecommender")
            .finish_non_exhaustive()
    }
}

fn sort_key(item: &FileItem, kind: Kind) -> (u8, String, String) {
    (
        kind.priority(),
        name_text(item),
        path_text(item).unwrap_or_default(),
    )
}

impl EpisodeFormatRecommender<'_> {
    /// `_get_file_kind`。
    fn kind(&self, item: &FileItem) -> Kind {
        let extension = item
            .extension
            .as_ref()
            .map(|e| e.to_string_lossy().into_owned())
            .filter(|e| !e.is_empty())
            .map(|e| format!(".{}", e.to_lowercase().trim_start_matches('.')))
            .unwrap_or_default();
        if self.rules.media_exts.contains(&extension) {
            Kind::Media
        } else if self.rules.subtitle_exts.contains(&extension) {
            Kind::Subtitle
        } else if self.rules.audio_exts.contains(&extension) {
            Kind::Audio
        } else {
            Kind::Other
        }
    }

    /// `_filter_by_extension_and_size`。
    fn filter_by_extension_and_size(&self, files: &[FileItem], ignore_size: bool) -> Vec<FileItem> {
        files
            .iter()
            .filter(|item| {
                let kind = self.kind(item);
                if kind == Kind::Other {
                    return false;
                }
                !(kind == Kind::Media
                    && !ignore_size
                    && item.size.unwrap_or(0) < MIN_MEDIA_FILE_SIZE_BYTES)
            })
            .cloned()
            .collect()
    }

    fn sorted_candidates<'f>(&self, candidates: &'f [FileItem]) -> Vec<&'f FileItem> {
        let mut sorted: Vec<&FileItem> = candidates.iter().collect();
        sorted.sort_by_cached_key(|item| sort_key(item, self.kind(item)));
        sorted
    }

    /// `_extract_native_episode`：主标题识别器的集数。
    fn native_episode(&self, item: &FileItem) -> Option<String> {
        let source = path_text(item)
            .filter(|p| !p.is_empty())
            .or_else(|| Some(name_text(item)).filter(|n| !n.is_empty()))?;
        let meta = parse_metainfo_path(&posix(&source), None, self.parse_options);
        let begin = meta.begin_episode?;
        match meta.end_episode {
            Some(end) if end != begin => Some(format!("{begin}-{end}")),
            _ => Some(begin.to_string()),
        }
    }

    /// `_extract_episode_with_native_fallback`。
    fn extract(&self, item: &FileItem) -> Extracted {
        let file_name = name_text(item);
        let mut native = self.native_episode(item);
        let anitopy_value = anitopy_episode(&file_name);
        let fallback = extract_episode_fallback(&file_name);
        let mut episode = anitopy_value.clone();
        if !episode.as_ref().is_some_and(Episode::truthy)
            || should_prefer_fallback(&file_name, anitopy_value.as_ref(), fallback.as_deref())
        {
            episode = fallback.clone().map(Episode::Text);
        }
        let mut normalized = episode
            .filter(Episode::truthy)
            .map(|e| normalize_episode_value(&e));
        let mut used_native_fallback = false;
        let mut native_verified = false;
        let has_normalized = normalized.as_deref().is_some_and(|n| !n.is_empty());
        match (has_normalized, native.as_deref().filter(|n| !n.is_empty())) {
            (true, Some(native_value)) => {
                let auto = normalized.clone().unwrap_or_default();
                if episode_value_equals(Some(&auto), Some(native_value)) {
                    native_verified = true;
                } else if should_degrade_native_conflict(&file_name, &auto, native_value) {
                    tracing::info!(
                        "原生集数识别疑似命中标题序号，降级冲突权重：{file_name} - auto={auto}, native={native_value}"
                    );
                    native = None;
                } else {
                    return Extracted {
                        normalized,
                        native,
                        used_native_fallback: false,
                        native_verified: false,
                    };
                }
            }
            (false, Some(native_value)) => {
                normalized = Some(native_value.to_owned());
                used_native_fallback = true;
            }
            _ => {}
        }
        Extracted {
            normalized,
            native,
            used_native_fallback,
            native_verified,
        }
    }

    /// `_build_detected_samples`。
    fn build_detected_samples(&self, candidates: &[FileItem]) -> Vec<Sample> {
        let mut samples = Vec::new();
        for item in self.sorted_candidates(candidates) {
            let file_name = name_text(item);
            if is_special_sample(&file_name) {
                continue;
            }
            let extracted = self.extract(item);
            let normalized = extracted.normalized.clone().filter(|n| !n.is_empty());
            if normalized.is_some()
                && extracted.native.as_deref().is_some_and(|n| !n.is_empty())
                && !(extracted.used_native_fallback || extracted.native_verified)
            {
                continue;
            }
            let (start, _) = parse_episode_value(normalized.as_deref());
            let Some(start) = start else {
                continue;
            };
            if start <= 0 {
                continue;
            }
            if normalized.as_deref().is_some_and(|n| !py::isdigit(n)) {
                continue;
            }
            let Some(ep_span) = locate_episode(&file_name, extracted.normalized.as_deref()) else {
                continue;
            };
            samples.push(Sample {
                file_name,
                ep_span,
                expected_episode: normalized.unwrap_or_default(),
                source_kind: self.kind(item),
                native_episode: extracted.native,
                native_verified: extracted.native_verified,
                used_native_fallback: extracted.used_native_fallback,
            });
        }
        samples
    }

    /// `recommend`：规则优先，没有规则命中时智能分析。
    ///
    /// # Errors
    ///
    /// 无法推荐时返回面向用户的原因文案。
    pub fn recommend(
        &self,
        rules: &[EpisodeFormatRule],
        sample_files: &[FileItem],
    ) -> RecommendResult {
        if rules.is_empty() {
            return self.auto_recommend(sample_files);
        }
        if sample_files.is_empty() {
            return Err("目录中没有可用于识别的媒体文件".to_owned());
        }
        for (index, rule) in rules.iter().enumerate() {
            let matched = self.match_rule(rule, sample_files);
            let Some((sample_file, first)) = matched.first() else {
                continue;
            };
            let sample_name = name_text(sample_file);
            let Some(episode_format) = build_template(&sample_name, first) else {
                continue;
            };
            if !validate_template(&episode_format, &matched) {
                tracing::warn!("集数定位规则 {} 模板校验失败", rule.name);
                continue;
            }
            let compatibility = self
                .build_detected_samples(&self.filter_by_extension_and_size(sample_files, false));
            if !compatibility.is_empty() && !validate_auto_template(&episode_format, &compatibility)
            {
                tracing::warn!("集数定位规则 {} 附加文件兼容性校验失败", rule.name);
                continue;
            }
            tracing::info!("集数定位规则命中：{}，样本文件：{sample_name}", rule.name);
            return Ok(Recommendation {
                rule_name: rule.name.clone(),
                rule_index: Some(i64::try_from(index).unwrap_or(i64::MAX)),
                pattern: Some(rule.pattern.clone()),
                episode_format,
                sample_file: sample_name,
                min_file_size_mb: Some(rule.min_file_size_mb),
                message: Some("已根据预定义规则生成集数定位模板".to_owned()),
                ..Recommendation::default()
            });
        }
        self.auto_recommend(sample_files)
    }

    /// `_match_rule`：规则命中的样本及其命名分组。
    fn match_rule(&self, rule: &EpisodeFormatRule, files: &[FileItem]) -> Vec<(FileItem, Groups)> {
        let pattern = PCRE_NAMED_GROUP_RE.replace_all(&rule.pattern, "(?P<$1>");
        let compiled = match Regex::new(&pattern) {
            Ok(compiled) => compiled,
            Err(error) => {
                tracing::warn!("集数定位规则 {} 编译失败：{error}", rule.name);
                return Vec::new();
            }
        };
        let names: Vec<String> = compiled
            .capture_names()
            .flatten()
            .map(str::to_owned)
            .collect();
        let mut matched = Vec::new();
        for item in files {
            if rule.min_file_size_mb != 0
                && self.kind(item) == Kind::Media
                && item.size.unwrap_or(0) < rule.min_file_size_mb.saturating_mul(1024 * 1024)
            {
                continue;
            }
            let file_name = name_text(item);
            let Ok(Some(caps)) = compiled.captures(&file_name) else {
                continue;
            };
            if !names.iter().any(|n| n == "ep") {
                continue;
            }
            let groups = names
                .iter()
                .map(|name| {
                    let value = caps
                        .name(name)
                        .map(|m| (m.as_str().to_owned(), char_span(&file_name, &m)));
                    (name.clone(), value)
                })
                .collect();
            matched.push((item.clone(), groups));
        }
        matched
    }

    /// `_auto_recommend`：智能分析。
    #[allow(clippy::too_many_lines)]
    fn auto_recommend(&self, sample_files: &[FileItem]) -> RecommendResult {
        const GENERIC_FAILURE: &str = "无匹配自定义定位规则，智能生成失败";
        const CONFLICT: &str = "样本命名与原生识别结果冲突，建议补充集数定位规则";
        if sample_files.is_empty() {
            return Err("目录中没有可用于识别的媒体文件".to_owned());
        }
        let mut candidates = self.filter_by_extension_and_size(sample_files, false);
        let mut size_filter_relaxed = false;
        if candidates.is_empty() {
            candidates = self.filter_by_extension_and_size(sample_files, true);
            size_filter_relaxed = !candidates.is_empty();
        }
        if candidates.is_empty() {
            return Err(GENERIC_FAILURE.to_owned());
        }
        let valid = self.build_detected_samples(&candidates);
        let native_verified_count = valid.iter().filter(|s| s.native_verified).count();
        let native_fallback_count = valid.iter().filter(|s| s.used_native_fallback).count();
        let mut native_conflict_count = 0usize;
        let mut not_detected = 0usize;
        for candidate in self.sorted_candidates(&candidates) {
            let file_name = name_text(candidate);
            if is_special_sample(&file_name) {
                continue;
            }
            let extracted = self.extract(candidate);
            let normalized = extracted.normalized.clone().filter(|n| !n.is_empty());
            if normalized.is_some()
                && extracted.native.as_deref().is_some_and(|n| !n.is_empty())
                && !(extracted.used_native_fallback || extracted.native_verified)
            {
                native_conflict_count += 1;
                tracing::warn!("自动推荐样本与原生集数识别冲突，跳过：{file_name}");
                continue;
            }
            let (start, _) = parse_episode_value(normalized.as_deref());
            let Some(start) = start else {
                not_detected += 1;
                continue;
            };
            if start <= 0 {
                continue;
            }
            if locate_episode(&file_name, extracted.normalized.as_deref()).is_none() {
                not_detected += 1;
            }
        }
        if valid.is_empty() {
            if native_conflict_count > 0 {
                return Err(CONFLICT.to_owned());
            }
            if not_detected > 0 {
                return Err("样本未识别到有效集数，智能生成失败".to_owned());
            }
            return Err(GENERIC_FAILURE.to_owned());
        }
        if native_conflict_count > 0 && valid.len() < candidates.len() {
            return Err(CONFLICT.to_owned());
        }
        let candidate_media = candidates
            .iter()
            .filter(|c| self.kind(c) == Kind::Media && !is_special_sample(&name_text(c)))
            .count();
        let valid_media = valid
            .iter()
            .filter(|s| s.source_kind == Kind::Media)
            .count();
        #[allow(clippy::cast_precision_loss)]
        if candidate_media > 1
            && (valid_media as f64) / (candidate_media as f64) < MIN_AUTO_VALID_MEDIA_COVERAGE
        {
            tracing::warn!(
                "有效正片样本覆盖率不足，放弃智能生成：valid_media={valid_media}, candidate_media={candidate_media}"
            );
            return Err("有效正片样本覆盖率不足，建议补充集数定位规则".to_owned());
        }
        let (majority, clear_majority) = select_base_samples(&valid);
        if valid.len() > 1 && !clear_majority {
            return Err("样本命名差异过大，建议补充集数定位规则".to_owned());
        }
        let names: Vec<String> = majority.iter().map(|s| s.file_name.clone()).collect();
        let spans: Vec<Span> = majority.iter().map(|s| s.ep_span).collect();
        let mut episode_format = build_ep_template_from_file(&names[0], spans[0]);
        if !validate_auto_template(&episode_format, &majority) {
            match build_template_with_diff(&names, &spans) {
                Some(diff) if validate_auto_template(&diff, &majority) => episode_format = diff,
                _ => {
                    tracing::warn!("多文件对比未通过模板校验，自动生成失败");
                    return Err(GENERIC_FAILURE.to_owned());
                }
            }
        }
        let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        let low_confidence = majority.len() == 1 || size_filter_relaxed;
        let reasons = auto_reasons(
            valid.len(),
            majority.len(),
            size_filter_relaxed,
            native_fallback_count,
            native_verified_count,
        );
        tracing::info!("智能分析生成集数定位模板：{} -> {episode_format}", names[0]);
        Ok(Recommendation {
            rule_name: "智能分析".to_owned(),
            episode_format,
            sample_file: names[0].clone(),
            pattern: None,
            rule_index: None,
            min_file_size_mb: None,
            sample_count: Some(count(valid.len())),
            majority_count: Some(count(majority.len())),
            confidence: Some(if low_confidence { "low" } else { "high" }.to_owned()),
            size_filter_relaxed: Some(size_filter_relaxed),
            native_verified_count: Some(count(native_verified_count)),
            native_fallback_count: Some(count(native_fallback_count)),
            native_conflict_count: Some(count(native_conflict_count)),
            reason: reasons.first().cloned(),
            message: Some(
                auto_message(
                    valid.len(),
                    majority.len(),
                    size_filter_relaxed,
                    native_fallback_count,
                )
                .to_owned(),
            ),
            reasons,
        })
    }
}

/// 规则命中的命名分组：`(组名, Some((原文, 字符区间)))`，未参与匹配的分组为 `None`。
type Groups = Vec<(String, Option<(String, Span)>)>;

fn auto_message(
    sample_count: usize,
    majority_count: usize,
    size_filter_relaxed: bool,
    native_fallback_count: usize,
) -> &'static str {
    if majority_count <= 1 {
        "样本不足，仅基于单文件智能生成（仅供参考）"
    } else if size_filter_relaxed {
        "已放宽体积限制智能生成模板（仅供参考）"
    } else if native_fallback_count > 0 {
        "已结合原生集数识别智能生成模板（仅供参考）"
    } else if sample_count != majority_count {
        "已根据多数派样本智能生成模板（仅供参考）"
    } else {
        "无匹配自定义定位规则，已智能生成（仅供参考）"
    }
}

fn auto_reasons(
    sample_count: usize,
    majority_count: usize,
    size_filter_relaxed: bool,
    native_fallback_count: usize,
    native_verified_count: usize,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if majority_count <= 1 {
        reasons.push("single_sample_only");
    }
    if size_filter_relaxed {
        reasons.push("small_files_fallback");
    }
    if native_fallback_count > 0 {
        reasons.push("native_meta_fallback");
    } else if native_verified_count > 0 {
        reasons.push("native_meta_verified");
    }
    if sample_count != majority_count {
        reasons.push("majority_samples_only");
    }
    if reasons.is_empty() {
        reasons.push("auto_recommendation");
    }
    reasons.into_iter().map(str::to_owned).collect()
}

/// `_select_base_samples`：按集数前文本多数投票。
fn select_base_samples(samples: &[Sample]) -> (Vec<Sample>, bool) {
    let mut groups: HashMap<String, Vec<Sample>> = HashMap::new();
    for sample in samples {
        groups
            .entry(slice(&sample.file_name, 0, sample.ep_span.0))
            .or_default()
            .push(sample.clone());
    }
    let mut sorted: Vec<(String, Vec<Sample>)> = groups.into_iter().collect();
    sorted.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    let mut majority = sorted[0].1.clone();
    majority.sort_by(|a, b| {
        (
            a.source_kind.priority(),
            &a.file_name,
            a.ep_span.0,
            a.ep_span.1,
        )
            .cmp(&(
                b.source_kind.priority(),
                &b.file_name,
                b.ep_span.0,
                b.ep_span.1,
            ))
    });
    let clear = sorted.len() == 1 || majority.len() > sorted[1].1.len();
    (majority, clear)
}

/// `_build_ep_template_from_file`。
fn build_ep_template_from_file(file_name: &str, span: Span) -> String {
    let len = char_len(file_name);
    format!(
        "{}{{ep}}{}",
        escape_literal(&slice(file_name, 0, span.0)),
        escape_literal(&slice(file_name, span.1, len))
    )
}

/// `_build_template_with_diff`（`use_majority=False`）。
fn build_template_with_diff(names: &[String], spans: &[Span]) -> Option<String> {
    if names.len() < 2 {
        return None;
    }
    let before: HashSet<String> = names
        .iter()
        .zip(spans)
        .map(|(name, span)| slice(name, 0, span.0))
        .collect();
    if before.len() != 1 {
        return None;
    }
    let after: Vec<String> = names
        .iter()
        .zip(spans)
        .map(|(name, span)| slice(name, span.1, char_len(name)))
        .collect();
    if after.iter().collect::<HashSet<_>>().len() == 1 {
        return None;
    }
    let mut template = build_ep_template_from_file(&names[0], spans[0]);
    for placeholder in ["a", "b", "c"] {
        let failed = find_unmatched(&template, names);
        if failed.is_empty() {
            break;
        }
        let updated = insert_variable_placeholder(&template, &failed, &after, names, placeholder);
        if updated == template {
            break;
        }
        template = updated;
    }
    Some(template)
}

/// `_find_unmatched`。
fn find_unmatched(template: &str, names: &[String]) -> Vec<String> {
    let Ok(parser) = FormatParser::new(template, None, None, None) else {
        return names.to_vec();
    };
    names
        .iter()
        .filter(|name| !parser.matches(name).unwrap_or(false))
        .cloned()
        .collect()
}

/// `_match_template`（全部占位符为非贪婪 `.*?`）：各分组的值与字符区间，按分组顺序。
fn match_template(template: &str, text: &str) -> Option<Vec<(String, String, Span)>> {
    let compiled = mp_transfer_flow::format::compile_cached(template, None).ok()?;
    let caps = compiled.captures(text)?;
    Some(
        compiled
            .capture_names()
            .flatten()
            .filter_map(|name| {
                caps.name(name).map(|m| {
                    (
                        name.to_owned(),
                        m.as_str().to_owned(),
                        (
                            py::char_index(text, m.start()),
                            py::char_index(text, m.end()),
                        ),
                    )
                })
            })
            .collect(),
    )
}

/// `_insert_variable_placeholder`。
fn insert_variable_placeholder(
    template: &str,
    failed: &[String],
    after_list: &[String],
    all_names: &[String],
    placeholder: &str,
) -> String {
    const MARKER: &str = "{ep}";
    let Some(byte_pos) = template.find(MARKER) else {
        return template.to_owned();
    };
    let current_after = &template[byte_pos + MARKER.len()..];
    let base_after = &after_list[0];
    let existing = collect_placeholder_spans(current_after, base_after);
    let failed_after: Vec<String> = all_names
        .iter()
        .zip(after_list)
        .filter(|(name, _)| failed.contains(name))
        .map(|(_, after)| after.clone())
        .collect();
    let Some(next) = find_next_variable_span(base_after, &failed_after, &existing) else {
        return template.to_owned();
    };
    let mut updated = existing;
    updated.push((next.0, next.1, placeholder.to_owned()));
    format!(
        "{}{MARKER}{}",
        &template[..byte_pos],
        render_after_ep_template(base_after, &updated)
    )
}

/// `_collect_placeholder_spans`。
fn collect_placeholder_spans(
    after_template: &str,
    base_after: &str,
) -> Vec<(usize, usize, String)> {
    if after_template.is_empty() || !after_template.contains('{') {
        return Vec::new();
    }
    let Some(groups) = match_template(after_template, base_after) else {
        return Vec::new();
    };
    let mut spans: Vec<(usize, usize, String)> = groups
        .into_iter()
        .map(|(name, _, span)| (span.0, span.1, name))
        .collect();
    spans.sort_by_key(|item| item.0);
    spans
}

/// `_find_next_variable_span`。
fn find_next_variable_span(
    base_after: &str,
    failed_after: &[String],
    existing: &[(usize, usize, String)],
) -> Option<Span> {
    let len = char_len(base_after);
    let mut cursor = 0;
    let mut gaps = Vec::new();
    for (start, end, _) in existing {
        if cursor < *start {
            gaps.push((cursor, *start));
        }
        cursor = *end;
    }
    if cursor < len {
        gaps.push((cursor, len));
    }
    for (gap_start, gap_end) in gaps {
        if gap_start >= gap_end {
            continue;
        }
        let mut probe_spans = existing.to_vec();
        probe_spans.push((gap_start, gap_end, "probe".to_owned()));
        let probe_template = render_after_ep_template(base_after, &probe_spans);
        let base_gap = slice(base_after, gap_start, gap_end);
        let probe_values: Vec<String> = failed_after
            .iter()
            .filter_map(|after| match_template(&probe_template, after))
            .filter_map(|groups| {
                groups
                    .into_iter()
                    .find(|(name, _, _)| name == "probe")
                    .map(|(_, value, _)| value)
            })
            .filter(|value| *value != base_gap)
            .collect();
        if probe_values.is_empty() {
            continue;
        }
        if let Some(relative) = calculate_variable_span(&base_gap, &probe_values) {
            return Some((gap_start + relative.0, gap_start + relative.1));
        }
    }
    None
}

/// `_calculate_variable_span`：公共前后缀之外的最小变化区间。
fn calculate_variable_span(base: &str, compare: &[String]) -> Option<Span> {
    let base_chars = chars(base);
    let compare_chars: Vec<Vec<char>> = compare.iter().map(|c| chars(c)).collect();
    let mut all = vec![base_chars.clone()];
    all.extend(compare_chars.iter().cloned());
    let prefix = common_prefix_length(&all);
    let suffix = common_suffix_length(&all, prefix);
    // `len(base) - suffix` 不会为负（后缀长度不超过最短文本减前缀）。
    let end_pos = base_chars.len() - suffix;
    let part = |text: &[char]| {
        let end = if suffix > 0 {
            text.len() - suffix
        } else {
            text.len()
        };
        py::char_slice(text, prefix, end)
    };
    let base_part = py::char_slice(&base_chars, prefix, end_pos);
    let compare_parts: Vec<String> = compare_chars.iter().map(|t| part(t)).collect();
    if prefix >= end_pos {
        if base_part.is_empty() && compare_parts.iter().any(|p| !p.is_empty()) {
            return Some((prefix, prefix));
        }
        return None;
    }
    if base_part.is_empty() || compare_parts.iter().any(String::is_empty) {
        if base_part.is_empty() && compare_parts.iter().any(|p| !p.is_empty()) {
            return Some((prefix, prefix));
        }
        if !base_part.is_empty() && compare_parts.iter().any(String::is_empty) {
            return Some((prefix, end_pos));
        }
        return None;
    }
    Some((prefix, end_pos))
}

fn common_prefix_length(texts: &[Vec<char>]) -> usize {
    let Some(min_len) = texts.iter().map(Vec::len).min() else {
        return 0;
    };
    let mut prefix = 0;
    while prefix < min_len {
        let current = texts[0][prefix];
        if texts[1..].iter().any(|t| t[prefix] != current) {
            break;
        }
        prefix += 1;
    }
    prefix
}

fn common_suffix_length(texts: &[Vec<char>], prefix: usize) -> usize {
    let Some(min_len) = texts.iter().map(Vec::len).min() else {
        return 0;
    };
    let mut suffix = 0;
    while suffix + prefix < min_len {
        let at = |t: &Vec<char>| t[t.len() - suffix - 1];
        let current = at(&texts[0]);
        if texts[1..].iter().any(|t| at(t) != current) {
            break;
        }
        suffix += 1;
    }
    suffix
}

/// `_render_after_ep_template`。
fn render_after_ep_template(base_after: &str, spans: &[(usize, usize, String)]) -> String {
    let base_chars = chars(base_after);
    let mut sorted = spans.to_vec();
    sorted.sort_by_key(|item| item.0);
    let mut out = String::new();
    let mut cursor = 0;
    for (start, end, name) in sorted {
        if start < cursor || end < start {
            continue;
        }
        out.push_str(&escape_literal(&py::char_slice(&base_chars, cursor, start)));
        out.push('{');
        out.push_str(&name);
        out.push('}');
        cursor = end;
    }
    out.push_str(&escape_literal(&py::char_slice(
        &base_chars,
        cursor,
        base_chars.len(),
    )));
    out
}

/// `_episode_matches`。
fn episode_matches(start: Option<i64>, end: Option<i64>, expected: Option<&str>) -> bool {
    let (expected_start, expected_end) = parse_episode_value(expected);
    let (Some(start), Some(expected_start)) = (start, expected_start) else {
        return false;
    };
    if start != expected_start {
        return false;
    }
    match expected_end {
        None => end.is_none(),
        Some(_) => end == expected_end,
    }
}

/// 模板对一个文件名的匹配与拆集结果（`_safe_match_template` + `_safe_split_episode`）。
fn parse_with(parser: &FormatParser, file_name: &str) -> Option<(Option<i64>, Option<i64>)> {
    if !parser.matches(file_name).unwrap_or(false) {
        return None;
    }
    Some(
        parser
            .split_episode(file_name, &MetaInfo::default())
            .map_or((None, None), |(start, end, _)| (start, end)),
    )
}

/// `_validate_auto_template`。
fn validate_auto_template(episode_format: &str, samples: &[Sample]) -> bool {
    if episode_format.is_empty() {
        return false;
    }
    let Ok(parser) = FormatParser::new(episode_format, None, None, None) else {
        return false;
    };
    samples.iter().all(|sample| {
        let Some((start, end)) = parse_with(&parser, &sample.file_name) else {
            return false;
        };
        if !episode_matches(start, end, Some(&sample.expected_episode)) {
            return false;
        }
        sample
            .native_episode
            .as_deref()
            .filter(|n| !n.is_empty())
            .is_none_or(|native| episode_matches(start, end, Some(native)))
    })
}

/// `_build_template`：命名分组替换为占位符。
fn build_template(file_name: &str, groups: &Groups) -> Option<String> {
    let mut items: Vec<(usize, usize, &str)> = groups
        .iter()
        .filter_map(|(name, value)| {
            value
                .as_ref()
                .map(|(_, span)| (span.0, span.1, name.as_str()))
        })
        .filter(|(start, end, _)| start != end)
        .collect();
    if items.is_empty() || !items.iter().any(|(_, _, name)| *name == "ep") {
        return None;
    }
    items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| (b.1 - b.0).cmp(&(a.1 - a.0))));
    let name_chars = chars(file_name);
    let mut out = String::new();
    let mut cursor = 0;
    for (start, end, name) in items {
        if start < cursor {
            continue;
        }
        out.push_str(&escape_literal(&py::char_slice(&name_chars, cursor, start)));
        out.push('{');
        out.push_str(name);
        out.push('}');
        cursor = end;
    }
    out.push_str(&escape_literal(&py::char_slice(
        &name_chars,
        cursor,
        name_chars.len(),
    )));
    Some(out)
}

/// `_validate_template`：规则模板逐个样本回放。
fn validate_template(episode_format: &str, matched: &[(FileItem, Groups)]) -> bool {
    let Ok(parser) = FormatParser::new(episode_format, None, None, None) else {
        return false;
    };
    matched.iter().all(|(item, groups)| {
        let file_name = name_text(item);
        let Some((start, end)) = parse_with(&parser, &file_name) else {
            return false;
        };
        let expected = groups
            .iter()
            .find(|(name, _)| name == "ep")
            .and_then(|(_, value)| value.as_ref().map(|(text, _)| text.as_str()));
        episode_matches(start, end, expected)
    })
}

/// `_is_hidden_or_recycle_path`（反斜杠先换成斜杠）。
fn is_hidden_or_recycle_path(path: Option<&str>) -> bool {
    let Some(path) = path.filter(|p| !p.is_empty()) else {
        return false;
    };
    let normalized = path.replace('\\', "/");
    ["/@Recycle/", "/#recycle/", "/.", "/@eaDir"]
        .iter()
        .any(|marker| normalized.contains(marker))
}

impl EpisodeFormatRecommender<'_> {
    fn is_sample_file(&self, item: &FileItem) -> bool {
        self.rules.is_media_file_ext(item)
            || self.rules.is_subtitle(item)
            || self.rules.is_audio(item)
    }

    /// `_get_selected_episode_format_sample_files`：多选文件须同一目录。
    fn selected_sample_files(
        &self,
        fileitems: &[Option<FileItem>],
    ) -> Result<Vec<FileItem>, String> {
        const UNSUITABLE: &str = "当前选择不满足智能识别条件";
        const NO_SAMPLE: &str = "没有可用于识别的样本文件";
        if fileitems.is_empty() {
            return Err(NO_SAMPLE.to_owned());
        }
        let mut expected_dir: Option<(String, String)> = None;
        let mut seen = HashSet::new();
        let mut selected = Vec::new();
        for item in fileitems {
            let Some(item) = item else {
                return Err(UNSUITABLE.to_owned());
            };
            let Some(path) = path_text(item).filter(|p| !p.is_empty()) else {
                return Err(UNSUITABLE.to_owned());
            };
            if item.kind.as_deref() != Some("file") {
                return Err(UNSUITABLE.to_owned());
            }
            let storage = item
                .storage
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "local".to_owned());
            let dir_key = (
                storage.clone(),
                mp_transfer_flow::files::parent_of(&posix(&path)),
            );
            match &expected_dir {
                None => expected_dir = Some(dir_key),
                Some(expected) if *expected != dir_key => return Err(UNSUITABLE.to_owned()),
                Some(_) => {}
            }
            if !seen.insert((storage, path.clone())) {
                continue;
            }
            if !self.is_sample_file(item) || is_hidden_or_recycle_path(Some(&path)) {
                continue;
            }
            selected.push(item.clone());
        }
        if selected.is_empty() {
            return Err(NO_SAMPLE.to_owned());
        }
        Ok(selected)
    }

    /// `_resolve_episode_format_directory` + `_get_episode_format_sample_files`。
    async fn directory_sample_files(
        &self,
        storage: &LocalStorage,
        fileitem: &FileItem,
    ) -> Result<Vec<FileItem>, String> {
        let path = path_text(fileitem).unwrap_or_default();
        let directory_path = if fileitem.kind.as_deref() == Some("dir") {
            path.clone()
        } else {
            mp_transfer_flow::files::parent_of(&posix(&path))
        };
        let local = fileitem.storage.as_deref().unwrap_or("local") == "local";
        let directory = if local {
            storage
                .get_item(std::path::Path::new(&directory_path))
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let Some(directory) = directory.filter(|d| d.kind.as_deref() == Some("dir")) else {
            tracing::warn!("推荐集数定位模板失败：目录不存在 - {path}");
            return Err("目录不存在".to_owned());
        };
        let listed = mp_transfer_flow::candidates::list_files(storage, &directory).await;
        Ok(listed
            .into_iter()
            .filter(|item| item.kind.as_deref() == Some("file"))
            .filter(|item| self.is_sample_file(item))
            .filter(|item| !is_hidden_or_recycle_path(path_text(item).as_deref()))
            .collect())
    }

    /// `recommend_episode_format`：收集样本并推荐。
    ///
    /// `fileitems` 中的 `None` 对应请求列表里的 `null` 元素。
    ///
    /// # Errors
    ///
    /// 无法推荐时返回面向用户的原因文案。
    pub async fn recommend_episode_format(
        &self,
        storage: &LocalStorage,
        rules: &[EpisodeFormatRule],
        fileitem: Option<&FileItem>,
        fileitems: Option<&[Option<FileItem>]>,
    ) -> RecommendResult {
        let fileitems = fileitems.filter(|items| !items.is_empty());
        if fileitem.is_none() && fileitems.is_none() {
            return Err("缺少目录参数".to_owned());
        }
        let samples = if let Some(items) = fileitems {
            self.selected_sample_files(items)?
        } else {
            let Some(fileitem) = fileitem.filter(|f| path_text(f).is_some_and(|p| !p.is_empty()))
            else {
                return Err("缺少目录参数".to_owned());
            };
            self.directory_sample_files(storage, fileitem).await?
        };
        self.recommend(rules, &samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn episode_values_follow_python() {
        assert_eq!(parse_episode_value(Some("E01-E03")), (Some(1), Some(3)));
        assert_eq!(parse_episode_value(Some("5-5")), (Some(5), None));
        assert_eq!(parse_episode_value(Some("x")), (None, None));
        assert_eq!(
            normalize_episode_value(&Episode::List(vec!["EP01".into(), " 02".into()])),
            "01-02"
        );
        assert_eq!(build_episode_candidates("7"), ["7", "07", "007", "0007"]);
    }

    #[test]
    fn locates_episode_tokens() {
        assert_eq!(
            locate_episode("Show - 05 [1080p].mkv", Some("5")),
            Some((7, 9))
        );
        assert_eq!(locate_episode("Show.S01E12.mkv", Some("12")), Some((9, 11)));
        assert_eq!(locate_episode("第3話.mkv", Some("3")), Some((1, 2)));
    }

    #[test]
    fn variable_span_matches_python() {
        assert_eq!(
            calculate_variable_span("abcX", &["abcY".into()]),
            Some((3, 4))
        );
        assert_eq!(calculate_variable_span("ab", &["abc".into()]), Some((2, 2)));
        assert_eq!(calculate_variable_span("abc", &["ab".into()]), Some((2, 3)));
    }

    #[test]
    fn templates_escape_braces() {
        assert_eq!(
            build_ep_template_from_file("{a} 01.mkv", (4, 6)),
            "{{a}} {ep}.mkv"
        );
    }
}
