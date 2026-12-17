//! 剧集定位模板（Python `app/application/formatting.py` 的 `FormatParser` 与 `app/schemas/transfer.py` 的
//! `EpisodeFormat`）。
//!
//! 模板语法：`{ep}` 等占位符编译为命名分组（集数关键字为非贪婪 `.+?`，其余为 `.*?`），`{{`/`}}` 为字面花括号，
//! 其余文本按字面匹配，整体锚定首尾。`details` 限定集数（`X`、`X,Y` 或 `X-Y`），`offset` 为集数偏移表达式。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use mp_meta::{MetaInfo, calculate_episode_offset};
use regex::Regex;
use serde_json::{Map, Value};

/// 已编译模板缓存：`(模板, 定位键)` → 正则。
type TemplateCache = HashMap<(String, Option<String>), Regex>;

/// `split_episode` 的结果：`(起始集, 结束集, 分段)`。
pub type EpisodeSplit = (Option<i64>, Option<i64>, Option<String>);

/// 模板或集数参数无效（Python 抛出的 `ValueError`）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct FormatError(pub String);

/// 剧集自定义识别格式（`EpisodeFormat`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EpisodeFormat {
    /// 格式定义。
    pub format: Option<String>,
    /// 限定集数或范围。
    pub detail: Option<String>,
    /// 分段标识。
    pub part: Option<String>,
    /// 集号偏移量。
    pub offset: Option<String>,
}

impl EpisodeFormat {
    /// 从请求 JSON 读取（非字符串字段按缺省处理）。
    #[must_use]
    pub fn from_json(value: &Map<String, Value>) -> Self {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        Self {
            format: text("format"),
            detail: text("detail"),
            part: text("part"),
            offset: text("offset"),
        }
    }

    /// 是否带有集数定位模板（`bool(epformat and epformat.format)`）。
    #[must_use]
    pub fn has_template(&self) -> bool {
        self.format.as_deref().is_some_and(|f| !f.is_empty())
    }
}

/// 集数限定（`_start_ep`/`_end_ep`）：连字符原文或整数区间。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Details {
    /// `X-Y`：保留原文，使用时再拆分。
    Range(String),
    /// `X` 或 `X,Y`。
    Numbers(i64, i64),
}

/// 剧集定位模板解析器（`FormatParser`）。
#[derive(Debug, Clone)]
pub struct FormatParser {
    format: String,
    details: Option<Details>,
    part: Option<String>,
    offset: String,
    key: String,
    pattern: Option<Regex>,
}

/// Python `int(text)`：去首尾空白，可带符号，数字间可有单个下划线，接受 Unicode 十进制数字。
#[must_use]
pub fn py_int(text: &str) -> Option<i64> {
    let text = text.trim_matches(mp_media::text::is_py_space);
    let (negative, digits) = match text.chars().next()? {
        '+' => (false, &text[1..]),
        '-' => (true, &text[1..]),
        _ => (false, text),
    };
    let chars: Vec<char> = digits.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let mut value: i64 = 0;
    for (index, c) in chars.iter().enumerate() {
        if let Some(digit) = mp_storage::browse::decimal_value(u32::from(*c)) {
            value = value.checked_mul(10)?.checked_add(i64::from(digit))?;
        } else if *c == '_'
            && index > 0
            && index + 1 < chars.len()
            && mp_storage::browse::decimal_value(u32::from(chars[index - 1])).is_some()
            && mp_storage::browse::decimal_value(u32::from(chars[index + 1])).is_some()
        {
        } else {
            return None;
        }
    }
    Some(if negative { -value } else { value })
}

fn int_or_error(text: &str) -> Result<i64, FormatError> {
    py_int(text).ok_or_else(|| {
        FormatError(format!(
            "invalid literal for int() with base 10: {}",
            mp_config::str_repr(text)
        ))
    })
}

/// 编译后的模板缓存（`lru_cache(maxsize=256)` 的近似：只缓存成功结果）。
///
/// `key` 为集数关键字（其分组为非贪婪 `.+?`，其余为 `.*?`）；`None` 对应 Python `_match_template` 的默认调用。
///
/// # Errors
///
/// 模板占位符无效或正则无法编译时返回 [`FormatError`]。
pub fn compile_cached(template: &str, key: Option<&str>) -> Result<Regex, FormatError> {
    static CACHE: OnceLock<Mutex<TemplateCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let cache_key = (template.to_owned(), key.map(str::to_owned));
    if let Some(found) = cache.lock().ok().and_then(|c| c.get(&cache_key).cloned()) {
        return Ok(found);
    }
    let compiled = compile_template(template, key)?;
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 256 {
            guard.clear();
        }
        guard.insert(cache_key, compiled.clone());
    }
    Ok(compiled)
}

