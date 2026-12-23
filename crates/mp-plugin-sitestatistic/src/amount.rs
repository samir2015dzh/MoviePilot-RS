//! 流量的文字：换算、舍入与取整都和原插件相同。
//!
//! 字节数在库里是双精度，取整与相减的结果仍用双精度表示，和 Python 先算整数再换算得到的数相同。

use mp_core::pyjson::float_repr;

const GB: f64 = 1024.0 * 1024.0 * 1024.0;
pub const TB: f64 = GB * 1024.0;
const PB: f64 = TB * 1024.0;

/// Python `round(value, digits)`。
fn round(value: f64, digits: usize) -> f64 {
    format!("{value:.digits$}").parse().unwrap_or(value)
}

/// Python 对浮点数的 `sum`（3.12 起带误差补偿）；没有数时为 `None`，显示成整数 0。
pub fn sum(values: impl IntoIterator<Item = f64>) -> Option<f64> {
    let mut values = values.into_iter();
    let (mut total, mut lost) = (values.next()?, 0.0);
    for value in values {
        let next: f64 = total + value;
        lost += if total.abs() >= value.abs() {
            (total - next) + value
        } else {
            (value - next) + total
        };
        total = next;
    }
    Some(total + lost)
}

/// 字节数的文字（原插件 `__format_filesize`），没有数时为空。
pub fn size(bytes: Option<f64>) -> String {
    let Some(bytes) = bytes else {
        return String::new();
    };
    if bytes >= PB {
        return format!("{:.2}PB", round(bytes / PB, 2));
    }
    // 加零去掉负零的符号。
    let bytes = bytes.trunc() + 0.0;
    if bytes < 0.0 {
        return format!("{bytes:.0}B");
    }
    // 单位按上一档的最后一个整数换，所以 1048575 是 1024.0K，不是 1.0M。
    let (unit, name) = match bytes {
        ..1024.0 => return format!("{}B", float_repr(bytes)),
        ..1_048_576.0 => (1024.0, "K"),
        ..GB => (1_048_576.0, "M"),
        ..TB => (GB, "G"),
        _ => (TB, "T"),
    };
    format!("{}{name}", float_repr(round(bytes / unit, 2)))
}

/// 流量的文字（原插件 `__format_traffic`）：近似值带记号；两期读数相同的近似值不能当作没有流量。
pub fn traffic(bytes: Option<f64>, approximate: bool, increment: bool) -> String {
    if approximate && increment && bytes.unwrap_or(0.0) == 0.0 {
        return "≈ 读数未变（实际增量未知）".to_owned();
    }
    format!("{}{}", mark(approximate), size(bytes))
}

/// 近似值前面的记号。
pub fn mark(approximate: bool) -> &'static str {
    if approximate { "≈ " } else { "" }
}

/// 以 GB 计，保留一位小数。
pub fn gigabytes(bytes: f64) -> f64 {
    round(bytes / 1024.0 / 1024.0 / 1024.0, 1)
}

/// 图表标题里的合计，保留两位小数。
pub fn chart_total(values: &[f64]) -> String {
    sum(values.iter().copied()).map_or("0".to_owned(), |total| float_repr(round(total, 2)))
}

/// 整数部分每三位加一个逗号。
fn grouped(number: &str) -> String {
    let (sign, number) = number
        .strip_prefix('-')
        .map_or(("", number), |rest| ("-", rest));
    let whole = number.find('.').unwrap_or(number.len());
    let mut out = String::from(sign);
    for (index, digit) in number.char_indices() {
        if index > 0 && index < whole && (whole - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Python `"{:,}".format(count)`：库里的做种数是浮点数，所以带 `.0`。
pub fn count(count: Option<f64>) -> String {
    count.map_or("0".to_owned(), |count| grouped(&float_repr(count)))
}

/// Python `f"{bonus:,.1f}"`，没有时为 0。
pub fn bonus(bonus: Option<f64>) -> String {
    grouped(&format!("{:.1}", bonus.unwrap_or(0.0) + 0.0))
}

#[cfg(test)]
mod tests;
