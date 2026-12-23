//! 自定义识别词引擎（屏蔽、替换、集数偏移与复合规则）。
//!
//! 综合移植 Python `app/domain/meta/words.py` 与上游 `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later）
//! `src/metainfo/custom_words.rs`：
//! - 完整支持 `@global` 展开、去重与防递归；
//! - 保留双侧定位 `front <> back` 的非贪婪区间匹配（`span_re`），避免误伤 `2160p`/`2.0` 等后文数字；
//! - 单侧定位无需变长后行断言，安全兼容 `fancy-regex`；
//! - 完整支持必需字面量预检（含 `\u{017f}`/`\u{212a}`/`\u{0130}` 大小写折叠）；
//! - 完整支持 `EP` 算术偏移表达式（`+` `-` `*` `/` `//` `%` 一元正负号与括号，拒绝省略运算符）。

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use fancy_regex::{Captures, Expr};
use serde::{Deserialize, Serialize};

use crate::cache::BoundedCache;
use crate::cn2an::{cn_number_to_i64, i64_to_cn_number, is_chinese_char};
use crate::regex::Regex;

/// 在临时或订阅识别词中按行引用全局自定义识别词的占位符。
pub const GLOBAL_CUSTOM_WORDS_TOKEN: &str = "@global";

/// 预检字面量的最短字符数，过短的片段几乎总会出现、预检收益不足。
const MIN_PREFILTER_LITERAL_CHARS: usize = 2;

static LEADING_ZERO_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^0+").unwrap());
static COMBINED_WORD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(.*?)\s*=>\s*(.*?)\s*&&\s*(.*?)\s*<>\s*(.*?)\s*>>\s*(.*?)\s*$").unwrap()
});
static EPISODE_NUM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[0-9一二三四五六七八九十]+").unwrap());
static SUBTITLE_EPISODE_RANGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?<!\d)\[?\s*(\d{1,4})\s*-\s*(\d{1,4})\s*(?:(?:Fin|End)(?![a-z0-9])|完结(?![\u4e00-\u9fff]))(?:\s*\](?!\d)|(?!\s*(?:\]\d|\d))\s*)",
    )
    .unwrap()
});
static SUBTITLE_EPISODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?<![全共])([0-9一二三四五六七八九十百零]+)\s*[集话話期幕](?!\s*[全共])")
        .unwrap()
});
static SUBTITLE_EPISODE_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?<![A-Za-z0-9_])Episode\s+(\d{1,4})(?![A-Za-z0-9_])").unwrap()
});
static SUBTITLE_EPISODE_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?<![A-Za-z0-9_])(?:EP|E)(\d{1,4})(?![A-Za-z0-9_])").unwrap()
});

static PREPARED_WORDS_CACHE: LazyLock<Mutex<BoundedCache<Vec<String>, Arc<PreparedWords>>>> =
    LazyLock::new(|| Mutex::new(BoundedCache::new(32)));

/// 判断单行识别词是否为 `@global` 占位符（忽略首尾空白与大小写）。
#[must_use]
pub fn is_global_custom_words_token(word: &str) -> bool {
    word.contains('@') && word.trim().eq_ignore_ascii_case(GLOBAL_CUSTOM_WORDS_TOKEN)
}

/// 规范化全局自定义识别词列表，剔除误写入的 `@global` 占位符以防递归展开。
#[must_use]
pub fn normalize_global_custom_words(configured_words: &[String]) -> Vec<String> {
    configured_words
        .iter()
        .filter(|word| !is_global_custom_words_token(word))
        .cloned()
        .collect()
}

/// 解析本次识别实际生效的自定义识别词有序列表。
///
/// - `custom_words` 为 `None` 或空切片时，沿用全局识别词；
/// - `custom_words` 非空且不含 `@global` 时，完全覆盖全局识别词；
/// - `custom_words` 非空且包含 `@global` 时，仅在首次出现 `@global` 的位置原地展开全局识别词，
///   重复的 `@global` 自动忽略以避免重复偏移。
#[must_use]
pub fn resolve_custom_words(
    custom_words: Option<&[String]>,
    global_words: &[String],
) -> Vec<String> {
    let resolved_global = normalize_global_custom_words(global_words);
    let Some(custom) = custom_words.filter(|list| !list.is_empty()) else {
        return resolved_global;
    };
    if !custom.iter().any(|word| is_global_custom_words_token(word)) {
        return custom.to_vec();
    }
    let mut merged = Vec::with_capacity(custom.len() + resolved_global.len());
    let mut expanded = false;
    for word in custom {
        if is_global_custom_words_token(word) {
            if !expanded {
                merged.extend(resolved_global.iter().cloned());
                expanded = true;
            }
            continue;
        }
        merged.push(word.clone());
    }
    merged
}

/// 识别词预处理结果。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WordsResult {
    /// 应用识别词后的主标题。
    pub title: String,
    /// 应用识别词后的副标题。
    pub subtitle: Option<String>,
    /// 实际命中的识别词原文列表，保持应用顺序。
    pub apply_words: Vec<String>,
}

/// 替换类规则命中所必需的字面量集合：标题中一个都不出现时正则必然不命中。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LiteralPrefilter {
    needles: Vec<String>,
    casei: bool,
}

#[derive(Clone, Debug)]
enum WordRuleKind {
    Block {
        pattern: String,
    },
    Replace {
        pattern: String,
        replacement: String,
    },
    Offset {
        front: String,
        back: String,
        offset: String,
    },
    ReplaceAndOffset {
        pattern: String,
        replacement: String,
        front: String,
        back: String,
        offset: String,
    },
}

#[derive(Clone, Debug)]
struct CompiledWordRule {
    raw: String,
    kind: WordRuleKind,
}

/// 随解析选项保存的整份预编译识别词束。
#[derive(Default)]
pub struct PreparedWords {
    rules: Vec<CompiledWordRule>,
    regexes: HashMap<String, Option<Regex>>,
    /// 标记对应正则在忽略大小写模式下是否包含可能匹配 `İ`（U+0130）的字母 `i`。
    has_casei_i: HashMap<String, bool>,
    /// 按替换正则文本缓存的必需字面量预检。
    prefilters: HashMap<String, LiteralPrefilter>,
}