fn valid_group_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// `_compile_template_pattern`。
fn compile_template(template: &str, key: Option<&str>) -> Result<Regex, FormatError> {
    let mut parts = String::from("^");
    let chars: Vec<char> = template.chars().collect();
    let mut cursor = 0;
    while cursor < chars.len() {
        if chars[cursor] == '{' && chars.get(cursor + 1) == Some(&'{') {
            parts.push_str(r"\{");
            cursor += 2;
            continue;
        }
        if chars[cursor] == '}' && chars.get(cursor + 1) == Some(&'}') {
            parts.push_str(r"\}");
            cursor += 2;
            continue;
        }
        if chars[cursor] == '{' {
            let Some(offset) = chars[cursor + 1..].iter().position(|c| *c == '}') else {
                return Err(FormatError(format!("模板存在未闭合占位符：{template}")));
            };
            let end = cursor + 1 + offset;
            let name: String = chars[cursor + 1..end].iter().collect();
            if !valid_group_name(&name) {
                return Err(FormatError(format!("模板占位符名称无效：{template}")));
            }
            let quantifier = if Some(name.as_str()) == key {
                ".+?"
            } else {
                ".*?"
            };
            {
                use std::fmt::Write as _;
                let _ = write!(parts, "(?P<{name}>{quantifier})");
            }
            cursor = end + 1;
            continue;
        }
        if chars[cursor] == '}' {
            return Err(FormatError(format!("模板存在未转义的右花括号：{template}")));
        }
        let mut literal_end = cursor;
        while literal_end < chars.len() && !matches!(chars[literal_end], '{' | '}') {
            literal_end += 1;
        }
        let literal: String = chars[cursor..literal_end].iter().collect();
        parts.push_str(&regex::escape(&literal));
        cursor = literal_end;
    }
    // Python `$` 也匹配末尾换行之前的位置。
    parts.push_str(r"\n?\z");
    Regex::new(&parts).map_err(|error| FormatError(error.to_string()))
}

fn single_episode_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^([Ee][Pp]?)?(\d{1,4})(-([Ee][Pp]?)?(\d{1,4}))?\n?\z").expect("集数正则")
    })
}

fn split_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\.|\s+|\(|\)|\[|]|-|\+|【|】|/|～|;|&|\||#|_|「|」|~").expect("分隔正则")
    })
}

fn episode_piece_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^[a-zA-Z]*\d{1,4}").expect("集数片段正则"))
}

fn letters_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)[a-zA-Z]*").expect("字母正则"))
}

fn details_range_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{1,4}-\d{1,4}").expect("区间正则"))
}

impl FormatParser {
    /// 编译模板并解析集数范围、分段和偏移规则（集数关键字为 `ep`）。
    ///
    /// # Errors
    ///
    /// 模板占位符无效、`details` 不是整数时返回 [`FormatError`]。
    pub fn new(
        eformat: &str,
        details: Option<&str>,
        part: Option<&str>,
        offset: Option<&str>,
    ) -> Result<Self, FormatError> {
        let offset = match offset.filter(|o| !o.is_empty()) {
            None => "EP".to_owned(),
            Some(o) if o.contains("EP") => o.to_owned(),
            Some(o) if o.starts_with('-') || o.starts_with('+') => format!("EP{o}"),
            Some(o) => format!("EP+{o}"),
        };
        let key = "ep".to_owned();
        let pattern = if eformat.is_empty() {
            None
        } else {
            Some(compile_cached(eformat, Some(&key))?)
        };
        let details = match details.filter(|d| !d.is_empty()) {
            None => None,
            Some(d) if details_range_re().is_match(d) => Some(Details::Range(d.to_owned())),
            Some(d) => {
                let pieces: Vec<&str> = d.split(',').collect();
                if pieces.len() > 1 {
                    let start = int_or_error(pieces[0])?;
                    let end = int_or_error(pieces[1])?;
                    Some(Details::Numbers(
                        start,
                        if start > end { start } else { end },
                    ))
                } else {
                    let value = int_or_error(pieces[0])?;
                    Some(Details::Numbers(value, value))
                }
            }
        };
        Ok(Self {
            format: eformat.to_owned(),
            details,
            part: part.filter(|p| !p.is_empty()).map(str::to_owned),
            offset,
            key,
            pattern,
        })
    }

    /// 由请求的 `EpisodeFormat` 构造。
    ///
    /// # Errors
    ///
    /// 同 [`Self::new`]。
    pub fn from_episode_format(epformat: &EpisodeFormat) -> Result<Self, FormatError> {
        Self::new(
            epformat.format.as_deref().unwrap_or_default(),
            epformat.detail.as_deref(),
            epformat.part.as_deref(),
            epformat.offset.as_deref(),
        )
    }

    /// 原始定位模板。
    #[must_use]
    pub fn format(&self) -> &str {
        &self.format
    }

