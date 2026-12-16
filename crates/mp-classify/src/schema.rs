//! 分类模型的结构校验（Python `app/schemas/category.py` 的 pydantic v2 模型）。
//!
//! 每个 `validate_*` 按 pydantic 的 Python 模式（lax）校验 JSON 输入，成功时返回 `model_dump(mode="json")`
//! 形式的规范化值（字段按声明顺序、补全默认值、宽松转换后的类型），失败时返回与 pydantic
//! `ValidationError.errors()` 相同的 `loc`/`msg`/`type` 列表（字段按声明顺序，多余字段在最后；联合类型
//! 的错误按成员标签分组）。

use std::fmt::Write as _;

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::pyval::{py_str, py_strip, truthy};

/// 一条结构错误（pydantic `ErrorDetails` 的 `loc`/`msg`/`type`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorItem {
    /// 错误位置（字段名、列表下标、联合成员标签）。
    pub loc: Vec<Value>,
    /// 英文错误说明。
    pub msg: String,
    /// 错误类型。
    #[serde(rename = "type")]
    pub kind: String,
}

/// 校验结果：规范化值或错误列表。
pub type Validated = Result<Value, Vec<ErrorItem>>;

/// 分类策略支持的媒体类型。
pub const MEDIA_TYPES: [&str; 2] = ["电影", "电视剧"];

/// 条件操作符（声明顺序）。
pub const OPERATORS: [&str; 19] = [
    "equals",
    "not_equals",
    "in",
    "not_in",
    "contains",
    "starts_with",
    "ends_with",
    "gt",
    "gte",
    "lt",
    "lte",
    "between",
    "contains_any",
    "contains_all",
    "contains_none",
    "is_true",
    "is_false",
    "exists",
    "not_exists",
];

const GROUP_TAG: &str = "function-after[validate_group_operator(), ClassificationConditionGroup]";
const TOP_GROUP_TAG: &str = "function-after[validate_group_operator(), function-after[validate_group_operator(), ClassificationConditionGroup]]";
const FACT_LIST_TAG: &str = "list[nullable[union[str,int,float,bool]]]";
const FACTS_INPUT_TAG: &str = "ClassificationFactsPreviewInput";
const MEDIA_INPUT_TAG: &str =
    "function-after[validate_media_identity(), ClassificationMediaPreviewInput]";

type Errs = Vec<ErrorItem>;

fn push(errs: &mut Errs, loc: &[Value], msg: impl Into<String>, kind: &str) {
    errs.push(ErrorItem {
        loc: loc.to_vec(),
        msg: msg.into(),
        kind: kind.to_owned(),
    });
}

fn child(loc: &[Value], part: impl Into<Value>) -> Vec<Value> {
    let mut next = loc.to_vec();
    next.push(part.into());
    next
}

fn run(f: impl FnOnce(&mut Errs) -> Option<Value>) -> Validated {
    let mut errs = Vec::new();
    match f(&mut errs) {
        Some(value) if errs.is_empty() => Ok(value),
        _ => Err(errs),
    }
}

// ---------------------------------------------------------------------- 标量

fn v_str(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    if value.is_string() {
        Some(value.clone())
    } else {
        push(errs, loc, "Input should be a valid string", "string_type");
        None
    }
}

/// pydantic lax `int`：`bool`、无小数部分的浮点数、去空白的十进制字符串（可带 `+`/`-`、数字间下划线、
/// `.0` 小数）。
fn coerce_int(value: &Value) -> Result<i64, (&'static str, &'static str)> {
    const PARSING: (&str, &str) = (
        "Input should be a valid integer, unable to parse string as an integer",
        "int_parsing",
    );
    match value {
        Value::Bool(flag) => Ok(i64::from(*flag)),
        Value::Number(number) => {
            if let Some(i) = number.as_i64() {
                return Ok(i);
            }
            let float = number.as_f64().unwrap_or(f64::NAN);
            if !float.is_finite() {
                return Err(("Input should be a finite number", "finite_number"));
            }
            if float.fract() != 0.0 {
                return Err((
                    "Input should be a valid integer, got a number with a fractional part",
                    "int_from_float",
                ));
            }
            float_to_i64(float).ok_or(PARSING)
        }
        Value::String(text) => {
            let text = py_strip(text);
            let text = text
                .strip_suffix(".0")
                .filter(|rest| !rest.is_empty() && !rest.ends_with(['+', '-', '_']))
                .unwrap_or(text);
            mp_config::parse_py_int(text)
                .and_then(|i| i64::try_from(i).ok())
                .ok_or(PARSING)
        }
        _ => Err(("Input should be a valid integer", "int_type")),
    }
}

#[allow(clippy::cast_possible_truncation)]
fn float_to_i64(value: f64) -> Option<i64> {
    // 2^63 以内的整数浮点可以无损转换。
    (value.abs() < 9.223_372_036_854_776e18).then_some(value as i64)
}