impl PreparedWords {
    /// 一次解析并编译整份词表；无效正则记为 `None`，后续不再重复编译。
    #[must_use]
    pub fn new(words: &[String]) -> Self {
        let mut prepared = Self::default();
        for word in words {
            if word.is_empty() || word.starts_with('#') {
                continue;
            }
            let Some(kind) = parse_custom_word(word) else {
                continue;
            };
            match &kind {
                WordRuleKind::Block { pattern } | WordRuleKind::Replace { pattern, .. } => {
                    prepared.register_replace_pattern(pattern);
                }
                WordRuleKind::Offset { front, back, .. } => {
                    prepared.register_offset_patterns(front, back);
                }
                WordRuleKind::ReplaceAndOffset {
                    pattern,
                    front,
                    back,
                    ..
                } => {
                    prepared.register_replace_pattern(pattern);
                    prepared.register_offset_patterns(front, back);
                }
            }
            prepared.rules.push(CompiledWordRule {
                raw: word.clone(),
                kind,
            });
        }
        prepared
    }

    /// 按整份词表内容从有界缓存复用或构建 [`PreparedWords`]。
    #[must_use]
    pub fn cached(words: &[String]) -> Arc<Self> {
        let key = words.to_vec();
        {
            let mut cache = PREPARED_WORDS_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = cache.get_cloned(&key) {
                return existing;
            }
        }
        let compiled = Arc::new(Self::new(words));
        let mut cache = PREPARED_WORDS_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.insert(key, Arc::clone(&compiled));
        compiled
    }

    /// 判断词表是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// 顺序执行全部预编译规则，返回处理后的标题、副标题及命中记录。
    #[must_use]
    pub fn apply(&self, title: &str, subtitle: Option<&str>) -> WordsResult {
        if self.rules.is_empty() {
            return WordsResult {
                title: title.to_string(),
                subtitle: subtitle.map(str::to_string),
                apply_words: Vec::new(),
            };
        }
        let mut current_title = title.to_string();
        let mut current_subtitle = subtitle.map(str::to_string);
        let mut applied = Vec::new();
        let mut folded: Option<String> = None;

        for rule in &self.rules {
            if self.apply_single_rule(rule, &mut current_title, &mut current_subtitle, &mut folded)
            {
                applied.push(rule.raw.clone());
            }
        }

        WordsResult {
            title: current_title,
            subtitle: current_subtitle,
            apply_words: applied,
        }
    }

    /// 执行单条预编译识别词规则，返回该条规则是否命中。
    fn apply_single_rule(
        &self,
        rule: &CompiledWordRule,
        current_title: &mut String,
        current_subtitle: &mut Option<String>,
        folded: &mut Option<String>,
    ) -> bool {
        match &rule.kind {
            WordRuleKind::Block { pattern } => {
                if !self.may_match(pattern, current_title, folded) {
                    return false;
                }
                let (new_title, state) = self.replace_regex(current_title, pattern, "");
                if new_title != *current_title {
                    *folded = None;
                    *current_title = new_title;
                }
                state
            }
            WordRuleKind::Replace {
                pattern,
                replacement,
            } => {
                if !self.may_match(pattern, current_title, folded) {
                    return false;
                }
                let (new_title, state) = self.replace_regex(current_title, pattern, replacement);
                if new_title != *current_title {
                    *folded = None;
                    *current_title = new_title;
                }
                state
            }
            WordRuleKind::Offset {
                front,
                back,
                offset,
            } => {
                let (new_title, new_sub, state) = self.episode_offset_with_subtitle(
                    current_title,
                    current_subtitle.as_deref(),
                    front,
                    back,
                    offset,
                );
                if new_title != *current_title {
                    *folded = None;
                    *current_title = new_title;
                }
                *current_subtitle = new_sub;
                state
            }
            WordRuleKind::ReplaceAndOffset {
                pattern,
                replacement,
                front,
                back,
                offset,
            } => {
                if !self.may_match(pattern, current_title, folded) {
                    return false;
                }
                let (new_title, replace_state) =
                    self.replace_regex(current_title, pattern, replacement);
                if new_title != *current_title {
                    *folded = None;
                    *current_title = new_title;
                }
                if !replace_state {
                    return false;
                }
                let (offset_title, offset_sub, offset_state) = self.episode_offset_with_subtitle(
                    current_title,
                    current_subtitle.as_deref(),
                    front,
                    back,
                    offset,
                );
                if offset_title != *current_title {
                    *folded = None;
                    *current_title = offset_title;
                }
                *current_subtitle = offset_sub;
                offset_state
            }
        }
    }

    fn register_replace_pattern(&mut self, pattern: &str) {
        self.register_pattern(pattern);
        if !self.prefilters.contains_key(pattern) {
            let compiled = matches!(self.regexes.get(pattern), Some(Some(_)));
            if let Some(filter) = compiled.then(|| literal_prefilter(pattern)).flatten() {
                self.prefilters.insert(pattern.to_string(), filter);
            }
        }
    }

    fn register_offset_patterns(&mut self, front: &str, back: &str) {
        if !front.is_empty() {
            self.register_pattern(front);
        }
        if !back.is_empty() {
            self.register_pattern(back);
        }
        if !front.is_empty() && !back.is_empty() {
            let span = span_pattern(front, back);
            self.register_pattern(&span);
        }
    }

    fn register_pattern(&mut self, pattern: &str) {
        if self.regexes.contains_key(pattern) {
            return;
        }
        let compiled = Regex::new(pattern).ok();
        let needs_dotted_i = compiled.is_some() && pattern_has_casei_i(pattern);
        self.regexes.insert(pattern.to_string(), compiled);
        if needs_dotted_i {
            self.has_casei_i.insert(pattern.to_string(), true);
        }
    }

    fn regex(&self, pattern: &str) -> Option<&Regex> {
        self.regexes.get(pattern)?.as_ref()
    }

    fn may_match(&self, pattern: &str, title: &str, folded: &mut Option<String>) -> bool {
        let Some(filter) = self.prefilters.get(pattern) else {
            return true;
        };
        let haystack = if filter.casei {
            folded
                .get_or_insert_with(|| fold_for_prefilter(title))
                .as_str()
        } else {
            title
        };
        filter
            .needles
            .iter()
            .any(|needle| haystack.contains(needle.as_str()))
    }

