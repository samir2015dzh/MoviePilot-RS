//! 解析器共用的文本与数值规则（Python `app/foundation/{size,text}.py`）。

use mp_lxml::Node;

use super::session::{ParseError, Step};

/// 编译一次的正则。
macro_rules! re {
    ($pattern:expr) => {{
        static REGEX: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new($pattern).expect("正则合法"));
        &*REGEX
    }};
}
pub(crate) use re;

/// Python `str.strip()`。
pub(crate) fn strip(value: &str) -> &str {
    mp_config::py_strip(value)
}

/// `" ".join(value.split())`。
pub(crate) fn squeeze(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 去掉 `NNpx` 与 `#NNN` 两类干扰（`_prepare_html_text`）。
pub(crate) fn prepare(html: &str) -> String {
    let html = re!(r"\d+px").replace_all(html, "");
    re!(r"#\d+").replace_all(&html, "").into_owned()
}

/// Python `float(text)`：允许数字之间的下划线。
pub(crate) fn float(value: &str) -> Option<f64> {
    let value = strip(value);
    let plain = value.replace('_', "");
    if plain.len() != value.len() && !re!(r"^[^_]+(?:_[^_]+)*$").is_match(value) {
        return None;
    }
    plain.parse().ok()
}

/// Python `float(text)`，无法解析时报错。
pub(crate) fn need_float(value: &str) -> Step<f64> {
    float(value).ok_or_else(ParseError::structure)
}

/// 浮点数转整数，超出范围时取边界。
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn to_int(value: f64) -> i64 {
    value as i64
}

/// `parse_int`：可带千位分隔符，无法解析时为 0。
pub(crate) fn parse_int(value: &str) -> i64 {
    strip(value).replace(',', "").trim().parse().unwrap_or(0)
}

/// `parse_float`：可带千位分隔符，无法解析时为 0。
pub(crate) fn parse_float(value: &str) -> f64 {
    float(&strip(value).replace(',', "")).unwrap_or(0.0)
}

/// 对任意 JSON 值取 `parse_size`：假值为 0，其余先转文本。
pub(crate) fn json_size(value: Option<&serde_json::Value>) -> i64 {
    value
        .filter(|v| crate::value::truthy(Some(v)))
        .map_or(0, |v| parse_size(&crate::value::py_str(v)))
}

/// `parse_size`：二进制单位的容量文本转字节，无法解析时为 0。
pub(crate) fn parse_size(value: &str) -> i64 {
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse().unwrap_or(i64::MAX);
    }
    let normalized = value.replace([',', ' '], "").to_uppercase();
    let number = normalized.replace(['K', 'M', 'G', 'T', 'P', 'I', 'B'], "");
    let Some(size) = float(&number).filter(|size| size.is_finite()) else {
        return 0;
    };
    let has = |units: [&str; 2]| units.iter().any(|unit| normalized.contains(unit));
    let power = if has(["PB", "PIB"]) {
        5
    } else if has(["TB", "TIB"]) {
        4
    } else if has(["GB", "GIB"]) {
        3
    } else if has(["MB", "MIB"]) {
        2
    } else {
        i32::from(has(["KB", "KIB"]))
    };
    to_int((size * 1024_f64.powi(power)).round_ties_even())
}

/// 按列取出的体积与做种人数逐行配对；任一列为空时没有数据，人数列比体积列短时为结构错误。
pub(crate) fn pair_rows(sizes: &[Node<'_>], seeders: &[Node<'_>]) -> Step<Vec<[i64; 2]>> {
    if seeders.is_empty() {
        return Ok(Vec::new());
    }
    sizes
        .iter()
        .enumerate()
        .map(|(i, size)| {
            let seeders = seeders.get(i).ok_or_else(ParseError::structure)?;
            Ok([
                parse_int(&seeders.string()),
                parse_size(strip(&size.string())),
            ])
        })
        .collect()
}

/// 网页文字中的上传量。
pub(crate) fn upload_pattern() -> &'static regex::Regex {
    re!(r#"(?i)[^总]上[传傳]量?[:：_<>/a-zA-Z\-="'\s#;]+([\d,.\s]+[KMGTPI]*B)"#)
}

