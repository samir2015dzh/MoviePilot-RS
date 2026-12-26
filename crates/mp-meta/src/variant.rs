//! 独立内容变体识别（纯享、加更版、抢鲜版、花絮等），正片返回 `None`。
//!
//! 移植自上游 `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later）`src/metainfo/variant.rs`。

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Regex as LinearRegex, RegexBuilder as LinearRegexBuilder};

use crate::regex::Regex as FancyRegex;

/// 剥离形如 `Pure@HDSWEB`、`Nest@ADWeb` 的子制作组标记，避免将组名前缀误判为内容变体。
static AT_GROUP_RE: LazyLock<LinearRegex> = LazyLock::new(|| {
    LinearRegex::new(r"[^\s.\-\[\]()【】（）/\\]+@[^\s.\-\[\]()【】（）/\\]+").unwrap()
});

/// 纯 ASCII 大小写不敏感预检（走 SIMD 多字面量快路径，普通标题直接短路）。
static EN_VARIANT_HINT_RE: LazyLock<LinearRegex> = LazyLock::new(|| {
    LinearRegexBuilder::new(
        r"plus|preview|pure|extra|immersive|gathering|viewing|warm|vlog|benefit|bonus|uncut",
    )
    .case_insensitive(true)
    .unicode(false)
    .build()
    .unwrap()
});

/// 定位首个季集标记（`S01E01` / `S10` / `EP04` 等），英文单词级变体仅在其后匹配以防误伤片名。
static SE_ANCHOR_RE: LazyLock<LinearRegex> = LazyLock::new(|| {
    LinearRegexBuilder::new(
        r"(?:^|[\s.\-_\[【(（])(S\d{1,3}(?:[\s._\-]?EP?\d{1,4})?|EP?\d{1,4})(?:$|[\s.\-_\]】)）A-Za-z])",
    )
    .case_insensitive(true)
    .build()
    .unwrap()
});

/// 匹配季集之后的英文内容变体词（线性 DFA，兼容 `S01E04Preview` 无点紧贴写法）。
static POST_SE_EN_VARIANT_RE: LazyLock<LinearRegex> = LazyLock::new(|| {
    LinearRegexBuilder::new(concat!(
        r"(?:^|[\s.\-_\[【(（])(?P<token>",
        r"Extra[\s._\-]+Version|",
        r"Plus[\s._\-]+Version|",
        r"Pure[\s._\-]+Version|",
        r"Advanced[\s._\-]+Bonus[\s._\-]+Scene|",
        r"Viewing[\s._\-]+Room|",
        r"Warm[\s._\-]?Up|",
        r"Immersive|",
        r"Gathering|",
        r"Preview|",
        r"Benefit|",
        r"Bonus|",
        r"Extra|",
        r"Uncut|",
        r"Plus|",
        r"Pure|",
        r"Vlog",
        r")(?:$|[\s.\-_\]】)）])"
    ))
    .case_insensitive(true)
    .build()
    .unwrap()
});

/// 位于季集之前的明确多词英文衍生短语。
static PHRASE_EN_VARIANT_RE: LazyLock<LinearRegex> = LazyLock::new(|| {
    LinearRegexBuilder::new(concat!(
        r"(?:^|[\s.\-_\[【(（])(?P<token>",
        r"Extra[\s._\-]+Version|",
        r"Plus[\s._\-]+Version|",
        r"Pure[\s._\-]+Version|",
        r"Advanced[\s._\-]+Bonus[\s._\-]+Scene|",
        r"Viewing[\s._\-]+Room",
        r")(?:$|[\s.\-_\]】)）])"
    ))
    .case_insensitive(true)
    .build()
    .unwrap()
});

/// 高确定性中文衍生词。
static ZH_VARIANT_RE: LazyLock<LinearRegex> = LazyLock::new(|| {
    LinearRegexBuilder::new(concat!(
        r"特别加更|会员\s*Plus\s*版?|加更版?|",
        r"抢[鲜先]版?|超前营业|超前彩蛋|",
        r"舞台纯享版?|纯享版?|",
        r"沉浸版?|",
        r"歌手集结|",
        r"预热直播|",
        r"观演区|陪看|",
        r"福利篇|",
        r"彩蛋|",
        r"特辑|",
        r"先导(?:片)?|",
        r"花絮|番外|未播"
    ))
    .case_insensitive(true)
    .build()
    .unwrap()
});