fn v_int(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<i64> {
    match coerce_int(value) {
        Ok(i) => Some(i),
        Err((msg, kind)) => {
            push(errs, loc, msg, kind);
            None
        }
    }
}

fn v_int_bounded(
    errs: &mut Errs,
    loc: &[Value],
    value: &Value,
    ge: Option<i64>,
    le: Option<i64>,
) -> Option<Value> {
    let i = v_int(errs, loc, value)?;
    if let Some(min) = ge
        && i < min
    {
        push(
            errs,
            loc,
            format!("Input should be greater than or equal to {min}"),
            "greater_than_equal",
        );
        return None;
    }
    if let Some(max) = le
        && i > max
    {
        push(
            errs,
            loc,
            format!("Input should be less than or equal to {max}"),
            "less_than_equal",
        );
        return None;
    }
    Some(Value::from(i))
}

fn v_bool(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    const PARSING: &str = "Input should be a valid boolean, unable to interpret input";
    let parsed = match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => match number.as_f64() {
            Some(0.0) => Some(false),
            Some(1.0) => Some(true),
            _ if number.is_f64() => {
                push(errs, loc, "Input should be a valid boolean", "bool_type");
                return None;
            }
            _ => {
                push(errs, loc, PARSING, "bool_parsing");
                return None;
            }
        },
        Value::String(text) => match text.to_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            _ => {
                push(errs, loc, PARSING, "bool_parsing");
                return None;
            }
        },
        _ => None,
    };
    if parsed.is_none() {
        push(errs, loc, "Input should be a valid boolean", "bool_type");
    }
    parsed.map(Value::Bool)
}

fn literal_message(options: &[&str]) -> String {
    let quoted: Vec<String> = options.iter().map(|o| format!("'{o}'")).collect();
    match quoted.split_last() {
        Some((last, [])) => format!("Input should be {last}"),
        Some((last, rest)) => format!("Input should be {} or {last}", rest.join(", ")),
        None => "Input should be".into(),
    }
}

fn v_literal(errs: &mut Errs, loc: &[Value], value: &Value, options: &[&str]) -> Option<Value> {
    if value.as_str().is_some_and(|text| options.contains(&text)) {
        Some(value.clone())
    } else {
        push(errs, loc, literal_message(options), "literal_error");
        None
    }
}

fn v_media_type(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    v_literal(errs, loc, value, &MEDIA_TYPES)
}

fn v_optional(
    errs: &mut Errs,
    loc: &[Value],
    value: &Value,
    inner: impl FnOnce(&mut Errs, &[Value], &Value) -> Option<Value>,
) -> Option<Value> {
    if value.is_null() {
        Some(Value::Null)
    } else {
        inner(errs, loc, value)
    }
}

fn v_list(
    errs: &mut Errs,
    loc: &[Value],
    value: &Value,
    max_length: Option<usize>,
    mut item: impl FnMut(&mut Errs, &[Value], &Value) -> Option<Value>,
) -> Option<Value> {
    let Some(items) = value.as_array() else {
        push(errs, loc, "Input should be a valid list", "list_type");
        return None;
    };
    let before = errs.len();
    let mut out = Vec::with_capacity(items.len());
    for (index, raw) in items.iter().enumerate() {
        if let Some(valid) = item(errs, &child(loc, index), raw) {
            out.push(valid);
        }
    }
    if errs.len() > before {
        return None;
    }
    if let Some(max) = max_length
        && out.len() > max
    {
        push(
            errs,
            loc,
            format!(
                "List should have at most {max} items after validation, not {}",
                out.len()
            ),
            "too_long",
        );
        return None;
    }
    Some(Value::Array(out))
}

fn v_str_list(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    v_list(errs, loc, value, None, v_str)
}

/// 单个值的校验函数（成功时返回规范化值，失败时把错误写入 `errs`）。
type Validator = dyn Fn(&mut Errs, &[Value], &Value) -> Option<Value>;

/// 模型级 `model_validator(mode="after")`。
type AfterCheck = dyn Fn(&Map<String, Value>) -> Result<(), String>;

fn v_dict(
    errs: &mut Errs,
    loc: &[Value],
    value: &Value,
    key: Option<&Validator>,
    mut item: impl FnMut(&mut Errs, &[Value], &Value) -> Option<Value>,
) -> Option<Value> {
    let Some(map) = value.as_object() else {
        push(errs, loc, "Input should be a valid dictionary", "dict_type");
        return None;
    };
    let before = errs.len();
    let mut out = Map::new();
    for (raw_key, raw) in map {
        let item_loc = child(loc, raw_key.as_str());
        let key_ok = key.is_none_or(|check| {
            check(
                errs,
                &child(&item_loc, "[key]"),
                &Value::String(raw_key.clone()),
            )
            .is_some()
        });
        let valid = item(errs, &item_loc, raw);
        if let (true, Some(valid)) = (key_ok, valid) {
            out.insert(raw_key.clone(), valid);
        }
    }
    (errs.len() == before).then_some(Value::Object(out))
}

