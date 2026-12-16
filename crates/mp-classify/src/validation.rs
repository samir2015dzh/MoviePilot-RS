//! 分类策略领域校验（Python `app/domain/classification/validation.py`）。
//!
//! 问题顺序与文字逐条对齐：字段目录、分类、规则（目标、条件树）、兜底、字段别名，最后是重叠规则警告。

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use crate::model::{
    Category, Condition, FieldDefinition, Issue, Node, Policy, Rule, ValidationResult,
};
use crate::pyval::{casefold, dumps_sorted, is_int, is_number, is_scalar, py_cmp, py_in, py_strip};
use crate::schema::MEDIA_TYPES;
use crate::vocabulary::{
    MAX_CATEGORY_DEPTH, MAX_CATEGORY_PATH_LENGTH, MAX_CATEGORY_SEGMENT_LENGTH, MAX_CONDITION_DEPTH,
    MAX_CONDITIONS_PER_RULE, MAX_RULES, MAX_TOTAL_CONDITIONS, VOCABULARY,
};

static STABLE_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,127}$").expect("正则合法"));
static SOURCE_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9._-]{0,63}$").expect("正则合法"));

/// 规范的数据源标识（`^[a-z][a-z0-9._-]{0,63}$`）。
#[must_use]
pub fn is_source_id(value: &str) -> bool {
    SOURCE_ID.is_match(value)
}

const ILLEGAL_PATH_CHARACTERS: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

/// 一条分类路径违规。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathViolation {
    /// 说明。
    pub message: String,
    /// 违规的路径段下标。
    pub segment_index: Option<usize>,
}

fn is_reserved(basename: &str) -> bool {
    matches!(basename, "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            basename
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.len() == 1 && matches!(rest.as_bytes()[0], b'1'..=b'9'))
        })
}

fn segment_is_illegal(segment: &str) -> bool {
    if segment == "." || segment == ".." || segment != py_strip(segment) {
        return true;
    }
    if segment.ends_with('.') || segment.ends_with(' ') {
        return true;
    }
    if segment.contains(ILLEGAL_PATH_CHARACTERS) || segment.chars().any(|c| (c as u32) < 32) {
        return true;
    }
    let basename = segment.split('.').next().unwrap_or_default().to_uppercase();
    is_reserved(&basename)
}

/// `_category_path_violations`。
#[must_use]
pub fn category_path_violations(segments: &[String]) -> Vec<PathViolation> {
    if segments.is_empty() {
        return vec![PathViolation {
            message: "分类目录路径不能为空".into(),
            segment_index: None,
        }];
    }
    let mut violations = Vec::new();
    if segments.len() > MAX_CATEGORY_DEPTH {
        violations.push(PathViolation {
            message: format!("分类目录最多允许 {MAX_CATEGORY_DEPTH} 级"),
            segment_index: None,
        });
    }
    for (index, segment) in segments.iter().enumerate() {
        if segment.is_empty() || py_strip(segment).is_empty() {
            violations.push(PathViolation {
                message: "目录路径段不能为空".into(),
                segment_index: Some(index),
            });
            continue;
        }
        if segment.chars().count() > MAX_CATEGORY_SEGMENT_LENGTH {
            violations.push(PathViolation {
                message: format!("目录路径段最多允许 {MAX_CATEGORY_SEGMENT_LENGTH} 个字符"),
                segment_index: Some(index),
            });
        }
        if segment_is_illegal(segment) {
            violations.push(PathViolation {
                message: format!("目录路径段 {segment} 包含目录穿越或平台非法文件名"),
                segment_index: Some(index),
            });
        }
    }
    if segments.join("/").chars().count() > MAX_CATEGORY_PATH_LENGTH {
        violations.push(PathViolation {
            message: format!("分类目录总长度最多允许 {MAX_CATEGORY_PATH_LENGTH} 个字符"),
            segment_index: None,
        });
    }
    violations
}

fn normalize_segment(segment: &str) -> String {
    casefold(&segment.nfc().collect::<String>())
}

struct Collector {
    issues: Vec<Issue>,
}

impl Collector {
    fn error(&mut self, code: &str, message: impl Into<String>, path: Vec<Value>) {
        self.issues.push(Issue::new("error", code, message, path));
    }

    fn warning(&mut self, code: &str, message: impl Into<String>, path: Vec<Value>) {
        self.issues.push(Issue::new("warning", code, message, path));
    }
}