/// 避免将 `HDR10 Plus`、`Dolby Digital Plus`、`Disney Plus` 等误判为 `Plus` 变体。
static PLUS_FALSE_PREFIX_RE: LazyLock<LinearRegex> = LazyLock::new(|| {
    LinearRegexBuilder::new(concat!(
        r"(?:HDR10|Digital|Disney|Apple[\s._\-]?TV|Paramount|Discovery|AMC|MGM|ESPN|MAX|",
        r"Presents|Peacock|Bet|Starz|Canal|Crunchyroll|YouTube|Google|Prime)$"
    ))
    .case_insensitive(true)
    .unicode(false)
    .build()
    .unwrap()
});

/// 避免将「去头尾广告纯享版 / 去广告纯享版」误判为综艺纯享衍生。
static PURE_FALSE_PREFIX_RE: LazyLock<LinearRegex> =
    LazyLock::new(|| LinearRegex::new(r"(?:广告|头尾|片尾|片头|无广)$").unwrap());

const ZH_CANONICAL_MAP: &[(&str, &str)] = &[
    ("加更", "Plus"),
    ("plus", "Plus"),
    ("抢鲜", "Preview"),
    ("抢先", "Preview"),
    ("超前", "Preview"),
    ("先导", "Preview"),
    ("纯享", "Pure"),
    ("沉浸", "Immersive"),
    ("歌手集结", "Gathering"),
    ("预热直播", "WarmUp"),
    ("观演区", "ViewingRoom"),
    ("陪看", "ViewingRoom"),
    ("福利篇", "Benefit"),
    ("彩蛋", "Bonus"),
    ("特辑", "Special"),
    ("花絮", "Extra"),
    ("番外", "Extra"),
    ("未播", "Extra"),
];

enum CustomRuleRegex {
    Linear(LinearRegex),
    Fancy(FancyRegex),
}

struct CompiledCustomVariantRule {
    regex: CustomRuleRegex,
    label: Option<String>,
}

/// 拆出一条内容变体规则的正则与标签；空行、注释与没有正则的规则为 `None`。
#[must_use]
pub fn split_variant_rule(raw: &str) -> Option<(&str, Option<&str>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let (pattern, label) = match trimmed.split_once(" => ") {
        Some((left, right)) => (left.trim(), Some(right.trim())),
        None => (trimmed, None),
    };
    (!pattern.is_empty()).then_some((pattern, label.filter(|label| !label.is_empty())))
}

fn compile_variant_pattern(pattern: &str) -> fancy_regex::Result<CustomRuleRegex> {
    if let Ok(linear) = LinearRegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
    {
        return Ok(CustomRuleRegex::Linear(linear));
    }
    FancyRegex::new(&format!("(?i){pattern}")).map(CustomRuleRegex::Fancy)
}

/// 试编译一条内容变体规则的正则（[`split_variant_rule`] 拆出的部分），返回错误说明。
#[must_use]
pub fn variant_pattern_error(pattern: &str) -> Option<String> {
    compile_variant_pattern(pattern)
        .err()
        .map(|error| error.to_string())
}

/// 预编译的自定义内容变体规则集，纯只读、线程安全。
#[derive(Default)]
pub struct PreparedVariantRules {
    rules: Vec<CompiledCustomVariantRule>,
}

impl PreparedVariantRules {
    /// 编译用户自定义内容变体规则；空行、注释及非法正则安全忽略。
    #[must_use]
    pub fn new(raw_rules: &[String]) -> Self {
        let mut rules = Vec::new();
        for raw in raw_rules {
            let Some((pattern_text, label)) = split_variant_rule(raw) else {
                continue;
            };
            let Ok(regex) = compile_variant_pattern(pattern_text) else {
                continue;
            };
            rules.push(CompiledCustomVariantRule {
                regex,
                label: label.map(str::to_owned),
            });
        }
        Self { rules }
    }