/// `ClassificationFactValue`：标量、`None` 或标量（含 `None`）列表；按值原样保留。
fn v_fact_value(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    match value {
        Value::Null | Value::String(_) | Value::Number(_) | Value::Bool(_) => Some(value.clone()),
        Value::Array(items) => {
            let before = errs.len();
            let tag_loc = child(loc, FACT_LIST_TAG);
            for (index, item) in items.iter().enumerate() {
                if !matches!(
                    item,
                    Value::Null | Value::String(_) | Value::Number(_) | Value::Bool(_)
                ) {
                    scalar_union_errors(errs, &child(&tag_loc, index));
                }
            }
            if errs.len() > before {
                // 列表成员不合法时，标量成员的错误排在前面。
                let mut scalar = Vec::new();
                scalar_union_errors(&mut scalar, loc);
                errs.splice(before..before, scalar);
                return None;
            }
            Some(value.clone())
        }
        Value::Object(_) => {
            scalar_union_errors(errs, loc);
            push(
                errs,
                &child(loc, FACT_LIST_TAG),
                "Input should be a valid list",
                "list_type",
            );
            None
        }
    }
}

fn scalar_union_errors(errs: &mut Errs, loc: &[Value]) {
    push(
        errs,
        &child(loc, "str"),
        "Input should be a valid string",
        "string_type",
    );
    push(
        errs,
        &child(loc, "int"),
        "Input should be a valid integer",
        "int_type",
    );
    push(
        errs,
        &child(loc, "float"),
        "Input should be a valid number",
        "float_type",
    );
    push(
        errs,
        &child(loc, "bool"),
        "Input should be a valid boolean",
        "bool_type",
    );
}

// ---------------------------------------------------------------------- 模型

/// 字段默认值。
enum Default {
    Required,
    Value(Value),
}

/// 一个模型的字段收集器。
struct Model<'a> {
    input: &'a Map<String, Value>,
    loc: Vec<Value>,
    out: Map<String, Value>,
    used: Vec<&'a str>,
    errs: Errs,
}

impl Model<'_> {
    fn field(
        &mut self,
        name: &str,
        default: Default,
        check: impl FnOnce(&mut Errs, &[Value], &Value) -> Option<Value>,
    ) {
        self.field_alias(name, &[name], default, check);
    }

    fn field_alias(
        &mut self,
        out_key: &str,
        keys: &[&str],
        default: Default,
        check: impl FnOnce(&mut Errs, &[Value], &Value) -> Option<Value>,
    ) {
        let found = keys.iter().find_map(|key| self.input.get_key_value(*key));
        for key in keys {
            if let Some((stored, _)) = self.input.get_key_value(*key) {
                self.used.push(stored.as_str());
            }
        }
        match found {
            Some((key, raw)) => {
                let loc = child(&self.loc, key.as_str());
                if let Some(valid) = check(&mut self.errs, &loc, raw) {
                    self.out.insert(out_key.to_owned(), valid);
                }
            }
            None => match default {
                Default::Required => push(
                    &mut self.errs,
                    &child(&self.loc, out_key),
                    "Field required",
                    "missing",
                ),
                Default::Value(value) => {
                    self.out.insert(out_key.to_owned(), value);
                }
            },
        }
    }
}

fn model(
    errs: &mut Errs,
    loc: &[Value],
    value: &Value,
    title: &str,
    fields: impl FnOnce(&mut Model<'_>),
    after: Option<&AfterCheck>,
) -> Option<Value> {
    let Some(input) = value.as_object() else {
        push(
            errs,
            loc,
            format!("Input should be a valid dictionary or instance of {title}"),
            "model_type",
        );
        return None;
    };
    let mut ctx = Model {
        input,
        loc: loc.to_vec(),
        out: Map::new(),
        used: Vec::new(),
        errs: Vec::new(),
    };
    fields(&mut ctx);
    let Model {
        out,
        used,
        errs: mut local,
        ..
    } = ctx;
    for key in input.keys() {
        if !used.contains(&key.as_str()) {
            push(
                &mut local,
                &child(loc, key.as_str()),
                "Extra inputs are not permitted",
                "extra_forbidden",
            );
        }
    }
    if !local.is_empty() {
        errs.extend(local);
        return None;
    }
    if let Some(check) = after
        && let Err(message) = check(&out)
    {
        push(errs, loc, format!("Value error, {message}"), "value_error");
        return None;
    }
    Some(Value::Object(out))
}

/// 智能联合：依次尝试成员，第一个成功的成员胜出；全部失败时按成员标签汇总错误。
fn union(
    errs: &mut Errs,
    loc: &[Value],
    value: &Value,
    members: &[(&str, &Validator)],
) -> Option<Value> {
    let mut collected = Vec::new();
    for (tag, member) in members {
        let mut local = Vec::new();
        if let Some(valid) = member(&mut local, &child(loc, *tag), value) {
            return Some(valid);
        }
        collected.extend(local);
    }
    errs.extend(collected);
    None
}

fn v_category(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationCategory",
        |m| {
            m.field("id", Default::Required, v_str);
            m.field("media_type", Default::Required, v_media_type);
            m.field("name", Default::Required, v_str);
            m.field("path", Default::Value(json!([])), v_str_list);
            m.field("enabled", Default::Value(json!(true)), v_bool);
            m.field("labels", Default::Value(json!([])), v_str_list);
        },
        None,
    )
}