    fn replace_regex(&self, title: &str, pattern: &str, replacement: &str) -> (String, bool) {
        let Some(regex) = self.regex(pattern) else {
            return (title.to_string(), false);
        };
        // Python `regex` 模块在忽略大小写模式下会将 `İ`（U+0130）与 `i`/`I` 视为等价，
        // 而 Rust `regex-syntax` 采用 Unicode Simple Case Folding 不折叠 U+0130。
        // 仅在正则存在忽略大小写 `i` 且文本含 `İ` 时走坐标保留折叠替换，避免影响正常快路径。
        if self.has_casei_i.contains_key(pattern) && title.contains('\u{0130}') {
            return replace_with_dotted_i_compat(title, regex, replacement);
        }
        let Ok(result) = regex.inner.try_replacen(title, 0, |cap: &Captures<'_>| {
            expand_python_replacement(cap, replacement)
        }) else {
            return (title.to_string(), false);
        };
        let matched = matches!(result, Cow::Owned(_));
        (result.into_owned(), matched)
    }

    fn episode_offset(&self, title: &str, front: &str, back: &str, offset: &str) -> (String, bool) {
        if !back.is_empty() && !self.regex(back).is_some_and(|re| re.is_match(title)) {
            return (title.to_string(), false);
        }
        if !front.is_empty() && !self.regex(front).is_some_and(|re| re.is_match(title)) {
            return (title.to_string(), false);
        }
        match (!front.is_empty(), !back.is_empty()) {
            (true, true) => self.episode_offset_between(title, front, back, offset),
            (true, false) => self.episode_offset_after_front(title, front, offset),
            (false, true) => self.episode_offset_before_back(title, back, offset),
            (false, false) => match replace_episode_numbers_in_slice(title, offset) {
                Some((replaced, count)) if count > 0 => (replaced, true),
                _ => (title.to_string(), false),
            },
        }
    }

    /// 双侧定位均非空：仅在每个非贪婪 `front...back` 区间内替换数字（对齐 Python `words.py`）。
    fn episode_offset_between(
        &self,
        title: &str,
        front: &str,
        back: &str,
        offset: &str,
    ) -> (String, bool) {
        let span_key = span_pattern(front, back);
        let Some(span_re) = self.regex(&span_key) else {
            return (title.to_string(), false);
        };
        let matches: Vec<(usize, usize)> = span_re
            .captures_iter(title)
            .filter_map(|cap| cap.name("mid").map(|m| (m.start(), m.end())))
            .collect();
        if matches.is_empty() {
            return (title.to_string(), false);
        }
        let mut out = String::with_capacity(title.len());
        let mut cursor = 0usize;
        let mut total_count = 0usize;
        for (mid_start, mid_end) in matches {
            if mid_start < cursor {
                continue;
            }
            out.push_str(&title[cursor..mid_start]);
            let Some((replaced_mid, count)) =
                replace_episode_numbers_in_slice(&title[mid_start..mid_end], offset)
            else {
                return (title.to_string(), false);
            };
            out.push_str(&replaced_mid);
            total_count += count;
            cursor = mid_end;
        }
        out.push_str(&title[cursor..]);
        if total_count > 0 {
            (out, true)
        } else {
            (title.to_string(), false)
        }
    }

    /// 仅前定位非空：替换首个 `front` 结束位置之后的全部数字。
    fn episode_offset_after_front(&self, title: &str, front: &str, offset: &str) -> (String, bool) {
        let Some(front_re) = self.regex(front) else {
            return (title.to_string(), false);
        };
        let Some(first_front) = front_re.find(title) else {
            return (title.to_string(), false);
        };
        let start = first_front.end();
        match replace_episode_numbers_in_slice(&title[start..], offset) {
            Some((replaced_tail, count)) if count > 0 => {
                (format!("{}{}", &title[..start], replaced_tail), true)
            }
            _ => (title.to_string(), false),
        }
    }

    /// 仅后定位非空：替换右侧存在 `back` 匹配的全部数字。
    fn episode_offset_before_back(&self, title: &str, back: &str, offset: &str) -> (String, bool) {
        let Some(back_re) = self.regex(back) else {
            return (title.to_string(), false);
        };
        let mut out = String::with_capacity(title.len());
        let mut cursor = 0usize;
        let mut count = 0usize;
        for cap in EPISODE_NUM_RE.captures_iter(title) {
            let Some(m) = cap.get(0) else {
                continue;
            };
            if !back_re.is_match(&title[m.end()..]) {
                continue;
            }
            let Some(number) = cn_number_to_i64(m.as_str()) else {
                return (title.to_string(), false);
            };
            let Some(offset_value) = calculate_episode_offset(offset, number) else {
                return (title.to_string(), false);
            };
            out.push_str(&title[cursor..m.start()]);
            out.push_str(&format_episode_offset(m.as_str(), offset_value));
            cursor = m.end();
            count += 1;
        }
        out.push_str(&title[cursor..]);
        if count > 0 {
            (out, true)
        } else {
            (title.to_string(), false)
        }
    }

    fn episode_offset_with_subtitle(
        &self,
        title: &str,
        subtitle: Option<&str>,
        front: &str,
        back: &str,
        offset: &str,
    ) -> (String, Option<String>, bool) {
        let (new_title, title_state) = self.episode_offset(title, front, back, offset);
        if title_state {
            return (new_title, subtitle.map(str::to_string), true);
        }
        let Some(sub) = subtitle.filter(|s| !s.is_empty()) else {
            return (title.to_string(), subtitle.map(str::to_string), false);
        };
        let (new_sub, sub_state) = self.episode_offset(sub, front, back, offset);
        if sub_state {
            return (title.to_string(), Some(new_sub), true);
        }
        let context = format!("{title} {sub}");
        if !self.locators_match(&context, front, back) {
            return (title.to_string(), Some(sub.to_string()), false);
        }
        let (offset_sub, offset_state) = episode_offset_subtitle(sub, offset);
        if offset_state {
            (title.to_string(), Some(offset_sub), true)
        } else {
            (title.to_string(), Some(sub.to_string()), false)
        }
    }

    fn locators_match(&self, text: &str, front: &str, back: &str) -> bool {
        for locator in [front, back] {
            if !locator.is_empty() && !self.regex(locator).is_some_and(|re| re.is_match(text)) {
                return false;
            }
        }
        true
    }
}

