//! 中文数字与阿拉伯整数互转，覆盖季集识别与自定义识别词偏移需求。
//!
//! 移植并扩展自上游 `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later）`src/metainfo/parser.rs`，
//! 补充 `cn2an("smart")` 与 `an2cn("low")` 在百位、千位、万位与负数上的兼容处理。

/// 判断字符是否属于基本 CJK 统一表意文字区间（`\u{4E00}`–`\u{9FFF}`）。
#[must_use]
pub fn is_chinese_char(ch: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&ch)
}

/// 将阿拉伯数字或中文数字字符串解析为整数（等价 Python `cn2an.cn2an(value, "smart")` 的常用子集）。
///
/// 支持：
/// - 纯阿拉伯整数（如 `"03"`、`"12"`、`"108"`）；
/// - 常见中文小写与简写数字（如 `"一"`、`"十"`、`"十三"`、`"二十"`、`"二十三"`、`"一百零五"`、`"两百三十四"`、`"一千零一"`）；
/// - 中文与阿拉伯混合 smart 写法（如 `"1百2十3"`、`"一2"`）。
#[must_use]
pub fn cn_number_to_i64(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(num) = trimmed.parse::<i64>() {
        return Some(num);
    }

    let mut total = 0i64;
    let mut section = 0i64;
    let mut current = 0i64;
    let mut has_digit = false;
    let mut saw_unit = false;
    let mut plain_digits = Vec::new();

    for ch in trimmed.chars() {
        let digit = match ch {
            '0'..='9' => Some(i64::from(ch as u32 - '0' as u32)),
            '零' | '〇' => Some(0),
            '一' | '壹' => Some(1),
            '二' | '两' | '兩' | '贰' | '貳' => Some(2),
            '三' | '叁' => Some(3),
            '四' | '肆' => Some(4),
            '五' | '伍' => Some(5),
            '六' | '陆' | '陸' => Some(6),
            '七' | '柒' => Some(7),
            '八' | '捌' => Some(8),
            '九' | '玖' => Some(9),
            '十' | '拾' => {
                saw_unit = true;
                let factor = if has_digit { current } else { 1 };
                section = section.checked_add(factor.checked_mul(10)?)?;
                current = 0;
                has_digit = false;
                None
            }
            '百' | '佰' => {
                saw_unit = true;
                let factor = if has_digit { current } else { 1 };
                section = section.checked_add(factor.checked_mul(100)?)?;
                current = 0;
                has_digit = false;
                None
            }
            '千' | '仟' => {
                saw_unit = true;
                let factor = if has_digit { current } else { 1 };
                section = section.checked_add(factor.checked_mul(1_000)?)?;
                current = 0;
                has_digit = false;
                None
            }
            '万' | '萬' => {
                saw_unit = true;
                let sec = section.checked_add(current)?;
                let factor = if sec == 0 && !has_digit { 1 } else { sec };
                total = total.checked_add(factor.checked_mul(10_000)?)?;
                section = 0;
                current = 0;
                has_digit = false;
                None
            }
            _ => return None,
        };
        if let Some(d) = digit {
            plain_digits.push(d);
            if has_digit {
                current = current.checked_mul(10)?.checked_add(d)?;
            } else {
                current = d;
                has_digit = true;
            }
        }
    }

    if !saw_unit {
        // 无单位的多位纯中文数字（如 "二零二四" / "一二"）按逐位拼接计算。
        let mut combined = 0i64;
        for d in plain_digits {
            combined = combined.checked_mul(10)?.checked_add(d)?;
        }
        return Some(combined);
    }

    total.checked_add(section)?.checked_add(current)
}

/// 将整数转换为中文小写数字字符串（对齐 `cn2an.an2cn(value, "low")` 常用范围）。
///
/// 覆盖 0–9999 及负整数；超出范围时回退为十进制字符串。
#[must_use]
pub fn i64_to_cn_number(value: i64) -> String {
    const DIGITS: [&str; 10] = ["零", "一", "二", "三", "四", "五", "六", "七", "八", "九"];

    if value < 0 {
        let Some(abs) = value.checked_abs() else {
            return value.to_string();
        };
        return format!("负{}", i64_to_cn_number(abs));
    }
    if value < 10 {
        return DIGITS[usize::try_from(value).unwrap_or(0)].to_string();
    }
    if value == 10 {
        return "十".to_string();
    }
    if value < 20 {
        let ones = usize::try_from(value % 10).unwrap_or(0);
        return format!("十{}", DIGITS[ones]);
    }
    if value < 100 {
        let tens = usize::try_from(value / 10).unwrap_or(0);
        let ones = usize::try_from(value % 10).unwrap_or(0);
        return if ones == 0 {
            format!("{}十", DIGITS[tens])
        } else {
            format!("{}十{}", DIGITS[tens], DIGITS[ones])
        };
    }
    if value < 10_000 {
        return format_under_10000(value, &DIGITS);
    }
    value.to_string()
}

/// 格式化 `100..=9999` 范围内的中文小写数字。
fn format_under_10000(value: i64, digits: &[&str; 10]) -> String {
    const UNITS: [&str; 4] = ["", "十", "百", "千"];
    let mut parts = [0usize; 4];
    let mut n = value;
    for slot in &mut parts {
        *slot = usize::try_from(n % 10).unwrap_or(0);
        n /= 10;
    }
    let mut out = String::new();
    let mut need_zero = false;
    for pos in (0..4).rev() {
        let d = parts[pos];
        if d == 0 {
            if !out.is_empty() {
                need_zero = true;
            }
            continue;
        }
        if need_zero {
            out.push_str(digits[0]);
            need_zero = false;
        }
        out.push_str(digits[d]);
        out.push_str(UNITS[pos]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{cn_number_to_i64, i64_to_cn_number, is_chinese_char};

    #[test]
    fn converts_chinese_numbers_to_i64() {
        assert_eq!(cn_number_to_i64("03"), Some(3));
        assert_eq!(cn_number_to_i64("零"), Some(0));
        assert_eq!(cn_number_to_i64("一"), Some(1));
        assert_eq!(cn_number_to_i64("十"), Some(10));
        assert_eq!(cn_number_to_i64("十三"), Some(13));
        assert_eq!(cn_number_to_i64("二十"), Some(20));
        assert_eq!(cn_number_to_i64("二十五"), Some(25));
        assert_eq!(cn_number_to_i64("一百零五"), Some(105));
        assert_eq!(cn_number_to_i64("两百三十四"), Some(234));
        assert_eq!(cn_number_to_i64("一千零一"), Some(1001));
        assert_eq!(cn_number_to_i64("一万零二"), Some(10002));
        assert_eq!(cn_number_to_i64("abc"), None);
    }

    #[test]
    fn converts_i64_to_chinese_numbers() {
        assert_eq!(i64_to_cn_number(0), "零");
        assert_eq!(i64_to_cn_number(5), "五");
        assert_eq!(i64_to_cn_number(10), "十");
        assert_eq!(i64_to_cn_number(14), "十四");
        assert_eq!(i64_to_cn_number(20), "二十");
        assert_eq!(i64_to_cn_number(42), "四十二");
        assert_eq!(i64_to_cn_number(100), "一百");
        assert_eq!(i64_to_cn_number(105), "一百零五");
        assert_eq!(i64_to_cn_number(110), "一百一十");
        assert_eq!(i64_to_cn_number(-3), "负三");
    }

    #[test]
    fn detects_chinese_chars() {
        assert!(is_chinese_char('第'));
        assert!(!is_chinese_char('A'));
        assert!(!is_chinese_char('0'));
    }
}