fn v_condition(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationCondition",
        |m| {
            m.field("field", Default::Required, v_str);
            m.field("operator", Default::Required, |e, l, v| {
                v_literal(e, l, v, &OPERATORS)
            });
            m.field("value", Default::Value(Value::Null), v_fact_value);
        },
        None,
    )
}

fn group_after(out: &Map<String, Value>) -> Result<(), String> {
    let configured = ["all", "any", "not"]
        .iter()
        .filter(|key| out.get(**key).is_some_and(|v| !v.is_null()))
        .count();
    if configured == 1 {
        Ok(())
    } else {
        Err("条件组必须且只能声明 all、any、not 中的一种".into())
    }
}

fn v_group(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationConditionGroup",
        |m| {
            let nodes = |e: &mut Errs, l: &[Value], v: &Value| {
                v_optional(e, l, v, |e, l, v| {
                    v_list(e, l, v, None, |e, l, v| v_node(e, l, v, false))
                })
            };
            m.field("all", Default::Value(Value::Null), nodes);
            m.field("any", Default::Value(Value::Null), nodes);
            m.field_alias(
                "not",
                &["not", "not_"],
                Default::Value(Value::Null),
                |e, l, v| v_optional(e, l, v, |e, l, v| v_node(e, l, v, false)),
            );
        },
        Some(&group_after),
    )
}

/// 条件树节点（叶子条件或条件组）；`top` 为规则 `when` 本身。
fn v_node(errs: &mut Errs, loc: &[Value], value: &Value, top: bool) -> Option<Value> {
    union(
        errs,
        loc,
        value,
        &[
            ("ClassificationCondition", &v_condition),
            (if top { TOP_GROUP_TAG } else { GROUP_TAG }, &v_group),
        ],
    )
}

fn v_target(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationTarget",
        |m| {
            m.field("category_id", Default::Value(Value::Null), |e, l, v| {
                v_optional(e, l, v, v_str)
            });
            m.field("labels", Default::Value(json!([])), v_str_list);
        },
        None,
    )
}

fn v_rule(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationRule",
        |m| {
            m.field("id", Default::Required, v_str);
            m.field("name", Default::Required, v_str);
            m.field("kind", Default::Required, |e, l, v| {
                v_literal(e, l, v, &["category", "label"])
            });
            m.field("enabled", Default::Value(json!(true)), v_bool);
            m.field("priority", Default::Value(json!(0)), |e, l, v| {
                v_int(e, l, v).map(Value::from)
            });
            m.field("media_types", Default::Value(json!([])), |e, l, v| {
                v_list(e, l, v, None, v_media_type)
            });
            m.field("sources", Default::Value(json!([])), v_str_list);
            m.field("when", Default::Required, |e, l, v| v_node(e, l, v, true));
            m.field(
                "target",
                Default::Value(json!({"category_id": null, "labels": []})),
                v_target,
            );
        },
        None,
    )
}

fn v_schema_version(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    let ok = match value {
        Value::Number(number) => number.as_f64() == Some(2.0),
        _ => false,
    };
    if ok {
        Some(json!(2))
    } else {
        push(errs, loc, "Input should be 2", "literal_error");
        None
    }
}

fn v_policy(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationPolicy",
        |m| {
            m.field("schema_version", Default::Value(json!(2)), v_schema_version);
            m.field("revision", Default::Value(json!(0)), |e, l, v| {
                v_int_bounded(e, l, v, Some(0), None)
            });
            m.field("mode", Default::Value(json!("first_match")), |e, l, v| {
                v_literal(e, l, v, &["first_match"])
            });
            m.field(
                "enrichment_mode",
                Default::Value(json!("primary_only")),
                |e, l, v| v_literal(e, l, v, &["primary_only", "enrich_missing"]),
            );
            m.field("categories", Default::Value(json!([])), |e, l, v| {
                v_list(e, l, v, None, v_category)
            });
            m.field("rules", Default::Value(json!([])), |e, l, v| {
                v_list(e, l, v, None, v_rule)
            });
            m.field("fallbacks", Default::Value(json!({})), |e, l, v| {
                v_dict(e, l, v, Some(&v_media_type), v_str)
            });
            m.field("field_aliases", Default::Value(json!({})), |e, l, v| {
                v_dict(e, l, v, None, |e, l, v| v_dict(e, l, v, None, v_str))
            });
            m.field("updated_at", Default::Value(Value::Null), |e, l, v| {
                v_optional(e, l, v, v_datetime)
            });
        },
        None,
    )
}

