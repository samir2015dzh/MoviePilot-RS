//! 历史版本比较规则（Python `app/foundation/version.py` 的 `compare_version`）。

/// 版本标签的排序值（`stable` > `rc` > `beta` > `alpha` > 其他文本）。
fn label(part: &str) -> i128 {
    match part {
        "stable" => -1,
        "rc" => -2,
        "beta" => -3,
        "alpha" => -4,
        _ => -5,
    }
}

/// `version.strip().lstrip("vV")` 后按 `.`、`-` 切分，数字段转整数，其余按标签排序值。
fn normalize(version: &str) -> Vec<i128> {
    version
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['.', '-'])
        .map(|part| {
            if !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) {
                part.parse::<i128>().unwrap_or(i128::MAX)
            } else {
                label(part)
            }
        })
        .collect()
}

/// 按 MoviePilot 历史规则比较版本号；参数不全或比较模式无效时返回 `None`（Python 吞掉异常返回 `None`）。
///
/// `comparison` 取 `ge`、`gt`、`le`、`lt`、`eq` 或 `==`、`>=`、`>`、`<=`、`<`；缺失的数字段按零补齐。
#[must_use]
pub fn compare_version(source: &str, comparison: &str, target: &str) -> Option<bool> {
    if source.is_empty() || target.is_empty() || comparison.is_empty() {
        return None;
    }
    let mut left = normalize(source);
    let mut right = normalize(target);
    let length = left.len().max(right.len());
    left.resize(length, 0);
    right.resize(length, 0);
    let ordering = left.cmp(&right);
    Some(match comparison {
        "eq" | "==" => ordering.is_eq(),
        "ge" | ">=" => ordering.is_ge(),
        "gt" | ">" => ordering.is_gt(),
        "le" | "<=" => ordering.is_le(),
        "lt" | "<" => ordering.is_lt(),
        _ => return None,
    })
}

/// `compare_version(source, ">", target) is True`。
#[must_use]
pub fn newer(source: &str, target: &str) -> bool {
    compare_version(source, ">", target) == Some(true)
}

/// `compare_version(source, ">=", target) is True`。
#[must_use]
pub fn at_least(source: &str, target: &str) -> bool {
    compare_version(source, ">=", target) == Some(true)
}
