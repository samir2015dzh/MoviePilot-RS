//! Python 字符串语义的小工具：`str.isdigit`/`isalnum`/`strip(chars)`、`int()` 与 `unicodedata.name`。
//!
//! 字符属性按 Unicode 通用类别（`unicode-properties`）判定；Python 3.14 的 `unicodedata` 为 Unicode 16.0，
//! 新版 Unicode 才分配的字符可能与 Python 不同（属有意差异，见 crate 文档）。

use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

/// `isdigit` 为真但不属于 `Nd`（十进制数字）的字符区间（上标、带圈数字等；Python 3.14 / Unicode 16.0 导出）。
const DIGIT_EXTRA: &[(u32, u32)] = &[
    (0x00B2, 0x00B3),
    (0x00B9, 0x00B9),
    (0x1369, 0x1371),
    (0x19DA, 0x19DA),
    (0x2070, 0x2070),
    (0x2074, 0x2079),
    (0x2080, 0x2089),
    (0x2460, 0x2468),
    (0x2474, 0x247C),
    (0x2488, 0x2490),
    (0x24EA, 0x24EA),
    (0x24F5, 0x24FD),
    (0x24FF, 0x24FF),
    (0x2776, 0x277E),
    (0x2780, 0x2788),
    (0x278A, 0x2792),
    (0x10A40, 0x10A43),
    (0x10E60, 0x10E68),
    (0x11052, 0x1105A),
    (0x1F100, 0x1F10A),
];

/// `unicodedata.name` 中含 `LATIN` 的字符区间（Python 3.14 / Unicode 16.0 导出）。
const LATIN_NAMED: &[(u32, u32)] = &[
    (0x0041, 0x005A),
    (0x0061, 0x007A),
    (0x00C0, 0x00D6),
    (0x00D8, 0x00F6),
    (0x00F8, 0x02AF),
    (0x0363, 0x036F),
    (0x1ABF, 0x1AC0),
    (0x1ACC, 0x1ACE),
    (0x1D00, 0x1D25),
    (0x1D62, 0x1D65),
    (0x1D6B, 0x1D77),
    (0x1D79, 0x1D9A),
    (0x1DCA, 0x1DCA),
    (0x1DD3, 0x1DF4),
    (0x1E00, 0x1EFF),
    (0x2071, 0x2071),
    (0x207F, 0x207F),
    (0x2090, 0x209C),
    (0x2184, 0x2184),
    (0x249C, 0x24E9),
    (0x271D, 0x271F),
    (0x2C2E, 0x2C2E),
    (0x2C5E, 0x2C5E),
    (0x2C60, 0x2C7C),
    (0x2C7E, 0x2C7F),
    (0xA722, 0xA76F),
    (0xA771, 0xA787),
    (0xA78B, 0xA7CD),
    (0xA7D0, 0xA7D1),
    (0xA7D3, 0xA7D3),
    (0xA7D5, 0xA7DC),
    (0xA7F5, 0xA7F7),
    (0xA7FA, 0xA7FF),
    (0xAB30, 0xAB5A),
    (0xAB60, 0xAB64),
    (0xAB66, 0xAB68),
    (0xFB00, 0xFB06),
    (0xFF21, 0xFF3A),
    (0xFF41, 0xFF5A),
    (0x1CCD6, 0x1CCEF),
    (0x1DF00, 0x1DF1E),
    (0x1DF25, 0x1DF2A),
    (0x1F110, 0x1F12C),
    (0x1F130, 0x1F149),
    (0x1F150, 0x1F169),
    (0x1F170, 0x1F18A),
    (0x1F1A5, 0x1F1A5),
    (0x1F520, 0x1F521),
    (0x1F524, 0x1F524),
    (0x1F546, 0x1F547),
    (0xE0041, 0xE005A),
    (0xE0061, 0xE007A),
];

/// 已分配但 `unicodedata.name` 没有名称的字符区间（西夏文字等）。
const UNNAMED_ASSIGNED: &[(u32, u32)] = &[(0x17000, 0x187F7), (0x18D00, 0x18D08)];