fn with(path: &[Value], parts: &[Value]) -> Vec<Value> {
    path.iter().chain(parts).cloned().collect()
}

macro_rules! p {
    ($($part:expr),* $(,)?) => { [$(Value::from($part)),*] };
}

/// `ClassificationPolicyValidator.validate`。
#[must_use]
pub fn validate(policy: &Policy, extra_fields: &[FieldDefinition]) -> ValidationResult {
    let mut collector = Collector { issues: Vec::new() };
    let definitions: Vec<FieldDefinition> = VOCABULARY
        .standard_fields
        .iter()
        .chain(extra_fields)
        .cloned()
        .collect();
    validate_fields(&definitions, &mut collector);
    let mut fields: HashMap<&str, &FieldDefinition> = HashMap::new();
    for definition in &definitions {
        fields.insert(definition.id.as_str(), definition);
    }
    let categories = validate_categories(policy, &mut collector);
    validate_rules(policy, &categories, &fields, &mut collector);
    validate_fallbacks(policy, &categories, &mut collector);
    validate_aliases(policy, &fields, &mut collector);
    warn_overlapping_rules(policy, &mut collector);
    ValidationResult::from_issues(collector.issues)
}

fn validate_fields(definitions: &[FieldDefinition], collector: &mut Collector) {
    let mut seen: HashSet<&str> = HashSet::new();
    for (index, definition) in definitions.iter().enumerate() {
        let path = p!["extra_fields", index];
        let id = definition.id.as_str();
        if seen.contains(id) {
            collector.error(
                "duplicate_field_id",
                format!("字段 ID {id} 重复或覆盖了标准字段"),
                with(&path, &p!["id"]),
            );
        }
        seen.insert(id);
        match VOCABULARY.value_type_operators.get(&definition.value_type) {
            None => collector.error(
                "unsupported_value_type",
                format!("字段 {id} 使用了不支持的值类型 {}", definition.value_type),
                with(&path, &p!["value_type"]),
            ),
            Some(allowed) => {
                let unsupported: Vec<&str> = definition
                    .operators
                    .iter()
                    .filter(|op| !allowed.contains(op))
                    .map(String::as_str)
                    .collect();
                if !unsupported.is_empty() {
                    collector.error(
                        "unsupported_field_operator",
                        format!("字段 {id} 声明了不兼容操作符：{}", unsupported.join(", ")),
                        with(&path, &p!["operators"]),
                    );
                }
            }
        }
        validate_media_types(
            &definition.media_types,
            with(&path, &p!["media_types"]),
            collector,
        );
        if !id.starts_with("extensions.") {
            if !VOCABULARY.is_standard(id) {
                collector.error(
                    "invalid_extension_field_id",
                    format!("非标准字段 {id} 必须位于 extensions 命名空间"),
                    with(&path, &p!["id"]),
                );
            }
            continue;
        }
        let sources = definition.extension_sources();
        if sources.len() != 1 {
            collector.error(
                "invalid_extension_source",
                format!("扩展字段 {id} 必须声明且只能声明一个 extension 来源"),
                with(&path, &p!["source_support"]),
            );
            continue;
        }
        let source = sources[0];
        let prefix = format!("extensions.{source}.");
        if !SOURCE_ID.is_match(source) || !id.starts_with(&prefix) {
            collector.error(
                "extension_namespace_mismatch",
                format!("扩展字段 {id} 必须位于 {prefix} 命名空间"),
                with(&path, &p!["id"]),
            );
        }
        let suffix = id.get(prefix.len()..).unwrap_or_default();
        if suffix.is_empty()
            || suffix
                .split('.')
                .any(|segment| !SOURCE_ID.is_match(segment))
        {
            collector.error(
                "invalid_extension_field_id",
                format!("扩展字段 {id} 的来源内字段路径无效"),
                with(&path, &p!["id"]),
            );
        }
    }
}