/// 自定义识别词匹配器，持有可选的全局识别词表。
#[derive(Clone, Debug, Default)]
pub struct WordsMatcher {
    global_words: Vec<String>,
}

impl WordsMatcher {
    /// 创建全局词表为空的匹配器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 创建绑定指定全局识别词列表的匹配器。
    #[must_use]
    pub fn with_global_words(global_words: Vec<String>) -> Self {
        Self { global_words }
    }

    /// 预处理主标题（等价 Python `WordsMatcher.prepare`）。
    #[must_use]
    pub fn prepare(&self, title: &str, custom_words: Option<&[String]>) -> (String, Vec<String>) {
        let res = self.prepare_with_subtitle(title, None, custom_words);
        (res.title, res.apply_words)
    }

    /// 预处理主标题与副标题，支持跨字段集数偏移（等价 Python `WordsMatcher.prepare_with_subtitle`）。
    #[must_use]
    pub fn prepare_with_subtitle(
        &self,
        title: &str,
        subtitle: Option<&str>,
        custom_words: Option<&[String]>,
    ) -> WordsResult {
        let resolved = resolve_custom_words(custom_words, &self.global_words);
        if resolved.is_empty() {
            return WordsResult {
                title: title.to_string(),
                subtitle: subtitle.map(str::to_string),
                apply_words: Vec::new(),
            };
        }
        let prepared = PreparedWords::cached(&resolved);
        prepared.apply(title, subtitle)
    }

    /// 直接按给定识别词列表执行预处理，不读取全局词表（等价 Python `WordsMatcher._apply_compiled_rules`）。
    #[must_use]
    pub fn apply_rules(title: &str, subtitle: Option<&str>, words: &[String]) -> WordsResult {
        if words.is_empty() {
            return WordsResult {
                title: title.to_string(),
                subtitle: subtitle.map(str::to_string),
                apply_words: Vec::new(),
            };
        }
        let prepared = PreparedWords::cached(words);
        prepared.apply(title, subtitle)
    }
}

fn span_pattern(front: &str, back: &str) -> String {
    format!("(?:{front})(?P<mid>.*?)(?:{back})")
}

/// 替换单个片段中的全部集数数字；若表达式非法导致某处计算失败则返回 `None`（保持原串不变）。
fn replace_episode_numbers_in_slice(slice: &str, offset: &str) -> Option<(String, usize)> {
    let mut out = String::with_capacity(slice.len());
    let mut cursor = 0usize;
    let mut count = 0usize;
    for cap in EPISODE_NUM_RE.captures_iter(slice) {
        let Some(m) = cap.get(0) else {
            continue;
        };
        let number = cn_number_to_i64(m.as_str())?;
        let offset_value = calculate_episode_offset(offset, number)?;
        out.push_str(&slice[cursor..m.start()]);
        out.push_str(&format_episode_offset(m.as_str(), offset_value));
        cursor = m.end();
        count += 1;
    }
    out.push_str(&slice[cursor..]);
    Some((out, count))
}

/// 检查解析树中是否存在忽略大小写的 `i`/`I` 字面量。
fn pattern_has_casei_i(pattern: &str) -> bool {
    let Ok(tree) = Expr::parse_tree(pattern) else {
        return false;
    };
    expr_has_casei_i(&tree.expr)
}

fn expr_has_casei_i(expr: &Expr) -> bool {
    match expr {
        Expr::Literal { val, casei } => {
            *casei && val.chars().any(|ch| ch.eq_ignore_ascii_case(&'i'))
        }
        Expr::Concat(items) | Expr::Alt(items) => items.iter().any(expr_has_casei_i),
        Expr::Group(inner) => expr_has_casei_i(inner),
        Expr::Repeat { child, .. } => expr_has_casei_i(child),
        Expr::LookAround(inner, _) | Expr::AtomicGroup(inner) => expr_has_casei_i(inner),
        Expr::Delegate { inner, casei, .. } => {
            *casei && inner.chars().any(|ch| ch.eq_ignore_ascii_case(&'i'))
        }
        _ => false,
    }
}

/// 在保留原文本字符坐标的前提下，将 `İ`（U+0130）临时映射为 `i` 执行正则替换，
/// 未命中区间与反向引用均从原文本切片还原，确保只对齐 Python `regex` 的 `(?i)` 折叠语义。
fn replace_with_dotted_i_compat(title: &str, regex: &Regex, replacement: &str) -> (String, bool) {
    let mut mapped = String::with_capacity(title.len());
    // 记录 mapped 中每个字节起点对应到原 title 的字节偏移，末尾附带 sentinel。
    let mut mapped_to_orig: Vec<(usize, usize)> = Vec::new();
    for (orig_idx, ch) in title.char_indices() {
        let mapped_idx = mapped.len();
        mapped_to_orig.push((mapped_idx, orig_idx));
        if ch == '\u{0130}' {
            mapped.push('i');
        } else {
            mapped.push(ch);
        }
    }
    mapped_to_orig.push((mapped.len(), title.len()));

    let to_orig = |mapped_pos: usize| -> usize {
        match mapped_to_orig.binary_search_by_key(&mapped_pos, |(m, _)| *m) {
            Ok(idx) => mapped_to_orig[idx].1,
            Err(idx) => mapped_to_orig.get(idx).map_or(title.len(), |(_, o)| *o),
        }
    };

    let mut out = String::with_capacity(title.len());
    let mut last_orig = 0usize;
    let mut matched = false;
    for cap in regex.captures_iter(&mapped) {
        let Some(whole) = cap.get(0) else {
            continue;
        };
        matched = true;
        let orig_start = to_orig(whole.start());
        let orig_end = to_orig(whole.end());
        out.push_str(&title[last_orig..orig_start]);
        out.push_str(&expand_python_replacement_with_orig(
            &cap,
            replacement,
            title,
            &to_orig,
        ));
        last_orig = orig_end;
    }
    if !matched {
        return (title.to_string(), false);
    }
    out.push_str(&title[last_orig..]);
    (out, true)
}