    /// 集数偏移表达式。
    #[must_use]
    pub fn offset(&self) -> &str {
        &self.offset
    }

    fn range_bounds(range: &str) -> Result<(i64, i64), FormatError> {
        let pieces: Vec<&str> = range.split('-').collect();
        if pieces.len() != 2 {
            return Err(FormatError(format!(
                "too many values to unpack (expected 2, got {})",
                pieces.len()
            )));
        }
        Ok((int_or_error(pieces[0])?, int_or_error(pieces[1])?))
    }

    /// 文件名是否满足模板及集数范围约束（未设置模板时为真）。
    ///
    /// # Errors
    ///
    /// 连字符集数限定无法拆成两个整数时返回 [`FormatError`]。
    pub fn matches(&self, file: &str) -> Result<bool, FormatError> {
        if self.format.is_empty() {
            return Ok(true);
        }
        let (start, _) = self.handle_single(file);
        let Some(start) = start else {
            return Ok(false);
        };
        match &self.details {
            None => Ok(true),
            Some(Details::Range(range)) => {
                let (low, high) = Self::range_bounds(range)?;
                Ok(low <= start && start <= high)
            }
            Some(Details::Numbers(low, high)) => Ok(*low <= start && start <= *high),
        }
    }

    fn offset_of(&self, episode: i64) -> Option<i64> {
        calculate_episode_offset(&self.offset, episode)
    }

    /// 按指定集数、定位模板或已有元数据计算偏移后的起止集号与分段。
    ///
    /// # Errors
    ///
    /// 连字符集数限定无法拆成两个整数时返回 [`FormatError`]。
    pub fn split_episode(
        &self,
        file_name: &str,
        meta: &MetaInfo,
    ) -> Result<EpisodeSplit, FormatError> {
        match &self.details {
            Some(Details::Range(range)) => {
                let (start, end) = Self::range_bounds(range)?;
                if start == end {
                    return Ok((self.offset_of(start), None, self.part.clone()));
                }
                return Ok((
                    self.offset_of(start),
                    self.offset_of(end),
                    self.part.clone(),
                ));
            }
            Some(Details::Numbers(start, end)) if start == end => {
                return Ok((self.offset_of(*start), None, self.part.clone()));
            }
            Some(Details::Numbers(start, end)) if self.format.is_empty() => {
                return Ok((
                    self.offset_of(*start),
                    self.offset_of(*end),
                    self.part.clone(),
                ));
            }
            _ => {}
        }
        if self.format.is_empty() {
            return Ok((
                meta.begin_episode.and_then(|e| self.offset_of(e)),
                meta.end_episode.and_then(|e| self.offset_of(e)),
                self.part.clone(),
            ));
        }
        let (start, end) = self.handle_single(file_name);
        Ok((
            start.and_then(|e| self.offset_of(e)),
            end.and_then(|e| self.offset_of(e)),
            self.part.clone(),
        ))
    }

    /// `__handle_single`：从模板的集数分组取单集或起止集数。
    fn handle_single(&self, file: &str) -> (Option<i64>, Option<i64>) {
        let Some(pattern) = &self.pattern else {
            return (None, None);
        };
        let Some(captures) = pattern.captures(file) else {
            return (None, None);
        };
        let Some(episodes) = captures.name(&self.key).map(|m| m.as_str()) else {
            return (None, None);
        };
        if !single_episode_re().is_match(episodes) {
            return (None, None);
        }
        let pieces: Vec<&str> = split_re()
            .split(episodes)
            .filter(|piece| episode_piece_re().is_match(piece))
            .collect();
        let number = |piece: &str| py_int(&letters_re().replace_all(piece, ""));
        match pieces.as_slice() {
            [] => (None, None),
            [single] => (number(single), None),
            [first, second, ..] => (number(first), number(second)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_extracts_episode() {
        let parser = FormatParser::new("Show.{ep}.{a}", None, None, Some("2")).unwrap();
        assert!(parser.matches("Show.E05.mkv").unwrap());
        assert!(!parser.matches("Other.E05.mkv").unwrap());
        let meta = MetaInfo::default();
        assert_eq!(
            parser.split_episode("Show.E05.mkv", &meta).unwrap(),
            (Some(7), None, None)
        );
    }

    #[test]
    fn invalid_template_reports() {
        assert!(FormatParser::new("{1bad}", None, None, None).is_err());
        assert!(FormatParser::new("x}", None, None, None).is_err());
        assert!(FormatParser::new("{ep", None, None, None).is_err());
    }

    #[test]
    fn py_int_accepts_unicode_digits() {
        assert_eq!(py_int(" ١٢ "), Some(12));
        assert_eq!(py_int("1_0"), Some(10));
        assert_eq!(py_int("1__0"), None);
    }
}
