//! 文件浏览辅助：子名称校验、自然排序与通配符过滤（Python `app/api/endpoints/storage.py` 的
//! `_is_safe_storage_child_name`、`_list_files` 与 `app/foundation/text.py` 的 `natural_sort_key`）。
//!
//! 文本按 Python `str` 的码位处理（非 UTF-8 字节按 `surrogateescape` 映射为 `U+DC80..U+DCFF`）。

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use mp_fsworker::pystr::PyStr;

use crate::tables::DECIMAL_ZEROS;

/// 单级子名称是否安全：去除首尾空白后非空，不是 `.`/`..`，不含 `/`、`\`、NUL。
#[must_use]
pub fn is_safe_child_name(name: Option<&str>) -> bool {
    let text = PyStr::from_text(name.unwrap_or_default());
    let value = text.strip();
    let dots = |n: usize| value.len() == n && value.iter().all(|cp| *cp == u32::from('.'));
    !value.is_empty()
        && !dots(1)
        && !dots(2)
        && !value
            .iter()
            .any(|cp| [u32::from('/'), u32::from('\\'), 0].contains(cp))
}

/// 十进制数字（Unicode `Nd`）的数值。
#[must_use]
pub fn decimal_value(cp: u32) -> Option<u32> {
    let index = DECIMAL_ZEROS.partition_point(|zero| *zero <= cp);
    let zero = *DECIMAL_ZEROS.get(index.checked_sub(1)?)?;
    let value = cp - zero;
    (value < 10).then_some(value)
}

/// `str.lower()`（完整小写映射；代理码位不变）。
fn lower(code_points: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(code_points.len());
    for cp in code_points {
        match char::from_u32(*cp) {
            Some(c) => out.extend(c.to_lowercase().map(u32::from)),
            None => out.push(*cp),
        }
    }
    out
}

/// 自然排序键的一段。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Text(Vec<u32>),
    /// 去掉前导零的十进制数字值（逐位）。
    Number(Vec<u32>),
}

impl Ord for Part {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            (Self::Number(a), Self::Number(b)) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
            // 键总以文本开头且文本与数字交替出现，同一位置类型总相同。
            (Self::Text(_), Self::Number(_)) => Ordering::Less,
            (Self::Number(_), Self::Text(_)) => Ordering::Greater,
        }
    }
}

impl PartialOrd for Part {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// 自然排序键：`re.split(r"(\d+)", value)`，数字段按数值、其余按小写文本比较。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct NaturalKey(Vec<Part>);

impl NaturalKey {
    /// 由文件名（可能含非 UTF-8 字节）构造。
    #[must_use]
    pub fn new(name: &OsStr) -> Self {
        Self::from_code_points(&PyStr::from_fs_bytes(name.as_bytes()).0)
    }

    /// 由码位构造。
    #[must_use]
    pub fn from_code_points(code_points: &[u32]) -> Self {
        let mut parts = Vec::new();
        let mut text = Vec::new();
        let mut index = 0;
        while index < code_points.len() {
            let cp = code_points[index];
            if decimal_value(cp).is_none() {
                text.push(cp);
                index += 1;
                continue;
            }
            parts.push(Part::Text(lower(&std::mem::take(&mut text))));
            let mut digits: Vec<u32> = Vec::new();
            while let Some(value) = code_points.get(index).and_then(|cp| decimal_value(*cp)) {
                if !(digits.is_empty() && value == 0) {
                    digits.push(value);
                }
                index += 1;
            }
            parts.push(Part::Number(digits));
        }
        parts.push(Part::Text(lower(&text)));
        Self(parts)
    }
}

/// 简单小写映射（Python `re` 忽略大小写比较使用的单码位映射）。
fn simple_lower(cp: u32) -> u32 {
    char::from_u32(cp).map_or(cp, |c| {
        let mut lowered = c.to_lowercase();
        match (lowered.next(), lowered.next()) {
            (Some(single), None) => u32::from(single),
            (Some(first), Some(_)) if c == '\u{130}' => u32::from(first),
            _ => cp,
        }
    })
}

fn simple_upper(cp: u32) -> u32 {
    char::from_u32(cp).map_or(cp, |c| {
        let mut upper = c.to_uppercase();
        match (upper.next(), upper.next()) {
            (Some(single), None) => u32::from(single),
            _ => cp,
        }
    })
}

/// 字符集合中的一项。
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClassItem {
    Char(u32),
    Range(u32, u32),
}

/// 通配符的一段。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Star,
    Any,
    Literal(u32),
    Class { negate: bool, items: Vec<ClassItem> },
    Never,
}