fn state_after(out: &Map<String, Value>) -> Result<(), String> {
    let revision = |policy: &Value| policy["revision"].as_i64().unwrap_or_default();
    let active = revision(&out["active"]);
    if active < 1 {
        return Err("活动分类策略 revision 必须大于等于 1".into());
    }
    let revisions: Vec<i64> = out["history"]
        .as_array()
        .map(|items| items.iter().map(revision).collect())
        .unwrap_or_default();
    if revisions.iter().any(|r| *r < 1) {
        return Err("历史分类策略 revision 必须大于等于 1".into());
    }
    let mut unique = revisions.clone();
    unique.sort_unstable();
    unique.dedup();
    if unique.len() != revisions.len() {
        return Err("历史分类策略 revision 不能重复".into());
    }
    let mut descending = revisions.clone();
    descending.sort_unstable_by(|a, b| b.cmp(a));
    if descending != revisions {
        return Err("历史分类策略必须按 revision 从新到旧排列".into());
    }
    if revisions.iter().any(|r| *r >= active) {
        return Err("历史分类策略 revision 必须早于活动版本".into());
    }
    Ok(())
}

fn v_state(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationPolicyState",
        |m| {
            m.field("active", Default::Required, v_policy);
            m.field("history", Default::Value(json!([])), |e, l, v| {
                v_list(e, l, v, Some(10), v_policy)
            });
        },
        Some(&state_after),
    )
}

fn v_identity(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationIdentityFacts",
        |m| {
            m.field("media_source", Default::Required, v_str);
            m.field("media_id", Default::Required, v_str);
        },
        None,
    )
}

fn v_media_facts(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationMediaFacts",
        |m| {
            let opt_str = |e: &mut Errs, l: &[Value], v: &Value| v_optional(e, l, v, v_str);
            let opt_int = |e: &mut Errs, l: &[Value], v: &Value| {
                v_optional(e, l, v, |e, l, v| v_int(e, l, v).map(Value::from))
            };
            let opt_list = |e: &mut Errs, l: &[Value], v: &Value| v_optional(e, l, v, v_str_list);
            m.field("type", Default::Required, v_media_type);
            m.field("title", Default::Value(Value::Null), opt_str);
            m.field("year", Default::Value(Value::Null), opt_int);
            m.field("language", Default::Value(Value::Null), opt_str);
            m.field("countries", Default::Value(Value::Null), opt_list);
            m.field("genre_keys", Default::Value(Value::Null), opt_list);
            m.field("genre_names", Default::Value(Value::Null), opt_list);
            m.field("adult", Default::Value(Value::Null), |e, l, v| {
                v_optional(e, l, v, v_bool)
            });
            m.field("runtime", Default::Value(Value::Null), opt_int);
            m.field("content_rating", Default::Value(Value::Null), opt_str);
            m.field("companies", Default::Value(Value::Null), opt_list);
            m.field("networks", Default::Value(Value::Null), opt_list);
        },
        None,
    )
}

fn v_fact_source(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationFactSource",
        |m| {
            m.field("media_source", Default::Required, v_str);
            m.field("provider_id", Default::Required, v_str);
            m.field("provider_name", Default::Required, v_str);
        },
        None,
    )
}

fn v_facts(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationFacts",
        |m| {
            m.field("identity", Default::Required, v_identity);
            m.field("media", Default::Required, v_media_facts);
            m.field("extensions", Default::Value(json!({})), |e, l, v| {
                v_dict(e, l, v, None, |e, l, v| v_dict(e, l, v, None, v_fact_value))
            });
            m.field("field_sources", Default::Value(json!({})), |e, l, v| {
                v_dict(e, l, v, None, v_fact_source)
            });
        },
        None,
    )
}

fn v_selection(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationSelection",
        |m| {
            let opt_str = |e: &mut Errs, l: &[Value], v: &Value| v_optional(e, l, v, v_str);
            m.field("category_id", Default::Value(Value::Null), opt_str);
            m.field("category_path", Default::Value(json!([])), v_str_list);
            m.field("rule_id", Default::Value(Value::Null), opt_str);
            m.field("source", Default::Value(Value::Null), opt_str);
        },
        None,
    )
}

fn v_result(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationResult",
        |m| {
            let selection = |e: &mut Errs, l: &[Value], v: &Value| v_optional(e, l, v, v_selection);
            m.field("recommended", Default::Value(Value::Null), selection);
            m.field("effective", Default::Value(Value::Null), selection);
            m.field("labels", Default::Value(json!([])), v_str_list);
            m.field("policy_revision", Default::Value(json!(0)), |e, l, v| {
                v_int(e, l, v).map(Value::from)
            });
            m.field(
                "state",
                Default::Value(json!("not_evaluated")),
                |e, l, v| {
                    v_literal(
                        e,
                        l,
                        v,
                        &["complete", "partial", "not_evaluated", "invalid_policy"],
                    )
                },
            );
        },
        None,
    )
}