fn in_ranges(ranges: &[(u32, u32)], c: char) -> bool {
    let cp = u32::from(c);
    ranges
        .binary_search_by(|(start, end)| {
            if cp < *start {
                std::cmp::Ordering::Greater
            } else if cp > *end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// 字符的十进制数值（`Nd`，即 Python `int()` 接受的数字）。
#[must_use]
pub fn decimal_value(c: char) -> Option<u32> {
    mp_storage::browse::decimal_value(u32::from(c))
}

/// `char.isdigit()`。
#[must_use]
pub fn char_isdigit(c: char) -> bool {
    decimal_value(c).is_some() || in_ranges(DIGIT_EXTRA, c)
}

/// `str.isdigit()`：非空且全部为数字字符。
#[must_use]
pub fn isdigit(text: &str) -> bool {
    !text.is_empty() && text.chars().all(char_isdigit)
}

/// `char.isalnum()`：字母（`L*`）或数字（`Nd`/`Nl`/`No`）。
#[must_use]
pub fn char_isalnum(c: char) -> bool {
    use GeneralCategory as G;
    matches!(
        c.general_category(),
        G::UppercaseLetter
            | G::LowercaseLetter
            | G::TitlecaseLetter
            | G::ModifierLetter
            | G::OtherLetter
            | G::DecimalNumber
            | G::LetterNumber
            | G::OtherNumber
    )
}

/// `str.isalnum()`。
#[must_use]
pub fn isalnum(text: &str) -> bool {
    !text.is_empty() && text.chars().all(char_isalnum)
}

/// `'LATIN' in unicodedata.name(c)`；字符没有名称（控制字符、代理、私用区、未分配等）时为 `None`
/// （Python 抛出 `ValueError`）。
#[must_use]
pub fn is_latin_named(c: char) -> Option<bool> {
    use GeneralCategory as G;
    if matches!(
        c.general_category(),
        G::Control | G::Surrogate | G::PrivateUse | G::Unassigned
    ) || in_ranges(UNNAMED_ASSIGNED, c)
    {
        return None;
    }
    Some(in_ranges(LATIN_NAMED, c))
}

/// `int(text)`（失败为 `None`）。
#[must_use]
pub fn int(text: &str) -> Option<i64> {
    mp_transfer_flow::format::py_int(text)
}

/// Python 任意精度整数（只用于比较大小；`int()` 不会溢出，超出 `i64` 的数字串也要正确比较）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BigInt {
    negative: bool,
    /// 去掉前导零后的十进制数字（零为空）。
    digits: Vec<u8>,
}

impl BigInt {
    /// 由 `i64` 构造。
    #[must_use]
    pub fn from_i64(value: i64) -> Self {
        let digits = if value == 0 {
            Vec::new()
        } else {
            value
                .unsigned_abs()
                .to_string()
                .bytes()
                .map(|b| b - b'0')
                .collect()
        };
        Self {
            negative: value < 0,
            digits,
        }
    }
}

impl Ord for BigInt {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let magnitude = |a: &Self, b: &Self| {
            a.digits
                .len()
                .cmp(&b.digits.len())
                .then_with(|| a.digits.cmp(&b.digits))
        };
        match (self.negative, other.negative) {
            (false, true) => std::cmp::Ordering::Greater,
            (true, false) => std::cmp::Ordering::Less,
            (false, false) => magnitude(self, other),
            (true, true) => magnitude(other, self),
        }
    }
}

impl PartialOrd for BigInt {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// `int(text)` 的任意精度版本（失败为 `None`）：去首尾空白，可带符号，数字间可有单个下划线，
/// 接受 Unicode 十进制数字。
#[must_use]
pub fn big_int(text: &str) -> Option<BigInt> {
    let text = strip(text);
    let (negative, digits) = match text.chars().next()? {
        '+' => (false, &text[1..]),
        '-' => (true, &text[1..]),
        _ => (false, text),
    };
    let chars: Vec<char> = digits.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let mut values = Vec::with_capacity(chars.len());
    for (index, c) in chars.iter().enumerate() {
        if let Some(digit) = decimal_value(*c) {
            values.push(u8::try_from(digit).ok()?);
        } else if *c == '_'
            && index > 0
            && index + 1 < chars.len()
            && decimal_value(chars[index - 1]).is_some()
            && decimal_value(chars[index + 1]).is_some()
        {
        } else {
            return None;
        }
    }
    let first = values.iter().position(|d| *d != 0).unwrap_or(values.len());
    let digits = values.split_off(first);
    Some(BigInt {
        negative: negative && !digits.is_empty(),
        digits,
    })
}

/// `str.strip(chars)`。
#[must_use]
pub fn strip_chars<'a>(text: &'a str, chars: &str) -> &'a str {
    text.trim_matches(|c| chars.contains(c))
}

/// `str.strip()`（Python 空白）。
#[must_use]
pub fn strip(text: &str) -> &str {
    text.trim_matches(mp_media::text::is_py_space)
}

/// 字符下标区间（左闭右开）对应的子串。
#[must_use]
pub fn char_slice(chars: &[char], start: usize, end: usize) -> String {
    let end = end.min(chars.len());
    if start >= end {
        return String::new();
    }
    chars[start..end].iter().collect()
}

/// 字节偏移换算为字符下标。
#[must_use]
pub fn char_index(text: &str, byte: usize) -> usize {
    text[..byte].chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn big_int_compares_like_python() {
        let big = big_int("99999999999999999999").unwrap();
        assert!(big > BigInt::from_i64(1899));
        assert_eq!(big_int(" 0_1 ").unwrap(), BigInt::from_i64(1));
        assert_eq!(big_int("-0").unwrap(), BigInt::from_i64(0));
        assert!(big_int("-12").unwrap() < BigInt::from_i64(-3));
        assert!(big_int("1__2").is_none());
        assert!(big_int("\u{00B2}").is_none());
        assert_eq!(big_int("\u{0661}\u{0662}").unwrap(), BigInt::from_i64(12));
    }

    #[test]
    fn digits_follow_python() {
        assert!(isdigit("0123"));
        assert!(isdigit("²"));
        assert!(isdigit("①"));
        assert!(!isdigit("½"));
        assert!(!isdigit(""));
        assert!(isdigit("１２"));
        assert_eq!(int("１２"), Some(12));
        assert_eq!(int("²"), None);
    }

    #[test]
    fn latin_names_follow_unicodedata() {
        assert_eq!(is_latin_named('a'), Some(true));
        assert_eq!(is_latin_named('Ａ'), Some(true));
        assert_eq!(is_latin_named('1'), Some(false));
        assert_eq!(is_latin_named('中'), Some(false));
        assert_eq!(is_latin_named('\u{1}'), None);
        assert_eq!(is_latin_named('\u{17000}'), None);
    }

    #[test]
    fn alnum_by_category() {
        assert!(isalnum("mkv"));
        assert!(isalnum("ＭＫＶ"));
        assert!(!isalnum("mk-v"));
        assert!(isalnum("一二"));
    }
}