/// 按 Python `fnmatch.translate` + `re.IGNORECASE` 语义匹配文件名的通配符。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glob {
    tokens: Vec<Token>,
    case_sensitive: bool,
}

const DASH: u32 = '-' as u32;
const BANG: u32 = '!' as u32;
const BACKSLASH: u32 = '\\' as u32;

/// 解析 `fnmatch` 生成的 Python 字符集合内容（`\X` 为字面量，两项间的 `-` 为区间）。
fn parse_class(stuff: &[u32]) -> Token {
    let (negate, body) = match stuff.first() {
        Some(&BANG) => (true, &stuff[1..]),
        _ => (false, stuff),
    };
    // 先把转义解开为（码位, 是否转义）。
    let mut atoms = Vec::new();
    let mut index = 0;
    while index < body.len() {
        if body[index] == BACKSLASH && index + 1 < body.len() {
            atoms.push((body[index + 1], true));
            index += 2;
        } else {
            atoms.push((body[index], false));
            index += 1;
        }
    }
    let mut items = Vec::new();
    let mut index = 0;
    while index < atoms.len() {
        let (lo, _) = atoms[index];
        let is_range = atoms
            .get(index + 1)
            .is_some_and(|(cp, escaped)| *cp == DASH && !escaped)
            && index + 2 < atoms.len();
        if is_range {
            items.push(ClassItem::Range(lo, atoms[index + 2].0));
            index += 3;
        } else {
            items.push(ClassItem::Char(lo));
            index += 1;
        }
    }
    Token::Class { negate, items }
}

/// 按 Python `fnmatch._translate` 的规则切出 `[...]` 的集合内容；`None` 表示 `[` 为字面量。
fn bracket(pat: &[u32], start: usize) -> Option<(Token, usize)> {
    let n = pat.len();
    let mut i = start;
    let mut j = i;
    if j < n && pat[j] == BANG {
        j += 1;
    }
    if j < n && pat[j] == u32::from(']') {
        j += 1;
    }
    while j < n && pat[j] != u32::from(']') {
        j += 1;
    }
    if j >= n {
        return None;
    }
    let escape = |chunk: &[u32], dash: bool| {
        let mut out = Vec::new();
        for cp in chunk {
            if *cp == BACKSLASH || (dash && *cp == DASH) {
                out.push(BACKSLASH);
            }
            out.push(*cp);
        }
        out
    };
    let stuff: Vec<u32> = if pat[i..j].contains(&DASH) {
        let mut chunks: Vec<Vec<u32>> = Vec::new();
        let mut k = if pat[i] == BANG { i + 2 } else { i + 1 };
        while let Some(found) = (k < j)
            .then(|| pat[k..j].iter().position(|cp| *cp == DASH))
            .flatten()
        {
            let found = k + found;
            chunks.push(pat[i..found].to_vec());
            i = found + 1;
            k = found + 3;
        }
        let chunk = pat[i..j].to_vec();
        if chunk.is_empty() {
            if let Some(last) = chunks.last_mut() {
                last.push(DASH);
            }
        } else {
            chunks.push(chunk);
        }
        for k in (1..chunks.len()).rev() {
            let (prev_last, next_first) =
                (chunks[k - 1].last().copied(), chunks[k].first().copied());
            if let (Some(a), Some(b)) = (prev_last, next_first)
                && a > b
            {
                let tail = chunks[k][1..].to_vec();
                chunks[k - 1].pop();
                chunks[k - 1].extend(tail);
                chunks.remove(k);
            }
        }
        let mut joined = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            if index > 0 {
                joined.push(DASH);
            }
            joined.extend(escape(chunk, true));
        }
        joined
    } else {
        escape(&pat[i..j], false)
    };
    let token = if stuff.is_empty() {
        Token::Never
    } else if stuff == [BANG] {
        Token::Any
    } else {
        parse_class(&stuff)
    };
    Some((token, j + 1))
}

impl Glob {
    /// 编译忽略大小写的通配符（`*`、`?`、`[...]`、`[!...]`）。
    #[must_use]
    pub fn new(pattern: &str) -> Self {
        Self::with_case(pattern, false)
    }