fn v_enrichment_response(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    model(
        errs,
        loc,
        value,
        "ClassificationEnrichmentResponse",
        |m| {
            m.field("media_source", Default::Required, v_str);
            m.field("match", Default::Required, |e, l, v| {
                model(
                    e,
                    l,
                    v,
                    "ClassificationEnrichmentMatch",
                    |m| {
                        m.field("kind", Default::Required, |e, l, v| {
                            v_literal(e, l, v, &["external_id", "explicit_mapping"])
                        });
                        m.field("media_source", Default::Required, v_str);
                        m.field("media_id", Default::Required, v_str);
                    },
                    None,
                )
            });
            m.field("facts", Default::Value(json!({})), |e, l, v| {
                v_dict(e, l, v, None, v_fact_value)
            });
        },
        None,
    )
}

fn media_identity_after(out: &Map<String, Value>) -> Result<(), String> {
    let media = out.get("media").and_then(Value::as_object);
    let text = |key: &str| {
        media
            .and_then(|m| m.get(key))
            .filter(|v| truthy(v))
            .map(|v| py_strip(&py_str(v)).to_owned())
            .unwrap_or_default()
    };
    if text("media_source").is_empty() {
        return Err("选择的媒体缺少数据来源".into());
    }
    if text("media_id").is_empty() {
        return Err("选择的媒体缺少媒体编号".into());
    }
    if !MEDIA_TYPES.contains(&text("type").as_str()) {
        return Err("选择的媒体类型不受分类规则支持".into());
    }
    Ok(())
}

fn v_preview_input(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    let facts_input = |e: &mut Errs, l: &[Value], v: &Value| {
        model(
            e,
            l,
            v,
            "ClassificationFactsPreviewInput",
            |m| {
                m.field("kind", Default::Value(json!("facts")), |e, l, v| {
                    v_literal(e, l, v, &["facts"])
                });
                m.field("facts", Default::Required, v_facts);
            },
            None,
        )
    };
    let media_input = |e: &mut Errs, l: &[Value], v: &Value| {
        model(
            e,
            l,
            v,
            "ClassificationMediaPreviewInput",
            |m| {
                m.field("kind", Default::Value(json!("media")), |e, l, v| {
                    v_literal(e, l, v, &["media"])
                });
                m.field("media", Default::Required, |e, l, v| {
                    v_dict(e, l, v, None, |_, _, v| Some(v.clone()))
                });
            },
            Some(&media_identity_after),
        )
    };
    union(
        errs,
        loc,
        value,
        &[
            (FACTS_INPUT_TAG, &facts_input),
            (MEDIA_INPUT_TAG, &media_input),
        ],
    )
}

// ---------------------------------------------------------------------- 日期时间

/// pydantic `datetime`：ISO 8601 日期或日期时间字符串、Unix 时间戳（秒，超过 2e10 视为毫秒）。
/// 输出 `model_dump(mode="json")` 形式：微秒非零时 6 位小数，UTC 写 `Z`，无时区不带后缀。
fn v_datetime(errs: &mut Errs, loc: &[Value], value: &Value) -> Option<Value> {
    let parsed = match value {
        Value::Number(number) => Ok(from_unix(number.as_f64().unwrap_or(f64::NAN))),
        Value::String(text) => parse_datetime(text),
        _ => {
            push(
                errs,
                loc,
                "Input should be a valid datetime",
                "datetime_type",
            );
            return None;
        }
    };
    match parsed {
        Ok(Some(text)) => Some(Value::String(text)),
        Ok(None) => {
            push(
                errs,
                loc,
                "Input should be a valid datetime",
                "datetime_type",
            );
            None
        }
        Err(reason) => {
            push(
                errs,
                loc,
                format!("Input should be a valid datetime or date, {reason}"),
                "datetime_from_date_parsing",
            );
            None
        }
    }
}

#[allow(clippy::cast_possible_truncation)]
fn from_unix(seconds: f64) -> Option<String> {
    if !seconds.is_finite() {
        return None;
    }
    let seconds = if seconds.abs() > 2e10 {
        seconds / 1000.0
    } else {
        seconds
    };
    let whole = seconds.floor();
    let micros = ((seconds - whole) * 1_000_000.0).round() as i64;
    let ts = jiff::Timestamp::from_second(whole as i64).ok()?;
    let dt = ts.to_zoned_datetime(jiff::tz::TimeZone::UTC).datetime();
    Some(format_datetime(
        dt.date(),
        (dt.hour(), dt.minute(), dt.second()),
        micros,
        Some(0),
    ))
}

/// 格式化 pydantic 的日期时间输出；`offset` 为相对 UTC 的秒数（`None` 为无时区）。
#[must_use]
pub fn format_datetime(
    date: jiff::civil::Date,
    (hour, minute, second): (i8, i8, i8),
    micros: i64,
    offset: Option<i32>,
) -> String {
    let mut out = format!(
        "{:04}-{:02}-{:02}T{hour:02}:{minute:02}:{second:02}",
        date.year(),
        date.month(),
        date.day()
    );
    if micros != 0 {
        let _ = write!(out, ".{micros:06}");
    }
    match offset {
        None => {}
        Some(0) => out.push('Z'),
        Some(seconds) => {
            let sign = if seconds < 0 { '-' } else { '+' };
            let abs = seconds.unsigned_abs();
            let _ = write!(out, "{sign}{:02}:{:02}", abs / 3600, abs % 3600 / 60);
        }
    }
    out
}