fn validate_categories<'a>(
    policy: &'a Policy,
    collector: &mut Collector,
) -> HashMap<&'a str, &'a Category> {
    let mut categories: HashMap<&str, &Category> = HashMap::new();
    let mut paths: HashMap<(String, Vec<String>), String> = HashMap::new();
    for (index, category) in policy.categories.iter().enumerate() {
        let path = p!["categories", index];
        let id = category.id.as_str();
        if categories.contains_key(id) {
            collector.error(
                "duplicate_category_id",
                format!("分类 ID {id} 重复"),
                with(&path, &p!["id"]),
            );
        } else {
            categories.insert(id, category);
        }
        if !STABLE_ID.is_match(id) {
            collector.error(
                "invalid_category_id",
                format!("分类 ID {id} 只能包含小写字母、数字、点、下划线和连字符"),
                with(&path, &p!["id"]),
            );
        }
        if py_strip(&category.name).is_empty() {
            collector.error(
                "empty_category_name",
                "分类名称不能为空",
                with(&path, &p!["name"]),
            );
        }
        for violation in category_path_violations(&category.path) {
            let mut issue_path = with(&path, &p!["path"]);
            if let Some(segment) = violation.segment_index {
                issue_path.push(Value::from(segment));
            }
            collector.error("invalid_category_path", violation.message, issue_path);
        }
        let normalized: Vec<String> = category.path.iter().map(|s| normalize_segment(s)).collect();
        let key = (category.media_type.clone(), normalized.clone());
        match paths.get(&key) {
            Some(existing) if !normalized.is_empty() && !existing.is_empty() => collector.error(
                "duplicate_category_path",
                format!("分类 {id} 与 {existing} 在同一媒体类型下使用了相同路径"),
                with(&path, &p!["path"]),
            ),
            _ if !normalized.is_empty() => {
                paths.insert(key, id.to_owned());
            }
            _ => {}
        }
    }
    categories
}