    /// 编译通配符，指定是否区分大小写。
    #[must_use]
    pub fn with_case(pattern: &str, case_sensitive: bool) -> Self {
        let pat = PyStr::from_text(pattern).0;
        let mut tokens = Vec::new();
        let mut i = 0;
        while i < pat.len() {
            let c = pat[i];
            i += 1;
            if c == u32::from('*') {
                if tokens.last() != Some(&Token::Star) {
                    tokens.push(Token::Star);
                }
                while i < pat.len() && pat[i] == u32::from('*') {
                    i += 1;
                }
            } else if c == u32::from('?') {
                tokens.push(Token::Any);
            } else if c == u32::from('[') {
                if let Some((token, next)) = bracket(&pat, i) {
                    tokens.push(token);
                    i = next;
                } else {
                    tokens.push(Token::Literal(c));
                }
            } else {
                tokens.push(Token::Literal(c));
            }
        }
        Self {
            tokens,
            case_sensitive,
        }
    }

    fn matches_one(&self, token: &Token, cp: u32) -> bool {
        match token {
            Token::Star | Token::Any => true,
            Token::Never => false,
            Token::Literal(lit) if self.case_sensitive => *lit == cp,
            Token::Class { negate, items } if self.case_sensitive => {
                let hit = items.iter().any(|item| match item {
                    ClassItem::Char(c) => *c == cp,
                    ClassItem::Range(lo, hi) => (lo..=hi).contains(&&cp),
                });
                hit != *negate
            }
            Token::Literal(lit) => simple_lower(*lit) == simple_lower(cp),
            Token::Class { negate, items } => {
                let lowered = simple_lower(cp);
                let upper = simple_upper(lowered);
                let hit = items.iter().any(|item| match item {
                    ClassItem::Char(c) => simple_lower(*c) == lowered,
                    ClassItem::Range(lo, hi) => {
                        (lo..=hi).contains(&&lowered) || (lo..=hi).contains(&&upper)
                    }
                });
                hit != *negate
            }
        }
    }

    /// 完整匹配码位序列。
    #[must_use]
    pub fn matches_code_points(&self, text: &[u32]) -> bool {
        let tokens = &self.tokens;
        let (mut t, mut s) = (0usize, 0usize);
        let mut backtrack: Option<(usize, usize)> = None;
        while s < text.len() {
            if t < tokens.len() && tokens[t] == Token::Star {
                backtrack = Some((t, s));
                t += 1;
                continue;
            }
            if t < tokens.len() && self.matches_one(&tokens[t], text[s]) {
                t += 1;
                s += 1;
                continue;
            }
            match backtrack {
                Some((star, start)) => {
                    t = star + 1;
                    s = start + 1;
                    backtrack = Some((star, start + 1));
                }
                None => return false,
            }
        }
        tokens[t..].iter().all(|token| *token == Token::Star)
    }

    /// 匹配文件名（非 UTF-8 字节按 `surrogateescape` 码位参与）。
    #[must_use]
    pub fn matches(&self, name: &OsStr) -> bool {
        self.matches_code_points(&PyStr::from_fs_bytes(name.as_bytes()).0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_values() {
        assert_eq!(decimal_value(u32::from('7')), Some(7));
        assert_eq!(decimal_value(0xFF11), Some(1));
        assert_eq!(decimal_value(u32::from('a')), None);
        assert_eq!(decimal_value(0), None);
    }

    #[test]
    fn glob_basics() {
        let glob = Glob::new("*.MKV");
        assert!(glob.matches(OsStr::new("a.mkv")));
        assert!(!glob.matches(OsStr::new("a.mkv.txt")));
        assert!(Glob::new("a*b*c").matches(OsStr::new("aXbYbZc")));
        assert!(!Glob::new("[z-a]*").matches(OsStr::new("a")));
    }

    #[test]
    fn glob_case_sensitivity() {
        for (pattern, name, exact) in [
            ("*Movie*", "a movie.mkv", false),
            ("*Movie*", "a Movie.mkv", true),
            ("[A-C]*", "beta", false),
            ("[A-C]*", "Beta", true),
            ("[!b]*", "Beta", true),
        ] {
            let matches = |glob: Glob| glob.matches(OsStr::new(name));
            assert_eq!(matches(Glob::with_case(pattern, true)), exact, "{pattern}");
            assert_eq!(matches(Glob::new(pattern)), pattern != "[!b]*", "{pattern}");
        }
    }
}