/// 当前时间的 pydantic UTC 输出（`datetime.now(timezone.utc)`）。
#[must_use]
pub fn format_timestamp(ts: jiff::Timestamp) -> String {
    let dt = ts.to_zoned_datetime(jiff::tz::TimeZone::UTC).datetime();
    format_datetime(
        dt.date(),
        (dt.hour(), dt.minute(), dt.second()),
        i64::from(dt.subsec_nanosecond() / 1000),
        Some(0),
    )
}

fn parse_datetime(text: &str) -> Result<Option<String>, &'static str> {
    let bytes = text.as_bytes();
    if !text.is_empty()
        && bytes
            .iter()
            .all(|b| b.is_ascii_digit() || *b == b'.' || *b == b'-')
        && !text.contains('-')
        && let Ok(seconds) = text.parse::<f64>()
    {
        return Ok(from_unix(seconds));
    }
    if bytes.len() < 10 {
        return Err("input is too short");
    }
    let digits = |range: std::ops::Range<usize>, error: &'static str| {
        let slice = &bytes[range];
        if slice.iter().all(u8::is_ascii_digit) {
            Ok(slice
                .iter()
                .fold(0i32, |acc, b| acc * 10 + i32::from(b - b'0')))
        } else {
            Err(error)
        }
    };
    let year = digits(0..4, "invalid character in year")?;
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return Err("invalid date separator, expected `-`");
    }
    let month = digits(5..7, "invalid character in month")?;
    let day = digits(8..10, "invalid character in day")?;
    if !(1..=12).contains(&month) {
        return Err("month value is outside expected range of 1-12");
    }
    let date = jiff::civil::Date::new(
        i16::try_from(year).map_err(|_| "invalid character in year")?,
        i8::try_from(month).unwrap_or(1),
        i8::try_from(day).map_err(|_| "day value is outside expected range")?,
    )
    .map_err(|_| "day value is outside expected range")?;
    if bytes.len() == 10 {
        return Ok(Some(format_datetime(date, (0, 0, 0), 0, None)));
    }
    if !matches!(bytes[10], b'T' | b't' | b' ' | b'_') {
        return Err("unexpected extra characters at the end of the input");
    }
    parse_time(&text[11..], date).map(Some)
}

fn parse_time(rest: &str, date: jiff::civil::Date) -> Result<String, &'static str> {
    let bytes = rest.as_bytes();
    let two = |at: usize| -> Option<i8> {
        let slice = bytes.get(at..at + 2)?;
        slice
            .iter()
            .all(u8::is_ascii_digit)
            .then(|| i8::try_from((slice[0] - b'0') * 10 + (slice[1] - b'0')).unwrap_or(0))
    };
    if bytes.len() < 5 || bytes[2] != b':' {
        return Err("unexpected extra characters at the end of the input");
    }
    let hour = two(0).ok_or("unexpected extra characters at the end of the input")?;
    let minute = two(3).ok_or("unexpected extra characters at the end of the input")?;
    let mut index = 5;
    let mut second = 0;
    let mut micros = 0i64;
    if bytes.get(index) == Some(&b':') {
        second = two(index + 1).ok_or("unexpected extra characters at the end of the input")?;
        index += 3;
        if matches!(bytes.get(index), Some(b'.' | b',')) {
            index += 1;
            let start = index;
            while bytes.get(index).is_some_and(u8::is_ascii_digit) {
                index += 1;
            }
            let fraction = &rest[start..index];
            if fraction.is_empty() {
                return Err("unexpected extra characters at the end of the input");
            }
            let padded: String = fraction
                .chars()
                .chain(std::iter::repeat('0'))
                .take(6)
                .collect();
            micros = padded.parse().unwrap_or(0);
        }
    }
    if hour > 23 || minute > 59 || second > 59 {
        return Err("unexpected extra characters at the end of the input");
    }
    let tail = &rest[index..];
    let offset = match tail {
        "" => None,
        "Z" | "z" => Some(0),
        _ => Some(parse_offset(tail)?),
    };
    Ok(format_datetime(
        date,
        (hour, minute, second),
        micros,
        offset,
    ))
}

fn parse_offset(tail: &str) -> Result<i32, &'static str> {
    const BAD: &str = "unexpected extra characters at the end of the input";
    let sign = match tail.as_bytes().first() {
        Some(b'+') => 1,
        Some(b'-') => -1,
        _ => return Err(BAD),
    };
    let body: String = tail[1..].chars().filter(|c| *c != ':').collect();
    if body.len() != 4 || !body.bytes().all(|b| b.is_ascii_digit()) {
        return Err(BAD);
    }
    let hours: i32 = body[..2].parse().map_err(|_| BAD)?;
    let minutes: i32 = body[2..].parse().map_err(|_| BAD)?;
    Ok(sign * (hours * 3600 + minutes * 60))
}

// ---------------------------------------------------------------------- 入口

/// 校验 `ClassificationPolicy`。
pub fn policy(value: &Value) -> Validated {
    run(|e| v_policy(e, &[], value))
}

