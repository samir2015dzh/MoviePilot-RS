//! 规则求值（Python `app/domain/classification/evaluator.py`）。

use std::cmp::Ordering;
use std::collections::BTreeSet;

use indexmap::IndexMap;
use serde_json::Value;

use crate::model::{
    ClassificationResult, Condition, ConditionTrace, Evaluation, EvaluationWarning, Facts, Group,
    Node, Policy, RuleTrace, Selection,
};
use crate::pyval::{py_cmp, py_eq, py_in, py_str};

/// 按字段路径读取事实，返回 `(值, 是否缺失)`；`None` 视为缺失。
///
/// `extensions.` 开头的路径按最长来源前缀匹配扩展事实，其余逐段读取对象字段（`_` 开头的段不可读）。
#[must_use]
pub fn read_fact(facts: &Value, path: &str) -> (Value, bool) {
    if let Some(remainder) = path.strip_prefix("extensions.") {
        return read_extension(facts, remainder);
    }
    let mut current = facts;
    for segment in path.split('.') {
        if segment.is_empty() || segment.starts_with('_') {
            return (Value::Null, true);
        }
        match current.as_object().and_then(|map| map.get(segment)) {
            Some(Value::Null) | None => return (Value::Null, true),
            Some(next) => current = next,
        }
    }
    (current.clone(), false)
}

fn read_extension(facts: &Value, remainder: &str) -> (Value, bool) {
    let Some(extensions) = facts.get("extensions").and_then(Value::as_object) else {
        return (Value::Null, true);
    };
    let mut sources: Vec<&String> = extensions.keys().collect();
    sources.sort_by_key(|source| std::cmp::Reverse(source.chars().count()));
    for source in sources {
        let Some(field) = remainder
            .strip_prefix(source.as_str())
            .and_then(|rest| rest.strip_prefix('.'))
        else {
            continue;
        };
        if field.is_empty() {
            return (Value::Null, true);
        }
        return match extensions[source].get(field) {
            Some(Value::Null) | None => (Value::Null, true),
            Some(value) => (value.clone(), false),
        };
    }
    (Value::Null, true)
}

struct Outcome {
    matched: bool,
    missing: BTreeSet<String>,
    traces: Vec<ConditionTrace>,
}

struct Context<'a> {
    facts: &'a Value,
    aliases: &'a IndexMap<String, IndexMap<String, String>>,
    trace: bool,
}