/// 网页文字中的下载量。
pub(crate) fn download_pattern() -> &'static regex::Regex {
    re!(r#"(?i)[^总子影力]下[载載]量?[:：_<>/a-zA-Z\-="'\s#;]+([\d,.\s]+[KMGTPI]*B)"#)
}

/// 网页文字中的分享率。
pub(crate) fn ratio_pattern() -> &'static regex::Regex {
    re!(r#"分享率[:：_<>/a-zA-Z\-="'\s#;]+([\d,.\s]+)"#)
}

/// Python `round(value, digits)`。
pub(crate) fn round(value: f64, digits: usize) -> f64 {
    format!("{value:.digits$}").parse().unwrap_or(value)
}

/// 四舍五入到三位小数（`Decimal.quantize(0.001, ROUND_HALF_UP)`，按十进制文本计算）；整数与非有限值原样返回。
pub(crate) fn round_half_up(value: f64) -> f64 {
    let text = value.to_string();
    let Some((whole, fraction)) = text.split_once('.').filter(|(_, f)| f.len() > 3) else {
        return value;
    };
    let digits = format!("{}{}", whole.trim_start_matches('-'), &fraction[..3]);
    let Ok(digits) = digits.parse::<u128>() else {
        return value;
    };
    let rounded = digits + u128::from(fraction.as_bytes()[3] >= b'5');
    let sign = if value < 0.0 { "-" } else { "" };
    format!("{sign}{}.{:03}", rounded / 1000, rounded % 1000)
        .parse()
        .unwrap_or(value)
}

/// 分享率：下载量为 0 时为 0。
#[allow(clippy::cast_precision_loss)]
pub(crate) fn share_ratio(upload: i64, download: i64) -> f64 {
    if download <= 0 {
        0.0
    } else {
        round(upload as f64 / download as f64, 3)
    }
}

/// 第一个捕获组去掉首尾空白后的文本；没有匹配或为空时为 `None`。
pub(crate) fn capture(regex: &regex::Regex, text: &str) -> Option<String> {
    regex
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| strip(m.as_str()).to_owned())
        .filter(|s| !s.is_empty())
}

/// 首个匹配节点去掉首尾空白的字符串值。
pub(crate) fn first_text(node: Node<'_>, xpath: &str) -> Step<Option<String>> {
    Ok(node
        .select(xpath)?
        .first()
        .map(|n| strip(&n.string()).to_owned()))
}

/// 首个匹配节点的字符串值（不去空白）；没有时按结构错误处理（Python 直接取 `[0]`）。
pub(crate) fn need_text(node: Node<'_>, xpath: &str) -> Step<String> {
    nth_text(node, xpath, 0)
}

/// 第 `index` 个匹配节点的字符串值；没有时按结构错误处理。
pub(crate) fn nth_text(node: Node<'_>, xpath: &str, index: usize) -> Step<String> {
    node.select(xpath)?
        .get(index)
        .map(|n| n.string())
        .ok_or_else(ParseError::structure)
}

/// `text.split(separator)[1]`。
pub(crate) fn after(text: &str, separator: char) -> Step<&str> {
    text.split(separator)
        .nth(1)
        .ok_or_else(ParseError::structure)
}

/// `contains(concat(" ", normalize-space(@class), " "), " name ")` 的表达式。
pub(crate) fn has_class(name: &str) -> String {
    format!(r#"contains(concat(" ", normalize-space(@class), " "), " {name} ")"#)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_follows_python() {
        for (text, want) in [
            ("", 0),
            ("1024", 1024),
            ("1,024 M", 1024 * 1024 * 1024 / 1024),
            ("1.5 GB", 1_610_612_736),
            ("2GiB", 2_147_483_648),
            ("x", 0),
            ("1.2.3 GB", 0),
            ("1_0 KB", 10240),
        ] {
            let want = if text == "1,024 M" { 1024 } else { want };
            assert_eq!(parse_size(text), want, "{text}");
        }
        assert_eq!(parse_int(" 1,234 "), 1234);
        assert_eq!(parse_int("1.5"), 0);
        assert!((parse_float("1,234.5") - 1234.5).abs() < f64::EPSILON);
        assert!((round(2.675, 2) - 2.67).abs() < f64::EPSILON);
    }
}