/// 按预检口径折叠大小写：先折叠特殊字符再转小写。
fn fold_for_prefilter(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\u{017f}' => folded.push('s'),
            '\u{212a}' => folded.push('k'),
            '\u{0131}' | '\u{0130}' => folded.push('i'),
            _ => folded.extend(ch.to_lowercase()),
        }
    }
    folded
}

/// 忽略大小写时只接受 ASCII 或无大小写区分字符。
fn prefilter_char_allowed(ch: char, casei: bool) -> bool {
    !casei || ch.is_ascii() || (!ch.is_lowercase() && !ch.is_uppercase())
}

/// 用执行引擎自身的解析树推导必需字面量，保证预检与实际匹配语义一致。
pub(crate) fn literal_prefilter(pattern: &str) -> Option<LiteralPrefilter> {
    let tree = Expr::parse_tree(pattern).ok()?;
    let mut casei = false;
    let needles = required_literals(&tree.expr, &mut casei)?;
    let needles = if casei {
        let mut folded = Vec::with_capacity(needles.len());
        for needle in needles {
            let value = fold_for_prefilter(&needle);
            if !folded.contains(&value) {
                folded.push(value);
            }
        }
        folded
    } else {
        needles
    };
    Some(LiteralPrefilter { needles, casei })
}

fn required_literals(expr: &Expr, casei: &mut bool) -> Option<Vec<String>> {
    let mut candidates: Vec<(Vec<String>, bool)> = Vec::new();
    let mut run = String::new();
    let mut run_casei = false;
    collect_required(expr, &mut candidates, &mut run, &mut run_casei);
    flush_run(&mut candidates, &mut run, &mut run_casei);
    let (needles, needles_casei) = candidates
        .into_iter()
        .filter(|(items, _)| {
            items
                .iter()
                .all(|item| item.chars().count() >= MIN_PREFILTER_LITERAL_CHARS)
        })
        .max_by_key(|(items, _)| {
            let shortest = items.iter().map(|item| item.chars().count()).min();
            (shortest.unwrap_or(0), std::cmp::Reverse(items.len()))
        })?;
    *casei |= needles_casei;
    Some(needles)
}

fn flush_run(candidates: &mut Vec<(Vec<String>, bool)>, run: &mut String, run_casei: &mut bool) {
    if !run.is_empty() {
        candidates.push((vec![std::mem::take(run)], *run_casei));
    }
    *run_casei = false;
}

fn collect_required(
    expr: &Expr,
    candidates: &mut Vec<(Vec<String>, bool)>,
    run: &mut String,
    run_casei: &mut bool,
) {
    match expr {
        Expr::Literal { val, casei } => {
            for ch in val.chars() {
                if prefilter_char_allowed(ch, *casei) {
                    run.push(ch);
                    *run_casei |= *casei;
                } else {
                    flush_run(candidates, run, run_casei);
                }
            }
        }
        Expr::Assertion(_) => {}
        Expr::Concat(items) => {
            for item in items {
                collect_required(item, candidates, run, run_casei);
            }
        }
        Expr::Group(inner) => collect_required(inner, candidates, run, run_casei),
        Expr::Alt(alternatives) => {
            flush_run(candidates, run, run_casei);
            let mut merged: Vec<String> = Vec::new();
            let mut merged_casei = false;
            for alternative in alternatives {
                let mut alt_casei = false;
                let Some(items) = required_literals(alternative, &mut alt_casei) else {
                    return;
                };
                merged_casei |= alt_casei;
                for item in items {
                    if !merged.contains(&item) {
                        merged.push(item);
                    }
                }
            }
            if !merged.is_empty() {
                candidates.push((merged, merged_casei));
            }
        }
        Expr::Repeat { child, lo, .. } if *lo >= 1 => {
            flush_run(candidates, run, run_casei);
            let mut child_casei = false;
            if let Some(items) = required_literals(child, &mut child_casei) {
                candidates.push((items, child_casei));
            }
        }
        _ => flush_run(candidates, run, run_casei),
    }
}

/// 解析单条自定义识别词格式。
/// 一条识别词拆出的各部分，供切换前检查逐条试编译（工单 #109）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CustomWordParts {
    /// 识别时要编译的正则：用途与正则原文。
    pub patterns: Vec<(&'static str, String)>,
    /// 替换文本。
    pub replacement: Option<String>,
    /// 集数偏移表达式。
    pub offset: Option<String>,
}

/// 按识别时的规则拆开一条识别词。
///
/// 空行、`#` 开头的注释与 `@global` 为 `Ok(None)`；同时含四种分隔符却不符合复合格式的为 `Err`，识别时会被忽略。
///
/// # Errors
///
/// 复合识别词格式不正确。
pub fn custom_word_parts(word: &str) -> Result<Option<CustomWordParts>, &'static str> {
    if word.starts_with('#') || word.trim().is_empty() || is_global_custom_words_token(word) {
        return Ok(None);
    }
    let kind = parse_custom_word(word).ok_or("复合识别词格式不正确")?;
    let mut parts = CustomWordParts::default();
    let locators = |parts: &mut CustomWordParts, front: String, back: String| {
        let span = (!front.is_empty() && !back.is_empty()).then(|| span_pattern(&front, &back));
        for (name, pattern) in [("前定位词", front), ("后定位词", back)] {
            if !pattern.is_empty() {
                parts.patterns.push((name, pattern));
            }
        }
        parts
            .patterns
            .extend(span.map(|span| ("前后定位词合成的区间", span)));
    };
    match kind {
        WordRuleKind::Block { pattern } => parts.patterns.push(("屏蔽词", pattern)),
        WordRuleKind::Replace {
            pattern,
            replacement,
        } => {
            parts.patterns.push(("被替换词", pattern));
            parts.replacement = Some(replacement);
        }
        WordRuleKind::Offset {
            front,
            back,
            offset,
        } => {
            locators(&mut parts, front, back);
            parts.offset = Some(offset);
        }
        WordRuleKind::ReplaceAndOffset {
            pattern,
            replacement,
            front,
            back,
            offset,
        } => {
            parts.patterns.push(("被替换词", pattern));
            parts.replacement = Some(replacement);
            locators(&mut parts, front, back);
            parts.offset = Some(offset);
        }
    }
    Ok(Some(parts))
}