    /// 按配置顺序执行用户自定义规则，返回首个命中标签。
    fn match_first(&self, text: &str) -> Option<String> {
        for rule in &self.rules {
            match &rule.regex {
                CustomRuleRegex::Linear(re) => {
                    if let Some(cap) = re.captures(text) {
                        if let Some(label) = &rule.label {
                            return Some(label.clone());
                        }
                        let token = cap
                            .get(1)
                            .or_else(|| cap.get(0))
                            .map(|m| m.as_str().trim())
                            .unwrap_or_default();
                        if !token.is_empty() {
                            return Some(token.to_string());
                        }
                    }
                }
                CustomRuleRegex::Fancy(re) => {
                    if let Some(cap) = re.captures(text) {
                        if let Some(label) = &rule.label {
                            return Some(label.clone());
                        }
                        let token = cap
                            .get(1)
                            .or_else(|| cap.get(0))
                            .map(|m| m.as_str().trim())
                            .unwrap_or_default();
                        if !token.is_empty() {
                            return Some(token.to_string());
                        }
                    }
                }
            }
        }
        None
    }
}

/// 将命中的英文衍生词或短语归一化为稳定的规范短标签。
fn canonicalize_en_token(token: &str) -> String {
    let mut compact = String::with_capacity(token.len());
    for ch in token.chars() {
        if !matches!(ch, ' ' | '\t' | '.' | '_' | '-') {
            for lower in ch.to_lowercase() {
                compact.push(lower);
            }
        }
    }
    match compact.as_str() {
        "plus" | "plusversion" | "extraversion" => "Plus".to_string(),
        "preview" | "advancedbonusscene" => "Preview".to_string(),
        "pure" | "pureversion" => "Pure".to_string(),
        "extra" => "Extra".to_string(),
        "immersive" => "Immersive".to_string(),
        "gathering" => "Gathering".to_string(),
        "viewingroom" => "ViewingRoom".to_string(),
        "warmup" => "WarmUp".to_string(),
        "vlog" => "Vlog".to_string(),
        "benefit" => "Benefit".to_string(),
        "bonus" => "Bonus".to_string(),
        "uncut" => "Uncut".to_string(),
        _ => token.trim().to_string(),
    }
}

/// 将命中的中文衍生词映射为与英文变体对齐的规范短标签。
fn canonicalize_zh_token(token: &str) -> String {
    let lowered = token.to_lowercase();
    for (needle, label) in ZH_CANONICAL_MAP {
        if lowered.contains(needle) {
            return (*label).to_string();
        }
    }
    token.trim().to_string()
}

/// 过滤紧跟在流媒体平台名或 `HDR10` 之后的 `Plus` 误匹配。
fn is_false_plus_match(text: &str, match_start: usize, canonical: &str) -> bool {
    if canonical != "Plus" {
        return false;
    }
    let prefix = text[..match_start].trim_end_matches([
        ' ', '.', '_', '-', '[', ']', '(', ')', '【', '】', '（', '）',
    ]);
    !prefix.is_empty() && PLUS_FALSE_PREFIX_RE.is_match(prefix)
}

/// 过滤剧集压制说明中的「去头尾广告纯享版 / 去广告纯享版」误匹配。
fn is_false_pure_match(text: &str, match_start: usize, canonical: &str) -> bool {
    if canonical != "Pure" {
        return false;
    }
    let prefix = text[..match_start].trim_end_matches([
        ' ', '.', '_', '-', '[', ']', '(', ')', '【', '】', '（', '）',
    ]);
    !prefix.is_empty() && PURE_FALSE_PREFIX_RE.is_match(prefix)
}

