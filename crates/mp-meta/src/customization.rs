//! 自定义占位符匹配器（对齐 Python `app/domain/meta/customization.py`）。

use std::collections::BTreeMap;

use crate::regex::Regex;

/// 将字符串或切片形式的自定义占位符配置规范化为非空正则列表。
///
/// 字符串配置兼容换行符、`|` 与 `;` 分隔的历史格式。
#[must_use]
pub fn normalize_customization_str(raw: &str) -> Vec<String> {
    raw.replace(['\n', '|'], ";")
        .trim_matches(';')
        .split(';')
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

/// 过滤自定义占位符列表中的空项。
#[must_use]
pub fn normalize_customization(items: &[String]) -> Vec<String> {
    items
        .iter()
        .filter(|item| !item.is_empty())
        .cloned()
        .collect()
}

/// 将自定义占位符列表编译为合并捕获正则。
///
/// 任一项写错都会让整组失效，这里返回 `None`；错误说明见 [`try_compile_customization_regex`]。
#[must_use]
pub fn compile_customization_regex(patterns: &[String]) -> Option<Regex> {
    try_compile_customization_regex(patterns)?.ok()
}

/// 同 [`compile_customization_regex`]，保留编译错误；没有任何规则时为 `None`。
#[must_use]
pub fn try_compile_customization_regex(patterns: &[String]) -> Option<fancy_regex::Result<Regex>> {
    let normalized = normalize_customization(patterns);
    if normalized.is_empty() {
        return None;
    }
    let combined = normalized
        .iter()
        .map(|item| format!("({item})"))
        .collect::<Vec<_>>()
        .join("|");
    Some(Regex::new(&combined))
}

/// 使用已编译正则匹配标题中的自定义占位符，按配置顺序去重并用指定分隔符拼接。
#[must_use]
pub fn match_customization_with_regex(
    title: &str,
    regex: Option<&Regex>,
    separator: &str,
) -> Option<String> {
    if title.is_empty() {
        return None;
    }
    let regex = regex?;
    // Python 实现按“每个命中文本首次出现的配置分组下标”升序输出，并按文本值去重。
    let mut unique: Vec<(String, usize)> = Vec::new();
    for cap in regex.captures_iter(title) {
        for index in 1..cap.len() {
            if let Some(item) = cap.get(index) {
                let text = item.as_str();
                if !text.is_empty() && !unique.iter().any(|(existing, _)| existing == text) {
                    unique.push((text.to_string(), index));
                }
            }
        }
    }
    if unique.is_empty() {
        return None;
    }
    // 使用 BTreeMap 聚合同一分组的多个不同命中（稳定保留各自出现顺序）并按分组下标排序。
    let mut grouped: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for (text, index) in unique {
        grouped.entry(index).or_default().push(text);
    }
    let ordered: Vec<String> = grouped.into_values().flatten().collect();
    Some(ordered.join(separator))
}

/// 自定义占位符匹配器。
#[derive(Clone, Debug)]
pub struct CustomizationMatcher {
    regex: Option<Regex>,
    separator: String,
}

impl CustomizationMatcher {
    /// 根据规则列表与可选分隔符（默认 `@`）构造匹配器。
    #[must_use]
    pub fn new(patterns: &[String], separator: Option<&str>) -> Self {
        let sep = separator
            .filter(|value| !value.is_empty())
            .unwrap_or("@")
            .to_string();
        Self {
            regex: compile_customization_regex(patterns),
            separator: sep,
        }
    }

    /// 匹配标题中的自定义占位符；未命中返回空字符串。
    #[must_use]
    pub fn match_title(&self, title: Option<&str>) -> String {
        let Some(title) = title.filter(|value| !value.is_empty()) else {
            return String::new();
        };
        match_customization_with_regex(title, self.regex.as_ref(), &self.separator)
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::{CustomizationMatcher, normalize_customization_str};

    #[test]
    fn orders_matches_by_config_position_and_deduplicates() {
        let patterns = normalize_customization_str("特效;中字|高码\n");
        let matcher = CustomizationMatcher::new(&patterns, None);
        assert_eq!(
            matcher.match_title(Some("某片 高码 中字 特效 高码")),
            "特效@中字@高码"
        );
        let custom_sep = CustomizationMatcher::new(&patterns, Some("_"));
        assert_eq!(custom_sep.match_title(Some("某片 中字 特效")), "特效_中字");
    }
}