fn parse_custom_word(word: &str) -> Option<WordRuleKind> {
    if word.contains(" => ")
        && word.contains(" && ")
        && word.contains(" >> ")
        && word.contains(" <> ")
    {
        let cap = COMBINED_WORD_RE.captures(word)?;
        return Some(WordRuleKind::ReplaceAndOffset {
            pattern: cap.get(1)?.as_str().trim().to_string(),
            replacement: cap.get(2)?.as_str().trim().to_string(),
            front: cap.get(3)?.as_str().trim().to_string(),
            back: cap.get(4)?.as_str().trim().to_string(),
            offset: cap.get(5)?.as_str().trim().to_string(),
        });
    }
    if word.contains(" => ") {
        let mut parts = word.split(" => ");
        let pattern = parts.next()?.to_string();
        let replacement = parts.next()?.to_string();
        return Some(WordRuleKind::Replace {
            pattern,
            replacement,
        });
    }
    if word.contains(" >> ") && word.contains(" <> ") {
        let mut parts = word.split(" <> ");
        let front = parts.next()?.to_string();
        let rest = parts.next()?;
        let mut offsets = rest.split(" >> ");
        let back = offsets.next()?.to_string();
        let offset = offsets.next()?.to_string();
        return Some(WordRuleKind::Offset {
            front,
            back,
            offset,
        });
    }
    (!word.trim().is_empty()).then(|| WordRuleKind::Block {
        pattern: word.to_string(),
    })
}

/// 收集副标题中会被 `MetaBase` 识别为集数的数字字节区间。
fn subtitle_episode_spans(subtitle: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    for captures in SUBTITLE_EPISODE_RANGE_RE.captures_iter(subtitle) {
        push_capture_span(&mut spans, &captures, 1);
        push_capture_span(&mut spans, &captures, 2);
    }
    for captures in SUBTITLE_EPISODE_RE.captures_iter(subtitle) {
        push_capture_span(&mut spans, &captures, 1);
    }
    for captures in SUBTITLE_EPISODE_TITLE_RE.captures_iter(subtitle) {
        push_capture_span(&mut spans, &captures, 1);
    }
    for captures in SUBTITLE_EPISODE_TOKEN_RE.captures_iter(subtitle) {
        push_capture_span(&mut spans, &captures, 1);
    }
    spans.sort_unstable_by_key(|(start, _)| *start);
    spans
}

fn push_capture_span(spans: &mut Vec<(usize, usize)>, captures: &Captures<'_>, index: usize) {
    let Some(value) = captures.get(index) else {
        return;
    };
    let span = (value.start(), value.end());
    if !spans
        .iter()
        .any(|(start, end)| span.0 < *end && span.1 > *start)
    {
        spans.push(span);
    }
}

/// 仅偏移副标题中的集数表达式，避免改动季数或年份。
fn episode_offset_subtitle(subtitle: &str, offset: &str) -> (String, bool) {
    let spans = subtitle_episode_spans(subtitle);
    if spans.is_empty() {
        return (subtitle.to_string(), false);
    }
    let mut replacements = Vec::with_capacity(spans.len());
    for (start, end) in &spans {
        let value = &subtitle[*start..*end];
        let Some(number) = cn_number_to_i64(value) else {
            return (subtitle.to_string(), false);
        };
        let Some(offset_value) = calculate_episode_offset(offset, number) else {
            return (subtitle.to_string(), false);
        };
        replacements.push((*start, *end, format_episode_offset(value, offset_value)));
    }
    let mut result = subtitle.to_string();
    for (start, end, replacement) in replacements.into_iter().rev() {
        result.replace_range(start..end, &replacement);
    }
    (result, true)
}

/// 按 Python `regex.sub` 语义展开替换字符串（支持 `\1`、`\g<1>`、`\g<name>`、`\\`、`\n`、`\r`、`\t`）。
fn expand_python_replacement(cap: &Captures<'_>, replacement: &str) -> String {
    expand_python_replacement_inner(cap, replacement, |m| m.as_str())
}

fn expand_python_replacement_with_orig(
    cap: &Captures<'_>,
    replacement: &str,
    orig: &str,
    to_orig: &impl Fn(usize) -> usize,
) -> String {
    expand_python_replacement_inner(cap, replacement, |m| {
        &orig[to_orig(m.start())..to_orig(m.end())]
    })
}

fn expand_python_replacement_inner<'a>(
    cap: &Captures<'a>,
    replacement: &str,
    extract: impl Fn(fancy_regex::Match<'a>) -> &'a str,
) -> String {
    let mut result = String::with_capacity(replacement.len());
    let mut chars = replacement.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            result.push(ch);
            continue;
        }
        let Some(next) = chars.next() else {
            result.push('\\');
            break;
        };
        if next.is_ascii_digit() {
            let mut index = next.to_digit(10).unwrap_or(0) as usize;
            while let Some(peek) = chars.peek().copied().filter(char::is_ascii_digit) {
                chars.next();
                index = index.saturating_mul(10) + peek.to_digit(10).unwrap_or(0) as usize;
            }
            if let Some(group) = cap.get(index) {
                result.push_str(extract(group));
            }
        } else if next == 'g' && chars.peek() == Some(&'<') {
            chars.next();
            let mut name = String::new();
            for c in chars.by_ref() {
                if c == '>' {
                    break;
                }
                name.push(c);
            }
            if let Ok(index) = name.parse::<usize>() {
                if let Some(group) = cap.get(index) {
                    result.push_str(extract(group));
                }
            } else if let Some(group) = cap.name(&name) {
                result.push_str(extract(group));
            }
        } else {
            match next {
                '\\' => result.push('\\'),
                'n' => result.push('\n'),
                'r' => result.push('\r'),
                't' => result.push('\t'),
                other => {
                    result.push(other);
                }
            }
        }
    }
    result
}