/// 识别标题或文件名中的独立内容变体标识；正片返回 `None`。
#[must_use]
pub fn match_content_variant(title: &str, custom_rules: &PreparedVariantRules) -> Option<String> {
    if title.is_empty() {
        return None;
    }
    let cleaned: Cow<'_, str> = if title.contains('@') {
        AT_GROUP_RE.replace_all(title, "")
    } else {
        Cow::Borrowed(title)
    };
    let text = cleaned.as_ref();

    if !custom_rules.rules.is_empty()
        && let Some(hit) = custom_rules.match_first(text)
    {
        return Some(hit);
    }

    if EN_VARIANT_HINT_RE.is_match(text) {
        if let Some(se_cap) = SE_ANCHOR_RE.captures(text)
            && let Some(se_token) = se_cap.get(1)
        {
            let tail_start = se_token.end();
            let tail = &text[tail_start..];
            let mut offset = 0;
            while let Some(cap) = POST_SE_EN_VARIANT_RE.captures_at(tail, offset) {
                let Some(tok) = cap.name("token") else {
                    break;
                };
                let canonical = canonicalize_en_token(tok.as_str());
                if !is_false_plus_match(text, tail_start + tok.start(), &canonical) {
                    return Some(canonical);
                }
                offset = tok.end();
            }
        }

        if let Some(cap) = PHRASE_EN_VARIANT_RE.captures(text)
            && let Some(tok) = cap.name("token")
        {
            let canonical = canonicalize_en_token(tok.as_str());
            if !is_false_plus_match(text, tok.start(), &canonical) {
                return Some(canonical);
            }
        }
    }

    if !text.is_ascii() {
        for hit in ZH_VARIANT_RE.find_iter(text) {
            let canonical = canonicalize_zh_token(hit.as_str());
            if !is_false_pure_match(text, hit.start(), &canonical) {
                return Some(canonical);
            }
        }
    }

    None
}

/// 内容变体匹配器包装。
#[derive(Default)]
pub struct ContentVariantMatcher {
    rules: PreparedVariantRules,
}

impl ContentVariantMatcher {
    /// 构造默认（仅内置规则）的内容变体匹配器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 使用用户自定义内容变体规则列表构造匹配器。
    #[must_use]
    pub fn with_rules(raw_rules: &[String]) -> Self {
        Self {
            rules: PreparedVariantRules::new(raw_rules),
        }
    }

    /// 匹配标题内容变体；正片返回 `None`。
    #[must_use]
    pub fn match_title(&self, title: &str) -> Option<String> {
        match_content_variant(title, &self.rules)
    }
}

#[cfg(test)]
mod tests {
    use super::{ContentVariantMatcher, PreparedVariantRules, match_content_variant};

    #[test]
    fn matches_variety_variants_and_avoids_false_positives() {
        let matcher = ContentVariantMatcher::new();
        for (title, expected) in [
            (
                "奔跑吧.加更.Keep.Running.S10E01.Plus.2026.2160p.WEB-DL-ADWeb.mkv",
                "Plus",
            ),
            (
                "奔跑吧.纯享.Keep.Running.S10E01.Pure.2026.2160p.WEB-DL-ADWeb.mkv",
                "Pure",
            ),
            (
                "后会友期抢鲜.I.Miss.You.S01E04Preview.2026.1080p.MGTV.WEB-DL-ADWeb.mkv",
                "Preview",
            ),
            (
                "Call Me By Fire 2026 S06E14 Warm-Up 2160p WEB-DL-ADWeb",
                "WarmUp",
            ),
            ("奔跑吧.S10E01.彩蛋.2026.1080p.WEB-DL.mkv", "Bonus"),
            ("奔跑吧.S10E00.先导片.2026.1080p.WEB-DL.mkv", "Preview"),
        ] {
            assert_eq!(matcher.match_title(title).as_deref(), Some(expected));
        }

        for title in [
            "奔跑吧.Keep.Running.S10E01.2026.2160p.WEB-DL.H265.DDP2.0-ADWeb.mkv",
            "River.of.No.Return.S01E01.2026.2160p.IQ.WEB-DL-Pure@UBWEB.mkv",
            "Lanterns.S01E04.2160p.HBOMax.WEB-DL.HDR10Plus.H.265-CHDWEB.mkv",
            "Andor.S02E01.2160p.Disney.Plus.WEB-DL.H.265-FLUX.mkv",
        ] {
            assert_eq!(matcher.match_title(title), None);
        }
    }

    #[test]
    fn custom_rules_support_mapping_and_ignore_invalid_regex() {
        let custom = PreparedVariantRules::new(&[
            "[unclosed(".to_string(),
            "万事屋 => House".to_string(),
            r"(?<=\.)SpinOff(?=\.)".to_string(),
        ]);
        assert_eq!(
            match_content_variant("开始推理吧.万事屋.The.Truth.S03E03.mkv", &custom).as_deref(),
            Some("House")
        );
        assert_eq!(
            match_content_variant("Show.S01E01.SpinOff.2026.mkv", &custom).as_deref(),
            Some("SpinOff")
        );
    }
}