fn validate_rules(
    policy: &Policy,
    categories: &HashMap<&str, &Category>,
    fields: &HashMap<&str, &FieldDefinition>,
    collector: &mut Collector,
) {
    if policy.rules.len() > MAX_RULES {
        collector.error(
            "max_rules_exceeded",
            format!("策略最多允许 {MAX_RULES} 条规则"),
            p!["rules"].to_vec(),
        );
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut total = 0;
    for (index, rule) in policy.rules.iter().enumerate() {
        let path = p!["rules", index];
        let id = rule.id.as_str();
        if seen.contains(id) {
            collector.error(
                "duplicate_rule_id",
                format!("规则 ID {id} 重复"),
                with(&path, &p!["id"]),
            );
        }
        seen.insert(id);
        if !STABLE_ID.is_match(id) {
            collector.error(
                "invalid_rule_id",
                format!("规则 ID {id} 只能包含小写字母、数字、点、下划线和连字符"),
                with(&path, &p!["id"]),
            );
        }
        if py_strip(&rule.name).is_empty() {
            collector.error(
                "empty_rule_name",
                "规则名称不能为空",
                with(&path, &p!["name"]),
            );
        }
        validate_media_types(
            &rule.media_types,
            with(&path, &p!["media_types"]),
            collector,
        );
        for (source_index, source) in rule.sources.iter().enumerate() {
            if !SOURCE_ID.is_match(source) {
                collector.error(
                    "invalid_rule_source",
                    format!("规则来源 {source} 不是合法数据源标识"),
                    with(&path, &p!["sources", source_index]),
                );
            }
        }
        validate_target(rule, categories, &path, collector);
        let count = validate_node(
            &rule.when,
            rule,
            fields,
            &with(&path, &p!["when"]),
            1,
            collector,
        );
        total += count;
        if count == 0 {
            collector.error(
                "empty_rule_condition",
                "普通规则必须至少包含一个叶子条件；兜底分类请使用 fallbacks",
                with(&path, &p!["when"]),
            );
        }
        if count > MAX_CONDITIONS_PER_RULE {
            collector.error(
                "max_conditions_exceeded",
                format!("每条规则最多允许 {MAX_CONDITIONS_PER_RULE} 个叶子条件"),
                with(&path, &p!["when"]),
            );
        }
    }
    if total > MAX_TOTAL_CONDITIONS {
        collector.error(
            "too_many_policy_conditions",
            format!("策略最多允许 {MAX_TOTAL_CONDITIONS} 个叶子条件"),
            p!["rules"].to_vec(),
        );
    }
}

fn validate_target(
    rule: &Rule,
    categories: &HashMap<&str, &Category>,
    base: &[Value],
    collector: &mut Collector,
) {
    let target_path = with(base, &p!["target", "category_id"]);
    let category_id = rule.target.category_id.as_deref().unwrap_or_default();
    if rule.kind == "label" {
        if !category_id.is_empty() {
            collector.error(
                "label_rule_category_target",
                "标签规则不能指定目标分类",
                target_path,
            );
        }
        if rule.target.labels.is_empty() {
            collector.error(
                "empty_label_target",
                "标签规则至少需要输出一个标签",
                with(base, &p!["target", "labels"]),
            );
        }
        return;
    }
    if category_id.is_empty() {
        collector.error(
            "missing_category_target",
            "分类规则必须指定目标分类 ID",
            target_path,
        );
        return;
    }
    let Some(category) = categories.get(category_id) else {
        collector.error(
            "target_category_not_found",
            format!("规则引用了不存在的分类 {category_id}"),
            target_path,
        );
        return;
    };
    if !category.enabled {
        collector.error(
            "disabled_category_target",
            format!("规则引用的分类 {category_id} 已禁用"),
            target_path.clone(),
        );
    }
    if rule.media_types.iter().any(|t| *t != category.media_type) {
        collector.error(
            "target_media_type_mismatch",
            format!("规则媒体类型与目标分类 {category_id} 的媒体类型不一致"),
            target_path,
        );
    }
}

fn validate_node(
    node: &Node,
    rule: &Rule,
    fields: &HashMap<&str, &FieldDefinition>,
    path: &[Value],
    depth: usize,
    collector: &mut Collector,
) -> usize {
    let group = match node {
        Node::Condition(condition) => {
            validate_condition(condition, rule, fields, path, collector);
            return 1;
        }
        Node::Group(group) => group,
    };
    if depth > MAX_CONDITION_DEPTH {
        collector.error(
            "max_depth_exceeded",
            format!("条件组最多允许 {MAX_CONDITION_DEPTH} 层"),
            path.to_vec(),
        );
    }
    let (name, children) = group.children();
    let mut count = 0;
    for (index, child) in children.into_iter().enumerate() {
        let child_path = if name == "not" {
            with(path, &p!["not"])
        } else {
            with(path, &p![name, index])
        };
        count += validate_node(child, rule, fields, &child_path, depth + 1, collector);
    }
    count
}

fn validate_condition(
    condition: &Condition,
    rule: &Rule,
    fields: &HashMap<&str, &FieldDefinition>,
    path: &[Value],
    collector: &mut Collector,
) {
    let field = condition.field.as_str();
    let Some(definition) = fields.get(field) else {
        collector.error(
            "unknown_field",
            format!("条件引用了未登记字段 {field}"),
            with(path, &p!["field"]),
        );
        return;
    };
    if !definition.operators.contains(&condition.operator) {
        collector.error(
            "unsupported_operator",
            format!("字段 {field} 不支持操作符 {}", condition.operator),
            with(path, &p!["operator"]),
        );
    }
    let unsupported: Vec<&str> = rule
        .media_types
        .iter()
        .filter(|t| !definition.media_types.contains(t))
        .map(String::as_str)
        .collect();
    if !unsupported.is_empty() {
        collector.error(
            "field_media_type_mismatch",
            format!("字段 {field} 不适用于媒体类型：{}", unsupported.join(", ")),
            with(path, &p!["field"]),
        );
    }
    validate_condition_value(condition, definition, path, collector);
    validate_extension_scope(field, rule, definition, path, collector);
    let scoped: Vec<&str> = if rule.sources.is_empty() {
        definition
            .source_support
            .keys()
            .map(String::as_str)
            .collect()
    } else {
        rule.sources.iter().map(String::as_str).collect()
    };
    let partial: Vec<&str> = scoped
        .iter()
        .copied()
        .filter(|s| definition.source_support.get(*s).map(String::as_str) == Some("partial"))
        .collect();
    if !partial.is_empty() {
        collector.warning(
            "partial_field_support",
            format!("字段 {field} 在以下来源仅部分可用：{}", partial.join(", ")),
            with(path, &p!["field"]),
        );
    }
    if !scoped.is_empty() {
        let unavailable: Vec<&str> = scoped
            .iter()
            .copied()
            .filter(|s| {
                definition
                    .source_support
                    .get(*s)
                    .map_or("unavailable", String::as_str)
                    == "unavailable"
            })
            .collect();
        if unavailable.len() == scoped.len() {
            collector.error(
                "unavailable_field_support",
                format!(
                    "字段 {field} 在所选来源中均不可用：{}",
                    unavailable.join(", ")
                ),
                with(path, &p!["field"]),
            );
        }
    }
}

fn valid_scalar_type(value_type: &str, value: &Value) -> bool {
    match value_type {
        "integer" | "year" => is_int(value),
        "number" => is_number(value),
        "string" | "enum" => value.is_string(),
        _ => !value.is_null(),
    }
}

fn non_empty_scalar_list(value: &Value) -> Option<&Vec<Value>> {
    value
        .as_array()
        .filter(|items| !items.is_empty() && items.iter().all(is_scalar))
}

fn validate_condition_value(
    condition: &Condition,
    definition: &FieldDefinition,
    path: &[Value],
    collector: &mut Collector,
) {
    let operator = condition.operator.as_str();
    let value = &condition.value;
    let value_path = with(path, &p!["value"]);
    match operator {
        "exists" | "not_exists" | "is_true" | "is_false" => {
            if !value.is_null() {
                collector.error(
                    "unexpected_condition_value",
                    format!("操作符 {operator} 不接受条件值"),
                    value_path,
                );
            }
        }
        "in" | "not_in" => match non_empty_scalar_list(value) {
            None => collector.error(
                "empty_membership_value",
                format!("操作符 {operator} 需要非空标量列表"),
                value_path,
            ),
            Some(members) => {
                if !members
                    .iter()
                    .all(|m| valid_scalar_type(&definition.value_type, m))
                {
                    collector.error(
                        "invalid_condition_value",
                        format!(
                            "字段 {} 的成员值必须符合 {} 类型",
                            condition.field, definition.value_type
                        ),
                        value_path,
                    );
                }
            }
        },
        "contains_any" | "contains_all" | "contains_none" => {
            let ok = non_empty_scalar_list(value).is_some_and(|m| m.iter().all(Value::is_string));
            if !ok {
                collector.error(
                    "invalid_condition_value",
                    format!("操作符 {operator} 需要非空字符串列表"),
                    value_path,
                );
            }
        }
        "between" => {
            let bounds = value
                .as_array()
                .filter(|items| items.len() == 2 && items.iter().all(is_number));
            match bounds {
                None => collector.error(
                    "invalid_condition_value",
                    "between 需要包含两个数字的闭区间",
                    value_path,
                ),
                Some(bounds) => {
                    if py_cmp(&bounds[0], &bounds[1]) == Some(std::cmp::Ordering::Greater) {
                        collector.error(
                            "invalid_between_range",
                            "between 的范围起点不能大于终点",
                            value_path,
                        );
                    }
                }
            }
        }
        _ => {
            let valid = valid_scalar_type(&definition.value_type, value);
            if !valid {
                collector.error(
                    "invalid_condition_value",
                    format!(
                        "条件值与字段 {} 的类型 {} 不匹配",
                        condition.field, definition.value_type
                    ),
                    value_path.clone(),
                );
            }
            if definition.value_type == "enum" && valid {
                let options: Vec<Value> =
                    definition.options.iter().map(|o| o.value.clone()).collect();
                if !options.is_empty() && !py_in(value, &options) {
                    collector.error(
                        "unknown_enum_value",
                        format!(
                            "条件值 {} 不在字段 {} 的可选值中",
                            crate::pyval::py_str(value),
                            condition.field
                        ),
                        value_path,
                    );
                }
            }
        }
    }
}

fn validate_extension_scope(
    field: &str,
    rule: &Rule,
    definition: &FieldDefinition,
    path: &[Value],
    collector: &mut Collector,
) {
    let sources = definition.extension_sources();
    if !field.starts_with("extensions.") || sources.is_empty() {
        return;
    }
    let source = sources[0];
    if !rule.sources.is_empty() && !rule.sources.iter().any(|s| s == source) {
        collector.error(
            "extension_namespace_mismatch",
            format!("字段 {field} 属于来源 {source}，但规则未包含该来源"),
            with(path, &p!["field"]),
        );
    } else if rule.sources.is_empty() {
        collector.warning(
            "extension_field_all_sources",
            format!("字段 {field} 只由来源 {source} 提供，其它来源下条件不会命中"),
            with(path, &p!["field"]),
        );
    }
}

fn validate_fallbacks(
    policy: &Policy,
    categories: &HashMap<&str, &Category>,
    collector: &mut Collector,
) {
    for media_type in MEDIA_TYPES {
        let path = p!["fallbacks", media_type];
        let category_id = policy
            .fallbacks
            .get(media_type)
            .map(String::as_str)
            .unwrap_or_default();
        if category_id.is_empty() {
            collector.error(
                "missing_fallback",
                format!("媒体类型 {media_type} 未配置兜底分类"),
                path.to_vec(),
            );
            continue;
        }
        match categories.get(category_id) {
            None => collector.error(
                "unknown_fallback_category",
                format!("兜底分类 {category_id} 不存在"),
                path.to_vec(),
            ),
            Some(category) if category.media_type != media_type => collector.error(
                "fallback_media_type_mismatch",
                format!("兜底分类 {category_id} 不属于媒体类型 {media_type}"),
                path.to_vec(),
            ),
            Some(category) if !category.enabled => collector.error(
                "disabled_fallback_category",
                format!("兜底分类 {category_id} 已禁用"),
                path.to_vec(),
            ),
            Some(_) => {}
        }
    }
}

fn alias_has_cycle(alias: &str, aliases: &indexmap::IndexMap<String, String>) -> bool {
    let mut visited: HashSet<&str> = HashSet::new();
    let mut current = alias;
    while let Some(next) = aliases.get(current) {
        if !visited.insert(current) {
            return true;
        }
        current = next;
    }
    false
}

fn validate_aliases(
    policy: &Policy,
    fields: &HashMap<&str, &FieldDefinition>,
    collector: &mut Collector,
) {
    for (field, aliases) in &policy.field_aliases {
        let path = p!["field_aliases", field.as_str()];
        if !fields.contains_key(field.as_str()) {
            collector.error(
                "unknown_alias_field",
                format!("字段别名引用了未登记字段 {field}"),
                path.to_vec(),
            );
        }
        for (alias, canonical) in aliases {
            if alias.is_empty() || canonical.is_empty() {
                collector.error(
                    "empty_field_alias",
                    "字段别名和规范值均不能为空",
                    with(&path, &p![alias.as_str()]),
                );
            } else if alias_has_cycle(alias, aliases) {
                collector.error(
                    "cyclic_field_alias",
                    format!("字段 {field} 的别名 {alias} 形成循环映射"),
                    with(&path, &p![alias.as_str()]),
                );
            }
        }
    }
}

fn validate_media_types(media_types: &[String], path: Vec<Value>, collector: &mut Collector) {
    if media_types.is_empty() {
        collector.error("empty_media_types", "媒体类型不能为空", path);
        return;
    }
    let unique: HashSet<&String> = media_types.iter().collect();
    if unique.len() != media_types.len() {
        collector.error("duplicate_media_types", "媒体类型不能重复", path.clone());
    }
    let unsupported: Vec<&str> = media_types
        .iter()
        .filter(|t| !MEDIA_TYPES.contains(&t.as_str()))
        .map(String::as_str)
        .collect();
    if !unsupported.is_empty() {
        collector.error(
            "unsupported_media_type",
            format!("不支持的媒体类型：{}", unsupported.join(", ")),
            path,
        );
    }
}

fn rules_overlap(left: &Rule, right: &Rule) -> bool {
    if !left
        .media_types
        .iter()
        .any(|t| right.media_types.contains(t))
    {
        return false;
    }
    if left.sources.is_empty() || right.sources.is_empty() {
        return true;
    }
    left.sources.iter().any(|s| right.sources.contains(s))
}

fn warn_overlapping_rules(policy: &Policy, collector: &mut Collector) {
    let mut seen: HashMap<String, &Rule> = HashMap::new();
    for (index, rule) in policy.rules.iter().enumerate() {
        if !rule.enabled || rule.kind != "category" {
            continue;
        }
        let fingerprint = dumps_sorted(&crate::model::to_value(&rule.when), false, false);
        match seen.get(&fingerprint) {
            Some(previous) if rules_overlap(previous, rule) => collector.warning(
                "overlapping_category_rules",
                format!(
                    "规则 {} 与 {} 条件相同，将按列表顺序首条命中",
                    rule.id, previous.id
                ),
                p!["rules", index, "when"].to_vec(),
            ),
            _ => {
                seen.insert(fingerprint, rule);
            }
        }
    }
}