/// 按原集数格式输出偏移后的集数字符串（保留中文数字或前导零宽度）。
fn format_episode_offset(value: &str, offset_value: i64) -> String {
    if value.chars().any(is_chinese_char) {
        return i64_to_cn_number(offset_value);
    }
    if LEADING_ZERO_RE.find(value).is_none() {
        return offset_value.to_string();
    }
    let width = value.len();
    if offset_value < 0 {
        return format!("-{:0width$}", offset_value.saturating_abs(), width = width);
    }
    format!("{offset_value:0width$}")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OffsetToken {
    Number(i64),
    Plus,
    Minus,
    Star,
    Slash,
    DoubleSlash,
    Percent,
    LeftParen,
    RightParen,
}

#[derive(Clone, Copy, Debug)]
enum EvalVal {
    Int(i64),
    Float(f64),
}

impl EvalVal {
    #[allow(clippy::cast_precision_loss)]
    fn as_f64(self) -> f64 {
        match self {
            Self::Int(v) => v as f64,
            Self::Float(v) => v,
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn into_i64(self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(v),
            Self::Float(v) => v.is_finite().then_some(v as i64),
        }
    }
}

/// 按 Python 白名单算术语法计算 `EP` 集数偏移表达式。
///
/// 支持整数、`EP` 占位符、括号及 `+`、`-`、`*`、`/`、`//`、`%` 和一元正负号；
/// 拒绝省略运算符（如 `2EP`、`EP2`）及非法标识符。
#[must_use]
pub fn calculate_episode_offset(expr: &str, episode: i64) -> Option<i64> {
    let tokens = tokenize_episode_offset(expr, episode)?;
    let mut parser = EpisodeOffsetParser {
        tokens: &tokens,
        index: 0,
    };
    let value = parser.parse_expression()?;
    if parser.index != tokens.len() {
        return None;
    }
    value.into_i64()
}

fn tokenize_episode_offset(expr: &str, episode: i64) -> Option<Vec<OffsetToken>> {
    let chars: Vec<char> = expr.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            // 数字紧跟字母或下划线（如 `2EP`）属于省略运算符或非法 token。
            if i < chars.len() && (chars[i].is_ascii_alphabetic() || chars[i] == '_') {
                return None;
            }
            let num: i64 = chars[start..i].iter().collect::<String>().parse().ok()?;
            tokens.push(OffsetToken::Number(num));
            continue;
        }
        if ch == 'E' && chars.get(i + 1) == Some(&'P') {
            // 校验 `EP` 后方边界：不能紧跟字母、数字或下划线（如 `EP2`、`EPX`）。
            if chars
                .get(i + 2)
                .is_some_and(|next| next.is_ascii_alphanumeric() || *next == '_')
            {
                return None;
            }
            tokens.push(OffsetToken::Number(episode));
            i += 2;
            continue;
        }
        if ch == '/' && chars.get(i + 1) == Some(&'/') {
            tokens.push(OffsetToken::DoubleSlash);
            i += 2;
            continue;
        }
        let token = match ch {
            '+' => OffsetToken::Plus,
            '-' => OffsetToken::Minus,
            '*' => OffsetToken::Star,
            '/' => OffsetToken::Slash,
            '%' => OffsetToken::Percent,
            '(' => OffsetToken::LeftParen,
            ')' => OffsetToken::RightParen,
            _ => return None,
        };
        tokens.push(token);
        i += 1;
    }
    (!tokens.is_empty()).then_some(tokens)
}

struct EpisodeOffsetParser<'a> {
    tokens: &'a [OffsetToken],
    index: usize,
}

impl EpisodeOffsetParser<'_> {
    fn parse_expression(&mut self) -> Option<EvalVal> {
        let mut value = self.parse_term()?;
        loop {
            match self.peek() {
                Some(OffsetToken::Plus) => {
                    self.index += 1;
                    let right = self.parse_term()?;
                    value = match (value, right) {
                        (EvalVal::Int(a), EvalVal::Int(b)) => EvalVal::Int(a.checked_add(b)?),
                        (a, b) => EvalVal::Float(a.as_f64() + b.as_f64()),
                    };
                }
                Some(OffsetToken::Minus) => {
                    self.index += 1;
                    let right = self.parse_term()?;
                    value = match (value, right) {
                        (EvalVal::Int(a), EvalVal::Int(b)) => EvalVal::Int(a.checked_sub(b)?),
                        (a, b) => EvalVal::Float(a.as_f64() - b.as_f64()),
                    };
                }
                _ => return Some(value),
            }
        }
    }

    fn parse_term(&mut self) -> Option<EvalVal> {
        let mut value = self.parse_factor()?;
        loop {
            match self.peek() {
                Some(OffsetToken::Star) => {
                    self.index += 1;
                    let right = self.parse_factor()?;
                    value = match (value, right) {
                        (EvalVal::Int(a), EvalVal::Int(b)) => EvalVal::Int(a.checked_mul(b)?),
                        (a, b) => EvalVal::Float(a.as_f64() * b.as_f64()),
                    };
                }
                Some(OffsetToken::Slash) => {
                    self.index += 1;
                    let right = self.parse_factor()?;
                    let denom = right.as_f64();
                    if denom == 0.0 {
                        return None;
                    }
                    value = EvalVal::Float(value.as_f64() / denom);
                }
                Some(OffsetToken::DoubleSlash) => {
                    self.index += 1;
                    let right = self.parse_factor()?;
                    value = match (value, right) {
                        (EvalVal::Int(a), EvalVal::Int(b)) => {
                            if b == 0 {
                                return None;
                            }
                            EvalVal::Int(
                                a.checked_div_euclid(b)
                                    .map_or_else(|| None, |_| Some(python_floor_div(a, b)))?,
                            )
                        }
                        (a, b) => {
                            let denom = b.as_f64();
                            if denom == 0.0 {
                                return None;
                            }
                            EvalVal::Float((a.as_f64() / denom).floor())
                        }
                    };
                }
                Some(OffsetToken::Percent) => {
                    self.index += 1;
                    let right = self.parse_factor()?;
                    value = match (value, right) {
                        (EvalVal::Int(a), EvalVal::Int(b)) => {
                            if b == 0 {
                                return None;
                            }
                            EvalVal::Int(python_mod(a, b)?)
                        }
                        (a, b) => {
                            let denom = b.as_f64();
                            if denom == 0.0 {
                                return None;
                            }
                            let rem = a.as_f64() % denom;
                            let adjusted =
                                if (rem > 0.0 && denom < 0.0) || (rem < 0.0 && denom > 0.0) {
                                    rem + denom
                                } else {
                                    rem
                                };
                            EvalVal::Float(adjusted)
                        }
                    };
                }
                _ => return Some(value),
            }
        }
    }

    fn parse_factor(&mut self) -> Option<EvalVal> {
        match self.next()? {
            OffsetToken::Number(value) => Some(EvalVal::Int(value)),
            OffsetToken::Plus => self.parse_factor(),
            OffsetToken::Minus => match self.parse_factor()? {
                EvalVal::Int(v) => Some(EvalVal::Int(v.checked_neg()?)),
                EvalVal::Float(v) => Some(EvalVal::Float(-v)),
            },
            OffsetToken::LeftParen => {
                let value = self.parse_expression()?;
                (self.next() == Some(OffsetToken::RightParen)).then_some(value)
            }
            _ => None,
        }
    }

    fn peek(&self) -> Option<OffsetToken> {
        self.tokens.get(self.index).copied()
    }

    fn next(&mut self) -> Option<OffsetToken> {
        let token = self.peek()?;
        self.index += 1;
        Some(token)
    }
}