/// 校验 `ClassificationPolicyState`。
pub fn state(value: &Value) -> Validated {
    run(|e| v_state(e, &[], value))
}

/// 校验 `ClassificationFacts`。
pub fn facts(value: &Value) -> Validated {
    run(|e| v_facts(e, &[], value))
}

/// 校验 `ClassificationResult`。
pub fn result(value: &Value) -> Validated {
    run(|e| v_result(e, &[], value))
}

/// 校验 `ClassificationEnrichmentResponse`。
pub fn enrichment_response(value: &Value) -> Validated {
    run(|e| v_enrichment_response(e, &[], value))
}

/// 校验 `ClassificationPolicyPublishRequest`。
pub fn publish_request(value: &Value) -> Validated {
    run(|e| {
        model(
            e,
            &[],
            value,
            "ClassificationPolicyPublishRequest",
            |m| {
                m.field("expected_revision", Default::Required, |e, l, v| {
                    v_int_bounded(e, l, v, Some(0), None)
                });
                m.field("policy", Default::Required, v_policy);
            },
            None,
        )
    })
}

/// 校验 `ClassificationPolicyRollbackRequest`。
pub fn rollback_request(value: &Value) -> Validated {
    run(|e| {
        model(
            e,
            &[],
            value,
            "ClassificationPolicyRollbackRequest",
            |m| {
                m.field("expected_revision", Default::Required, |e, l, v| {
                    v_int_bounded(e, l, v, Some(1), None)
                });
            },
            None,
        )
    })
}

/// 校验 `ClassificationPolicyValidateRequest`。
pub fn validate_request(value: &Value) -> Validated {
    run(|e| {
        model(
            e,
            &[],
            value,
            "ClassificationPolicyValidateRequest",
            |m| m.field("policy", Default::Required, v_policy),
            None,
        )
    })
}

/// 校验 `ClassificationPreviewRequest`。
pub fn preview_request(value: &Value) -> Validated {
    run(|e| {
        model(
            e,
            &[],
            value,
            "ClassificationPreviewRequest",
            |m| {
                m.field("input", Default::Required, v_preview_input);
                m.field("policy", Default::Value(Value::Null), |e, l, v| {
                    v_optional(e, l, v, v_policy)
                });
            },
            None,
        )
    })
}

/// 校验 `ClassificationImpactRequest`。
pub fn impact_request(value: &Value) -> Validated {
    run(|e| {
        model(
            e,
            &[],
            value,
            "ClassificationImpactRequest",
            |m| {
                m.field("expected_revision", Default::Required, |e, l, v| {
                    v_int_bounded(e, l, v, Some(1), None)
                });
                m.field("policy", Default::Required, v_policy);
                m.field("sample_limit", Default::Value(json!(100)), |e, l, v| {
                    v_int_bounded(e, l, v, Some(1), Some(200))
                });
                m.field("example_limit", Default::Value(json!(20)), |e, l, v| {
                    v_int_bounded(e, l, v, Some(0), Some(50))
                });
                m.field("samples", Default::Value(json!([])), |e, l, v| {
                    v_list(e, l, v, Some(200), v_facts)
                });
            },
            None,
        )
    })
}

/// 校验整数（pydantic lax `int`）；路径参数用。
pub fn int(value: &Value) -> Result<i64, ErrorItem> {
    coerce_int(value).map_err(|(msg, kind)| ErrorItem {
        loc: Vec::new(),
        msg: msg.to_owned(),
        kind: kind.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn datetimes() {
        let ok =
            |input: Value| policy(&json!({"updated_at": input})).unwrap()["updated_at"].clone();
        assert_eq!(
            ok(json!("2026-01-02 03:04:05.5")),
            json!("2026-01-02T03:04:05.500000")
        );
        assert_eq!(
            ok(json!("2026-01-02T03:04:05.123456789Z")),
            json!("2026-01-02T03:04:05.123456Z")
        );
        assert_eq!(
            ok(json!("2026-01-02T03:04:05+0800")),
            json!("2026-01-02T03:04:05+08:00")
        );
        assert_eq!(
            ok(json!("2026-01-02T03:04:05-00:00")),
            json!("2026-01-02T03:04:05Z")
        );
        assert_eq!(
            ok(json!(1_700_000_000.5)),
            json!("2023-11-14T22:13:20.500000Z")
        );
        assert_eq!(ok(json!("1700000000")), json!("2023-11-14T22:13:20Z"));
        assert_eq!(ok(json!("2026-01-02T03:04")), json!("2026-01-02T03:04:00"));
    }

    #[test]
    fn lax_scalars() {
        assert_eq!(coerce_int(&json!("1_000")), Ok(1000));
        assert_eq!(coerce_int(&json!("1.0")), Ok(1));
        assert!(coerce_int(&json!("1e3")).is_err());
        assert_eq!(literal_message(&["a"]), "Input should be 'a'");
        assert_eq!(
            literal_message(&["a", "b", "c"]),
            "Input should be 'a', 'b' or 'c'"
        );
    }
}