/// `ClassificationEvaluator.evaluate`：按规则顺序求值，首条命中的分类规则胜出，标签规则累加。
#[must_use]
pub fn evaluate(policy: &Policy, facts: &Facts, trace: bool) -> Evaluation {
    let facts_value = facts.to_value();
    let media_type = py_str(&read_fact(&facts_value, "media.type").0);
    let media_source = py_str(&read_fact(&facts_value, "identity.media_source").0);
    let context = Context {
        facts: &facts_value,
        aliases: &policy.field_aliases,
        trace,
    };
    let mut selected_category: Option<String> = None;
    let mut selected_rule: Option<String> = None;
    let mut labels: Vec<String> = Vec::new();
    let mut traces = Vec::new();
    let mut missing: BTreeSet<String> = BTreeSet::new();
    for (index, rule) in policy.rules.iter().enumerate() {
        if !rule.enabled || !rule.media_types.contains(&media_type) {
            continue;
        }
        if !rule.sources.is_empty() && !rule.sources.contains(&media_source) {
            continue;
        }
        if rule.kind == "category" && selected_category.as_deref().is_some_and(|c| !c.is_empty()) {
            continue;
        }
        let path = if trace {
            vec![
                Value::from("rules"),
                Value::from(index),
                Value::from("when"),
            ]
        } else {
            Vec::new()
        };
        let outcome = evaluate_node(&rule.when, &context, path, facts);
        missing.extend(outcome.missing);
        if outcome.matched {
            labels.extend(rule.target.labels.iter().cloned());
            if rule.kind == "category"
                && let Some(category) = rule.target.category_id.as_ref().filter(|c| !c.is_empty())
            {
                selected_category = Some(category.clone());
                selected_rule = Some(rule.id.clone());
            }
        }
        if trace {
            traces.push(RuleTrace {
                rule_id: rule.id.clone(),
                matched: outcome.matched,
                conditions: outcome.traces,
            });
        }
    }
    let mut source = "automatic";
    if selected_category.as_deref().is_none_or(str::is_empty) {
        selected_category = policy.fallbacks.get(&media_type).cloned();
        source = "fallback";
    }
    let wanted = selected_category.as_deref().unwrap_or_default();
    let category = policy.categories.iter().find(|c| c.id == wanted);
    if let Some(category) = category {
        labels = category.labels.iter().cloned().chain(labels).collect();
    }
    let labels = stable_unique(labels);
    let selection = Selection {
        category_id: selected_category,
        category_path: category.map(|c| c.path.clone()).unwrap_or_default(),
        rule_id: selected_rule,
        source: Some(source.to_owned()),
    };
    let result = ClassificationResult {
        recommended: Some(selection.clone()),
        effective: Some(selection),
        labels,
        policy_revision: policy.revision,
        state: if missing.is_empty() {
            "complete"
        } else {
            "partial"
        }
        .to_owned(),
    };
    let warnings = missing
        .into_iter()
        .map(|field| EvaluationWarning {
            code: "missing_fact".into(),
            message: format!("字段 {field} 缺失，相关条件按不匹配处理"),
            path: Vec::new(),
            field: Some(field),
            source: Some(media_source.clone()),
        })
        .collect();
    Evaluation {
        facts: facts.clone(),
        result,
        trace: traces,
        warnings,
    }
}

fn evaluate_node(node: &Node, context: &Context<'_>, path: Vec<Value>, facts: &Facts) -> Outcome {
    match node {
        Node::Condition(condition) => evaluate_leaf(condition, context, path, facts),
        Node::Group(group) => evaluate_group(group, context, &path, facts),
    }
}

fn evaluate_leaf(
    condition: &Condition,
    context: &Context<'_>,
    path: Vec<Value>,
    facts: &Facts,
) -> Outcome {
    let (actual, missing) = read_fact(context.facts, &condition.field);
    let matched = match condition.operator.as_str() {
        "not_exists" => missing,
        "exists" => !missing,
        _ if missing => false,
        operator => {
            let aliases = context.aliases.get(&condition.field);
            matches_operator(
                operator,
                &apply_aliases(&actual, aliases),
                &apply_aliases(&condition.value, aliases),
            )
        }
    };
    let traces = if context.trace {
        vec![ConditionTrace {
            field: condition.field.clone(),
            operator: condition.operator.clone(),
            expected: condition.value.clone(),
            actual: if missing { Value::Null } else { actual },
            source: facts.field_sources.get(&condition.field).cloned(),
            matched,
            path,
        }]
    } else {
        Vec::new()
    };
    let mut missing_fields = BTreeSet::new();
    if missing && condition.operator != "not_exists" {
        missing_fields.insert(condition.field.clone());
    }
    Outcome {
        matched,
        missing: missing_fields,
        traces,
    }
}

fn evaluate_group(group: &Group, context: &Context<'_>, path: &[Value], facts: &Facts) -> Outcome {
    let (kind, children) = group.children();
    let child_path = |suffix: &[Value]| -> Vec<Value> {
        if context.trace {
            path.iter().chain(suffix).cloned().collect()
        } else {
            path.to_vec()
        }
    };
    if kind == "not" {
        let Some(child) = children.first() else {
            return Outcome {
                matched: false,
                missing: BTreeSet::new(),
                traces: Vec::new(),
            };
        };
        let outcome = evaluate_node(child, context, child_path(&[Value::from("not")]), facts);
        let matched = if outcome.missing.is_empty() {
            !outcome.matched
        } else {
            false
        };
        return Outcome {
            matched,
            missing: outcome.missing,
            traces: outcome.traces,
        };
    }
    let want_all = kind == "all";
    let mut matched = want_all;
    let mut traces = Vec::new();
    let mut missing = BTreeSet::new();
    for (index, child) in children.into_iter().enumerate() {
        let outcome = evaluate_node(
            child,
            context,
            child_path(&[Value::from(kind), Value::from(index)]),
            facts,
        );
        traces.extend(outcome.traces);
        missing.extend(outcome.missing);
        if want_all && !outcome.matched {
            matched = false;
            break;
        }
        if !want_all && outcome.matched {
            matched = true;
            break;
        }
    }
    Outcome {
        matched,
        missing,
        traces,
    }
}