/// Python 语义的整数向下取整除法。
fn python_floor_div(a: i64, b: i64) -> i64 {
    let q = a / b;
    let r = a % b;
    if r != 0 && ((r < 0) != (b < 0)) {
        q - 1
    } else {
        q
    }
}

/// Python 语义的整数取模（结果符号与除数一致）。
fn python_mod(a: i64, b: i64) -> Option<i64> {
    let r = a.checked_rem(b)?;
    if r != 0 && ((r < 0) != (b < 0)) {
        r.checked_add(b)
    } else {
        Some(r)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LiteralPrefilter, PreparedWords, WordsMatcher, calculate_episode_offset, custom_word_parts,
        literal_prefilter, resolve_custom_words,
    };

    #[test]
    fn listed_patterns_are_the_ones_compiled_for_matching() {
        for word in [
            "屏蔽",
            "旧 => 新",
            "第 <> 集 >> EP+1",
            " <> 集 >> EP+1",
            "第 <>  >> EP+1",
            "旧 => 新 && 第 <> 集 >> EP-1",
            "旧 => 新 &&  <> 集 >> EP-1",
        ] {
            let parts = custom_word_parts(word).unwrap().unwrap();
            let mut listed: Vec<String> = parts.patterns.into_iter().map(|(_, p)| p).collect();
            let prepared = PreparedWords::new(&[word.to_string()]);
            let mut compiled: Vec<String> = prepared.regexes.keys().cloned().collect();
            listed.sort();
            compiled.sort();
            assert_eq!(listed, compiled, "{word}");
        }
        for word in ["", "  ", "# 注释", "@global", " @Global "] {
            assert_eq!(custom_word_parts(word), Ok(None), "{word}");
        }
        assert!(custom_word_parts("a >> b <> c && d => e").is_err());
    }

    #[test]
    fn resolves_global_token_once_and_ignores_recursion() {
        let global = vec!["@global".to_string(), "第 <> 集 >> EP+1".to_string()];
        let custom = vec![
            "@global".to_string(),
            "旧名 => 新名".to_string(),
            " @GLOBAL ".to_string(),
        ];
        assert_eq!(
            resolve_custom_words(Some(&custom), &global),
            vec!["第 <> 集 >> EP+1".to_string(), "旧名 => 新名".to_string()]
        );
    }

    #[test]
    fn offsets_only_within_front_back_span() {
        let res = WordsMatcher::apply_rules(
            "罗小黑战记 S02E42 2160p.WEB-DL.x264.AAC 2.0.mp4",
            None,
            &["(?i)S02E <> (?=[\\W_]) >> EP-40".to_string()],
        );
        assert_eq!(res.title, "罗小黑战记 S02E2 2160p.WEB-DL.x264.AAC 2.0.mp4");
        assert_eq!(res.apply_words.len(), 1);
    }

    #[test]
    fn evaluates_episode_offset_expressions() {
        assert_eq!(calculate_episode_offset("EP+12", 1), Some(13));
        assert_eq!(calculate_episode_offset("(EP-1)*2", 4), Some(6));
        assert_eq!(calculate_episode_offset("EP//2", 5), Some(2));
        assert_eq!(calculate_episode_offset("2EP", 3), None);
        assert_eq!(calculate_episode_offset("EP2", 3), None);
        assert_eq!(calculate_episode_offset("EP/0", 3), None);
    }

    #[test]
    fn handles_unicode_case_folding_for_dotted_i() {
        let rules = vec!["(?i)kis => X".to_string()];
        for matched in [
            "kis",
            "KIS",
            "\u{212a}i\u{017f}",
            "K\u{0130}\u{017f}",
            "\u{212a}\u{0130}s",
            "k\u{0130}\u{017f}",
            "k\u{0130}S",
        ] {
            let res = WordsMatcher::apply_rules(matched, None, &rules);
            assert_eq!(res.title, "X", "should match {matched:?}");
        }
        for unmatched in ["k\u{0131}s", "K\u{0131}S", "\u{212a}\u{0131}\u{017f}"] {
            let res = WordsMatcher::apply_rules(unmatched, None, &rules);
            assert_eq!(res.title, unmatched, "should not match {unmatched:?}");
        }
    }

    #[test]
    fn derives_required_literals_from_engine_parse_tree() {
        let needles = |pat: &str| {
            literal_prefilter(pat).map(|LiteralPrefilter { needles, casei }| (needles, casei))
        };
        assert_eq!(
            needles(r"宇宙世紀余話\s*#?0?(\d{1,2})"),
            Some((vec!["宇宙世紀余話".into()], false))
        );
        assert_eq!(
            needles(r"(?i)(Gundam)[.\s_]+00(?=[.\s_]+S\d{1,2}E\d{1,3})"),
            Some((vec!["gundam".into()], true))
        );
        assert_eq!(needles("a(b|)c"), None);
        assert_eq!(needles(r"\d+"), None);
        assert_eq!(needles("(?i)ß"), None);

        let prepared = PreparedWords::new(&["A => B".into(), "B => C".into()]);
        assert_eq!(prepared.apply("A", None).title, "C");
    }
}