fn matches_operator(operator: &str, actual: &Value, expected: &Value) -> bool {
    match operator {
        "equals" => py_eq(actual, expected),
        "not_equals" => !py_eq(actual, expected),
        "in" => contains_value(expected, actual),
        "not_in" => !contains_value(expected, actual),
        "contains" | "starts_with" | "ends_with" => {
            let (Some(actual), Some(expected)) = (actual.as_str(), expected.as_str()) else {
                return false;
            };
            match operator {
                "contains" => actual.contains(expected),
                "starts_with" => actual.starts_with(expected),
                _ => actual.ends_with(expected),
            }
        }
        "gt" | "gte" | "lt" | "lte" => compare_order(operator, actual, expected),
        "between" => between(actual, expected),
        "contains_any" | "contains_all" | "contains_none" => {
            compare_collection(operator, actual, expected)
        }
        "is_true" => *actual == Value::Bool(true),
        "is_false" => *actual == Value::Bool(false),
        _ => false,
    }
}

fn compare_order(operator: &str, actual: &Value, expected: &Value) -> bool {
    if actual.is_boolean() || expected.is_boolean() {
        return false;
    }
    let Some(ordering) = py_cmp(actual, expected) else {
        return false;
    };
    match operator {
        "gt" => ordering == Ordering::Greater,
        "gte" => ordering != Ordering::Less,
        "lt" => ordering == Ordering::Less,
        _ => ordering != Ordering::Greater,
    }
}

fn between(actual: &Value, expected: &Value) -> bool {
    if actual.is_boolean() {
        return false;
    }
    let Some([lower, upper]) = expected.as_array().map(Vec::as_slice) else {
        return false;
    };
    if lower.is_boolean() || upper.is_boolean() {
        return false;
    }
    // `lower <= actual <= upper` 链式比较：前半为假时不再比较后半。
    match py_cmp(lower, actual) {
        Some(Ordering::Greater) | None => false,
        Some(_) => py_cmp(actual, upper).is_some_and(|o| o != Ordering::Greater),
    }
}

fn compare_collection(operator: &str, actual: &Value, expected: &Value) -> bool {
    let (Some(actual), Some(expected)) = (actual.as_array(), expected.as_array()) else {
        return false;
    };
    let mut memberships = expected.iter().map(|item| py_in(item, actual));
    match operator {
        "contains_any" => memberships.any(|m| m),
        "contains_all" => memberships.all(|m| m),
        _ => !memberships.any(|m| m),
    }
}

fn contains_value(container: &Value, value: &Value) -> bool {
    container
        .as_array()
        .is_some_and(|items| py_in(value, items))
}

fn apply_aliases(value: &Value, aliases: Option<&IndexMap<String, String>>) -> Value {
    let Some(aliases) = aliases.filter(|a| !a.is_empty()) else {
        return value.clone();
    };
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| apply_aliases(item, Some(aliases)))
                .collect(),
        ),
        Value::String(text) => {
            let mut current = text.as_str();
            let mut seen: Vec<&str> = Vec::new();
            while let Some(next) = aliases.get(current) {
                if seen.contains(&current) {
                    break;
                }
                seen.push(current);
                current = next;
            }
            Value::String(current.to_owned())
        }
        other => other.clone(),
    }
}

fn stable_unique(values: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in values {
        if !out.contains(&value) {
            out.push(value);
        }
    }
    out
}
