//! 旧版 `category.yaml` 兼容：读取、迁移、只读投影与旧算法解析（Python
//! `app/application/classification/{compiler,migration,projection}.py`、启动组合根的 YAML 读取与快照，以及
//! `app/db/adapters/classification.py` 的 `discard_removed_source_fallbacks`）。

use std::sync::LazyLock;

use indexmap::IndexMap;
use mp_config::{float_repr, str_repr};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use yaml_rust2::parser::{Event, MarkedEventReceiver, Parser};
use yaml_rust2::scanner::{Marker, TScalarStyle};

use crate::facts::Extensions;
use crate::model::{
    Category, Condition, FieldDefinition, FieldOption, Group, Issue, Node, Policy, Rule, Target,
    from_normalized,
};
use crate::pyval::{
    capitalize, casefold, is_digits, prefix, py_eq, py_str, py_strip, truthy, upper,
};
use crate::vocabulary::VOCABULARY;

const TMDB_SOURCE: &str = "themoviedb";
const EXTENSION_PREFIX: &str = "extensions.themoviedb.";
const ARCHIVED_LABEL_PREFIX: &str = "legacy-category:";
const MEDIA_KEYS: [(&str, &str); 2] = [("movie", "电影"), ("tv", "电视剧")];
const COMMON_FALLBACKS: [(&str, &str); 2] = [
    ("电影", "movie.uncategorized"),
    ("电视剧", "tv.uncategorized"),
];
/// 旧 `CategoryRule` 声明的字段（快照与投影按此顺序输出，其余动态字段追加在后）。
const RULE_FIELDS: [&str; 5] = [
    "genre_ids",
    "original_language",
    "origin_country",
    "production_countries",
    "release_year",
];

static SAFE_FIELD_SEGMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_]*$").expect("合法正则"));

fn media_key(media_type: &str) -> Option<&'static str> {
    MEDIA_KEYS
        .iter()
        .find(|(_, mt)| *mt == media_type)
        .map(|(key, _)| *key)
}

fn common_fallback(media_type: &str) -> Option<&'static str> {
    COMMON_FALLBACKS
        .iter()
        .find(|(mt, _)| *mt == media_type)
        .map(|(_, id)| *id)
}

// ---------------------------------------------------------------------------
// YAML
// ---------------------------------------------------------------------------

/// YAML 读取出的 Python 值（键保留原始类型，用于 `str()`/`repr()` 诊断）。
#[derive(Debug, Clone, PartialEq)]
pub enum PyValue {
    /// `None`。
    None,
    /// `bool`。
    Bool(bool),
    /// `int`。
    Int(i64),
    /// `float`。
    Float(f64),
    /// `str`。
    Str(String),
    /// `list`。
    List(Vec<PyValue>),
    /// `dict`（保持声明顺序）。
    Map(Vec<(PyValue, PyValue)>),
}

impl PyValue {
    /// Python `str(value)`。
    #[must_use]
    pub fn py_str(&self) -> String {
        match self {
            Self::Str(text) => text.clone(),
            Self::Float(number) if number.is_nan() => "nan".into(),
            Self::Float(number) if number.is_infinite() => {
                if *number > 0.0 { "inf" } else { "-inf" }.into()
            }
            Self::Float(number) => float_repr(*number),
            other => py_str(&other.to_json()),
        }
    }

    /// Python 真值。
    #[must_use]
    pub fn truthy(&self) -> bool {
        match self {
            Self::None => false,
            Self::Bool(flag) => *flag,
            Self::Int(number) => *number != 0,
            Self::Float(number) => *number != 0.0,
            Self::Str(text) => !text.is_empty(),
            Self::List(items) => !items.is_empty(),
            Self::Map(items) => !items.is_empty(),
        }
    }

    /// JSON 形式（`model_dump(mode="json")`；非字符串键按 `str()`）。
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::None => Value::Null,
            Self::Bool(flag) => Value::Bool(*flag),
            Self::Int(number) => Value::from(*number),
            Self::Float(number) => {
                serde_json::Number::from_f64(*number).map_or(Value::Null, Value::Number)
            }
            Self::Str(text) => Value::String(text.clone()),
            Self::List(items) => Value::Array(items.iter().map(Self::to_json).collect()),
            Self::Map(items) => Value::Object(
                items
                    .iter()
                    .map(|(key, value)| (key.py_str(), value.to_json()))
                    .collect(),
            ),
        }
    }

    fn key_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Str(a), Self::Str(b)) => a == b,
            (Self::Str(_), _) | (_, Self::Str(_)) => false,
            _ => py_eq(&self.to_json(), &other.to_json()),
        }
    }
}

/// 旧分类配置读取失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LegacyYamlError(pub String);

/// 读取 `category.yaml` 文本（Python `ruamel.yaml.YAML(typ="safe")`，YAML 1.2）：空文档为空映射，
/// 顶层必须是映射，重复键与不可哈希键报错。
pub fn load_legacy_yaml(text: &str) -> Result<PyValue, LegacyYamlError> {
    let mut builder = Builder::default();
    let mut parser = Parser::new_from_str(text);
    parser
        .load(&mut builder, false)
        .map_err(|error| LegacyYamlError(error.to_string()))?;
    if let Some(error) = builder.error {
        return Err(LegacyYamlError(error));
    }
    match builder.root {
        None | Some(PyValue::None) => Ok(PyValue::Map(Vec::new())),
        Some(value @ PyValue::Map(_)) => Ok(value),
        Some(_) => Err(LegacyYamlError("category.yaml 顶层必须是映射".into())),
    }
}

enum Frame {
    List(Vec<PyValue>, usize),
    Map(Vec<(PyValue, PyValue)>, Option<PyValue>, usize),
}

#[derive(Default)]
struct Builder {
    stack: Vec<Frame>,
    anchors: std::collections::HashMap<usize, PyValue>,
    root: Option<PyValue>,
    error: Option<String>,
}

impl Builder {
    fn push_value(&mut self, value: PyValue, anchor: usize) {
        if anchor > 0 {
            self.anchors.insert(anchor, value.clone());
        }
        match self.stack.last_mut() {
            None => {
                if self.root.is_none() {
                    self.root = Some(value);
                }
            }
            Some(Frame::List(items, _)) => items.push(value),
            Some(Frame::Map(items, pending, _)) => match pending.take() {
                None => {
                    if matches!(value, PyValue::List(_) | PyValue::Map(_)) {
                        self.error
                            .get_or_insert_with(|| "found unhashable key".into());
                    }
                    *pending = Some(value);
                }
                Some(key) => {
                    if items.iter().any(|(existing, _)| existing.key_eq(&key)) {
                        self.error.get_or_insert_with(|| {
                            format!("found duplicate key \"{}\"", key.py_str())
                        });
                    } else {
                        items.push((key, value));
                    }
                }
            },
        }
    }
}

impl MarkedEventReceiver for Builder {
    fn on_event(&mut self, event: Event, _mark: Marker) {
        match event {
            Event::Scalar(text, style, anchor, tag) => {
                let explicit_str = tag.as_ref().is_some_and(|t| {
                    (t.handle == "!!" || t.handle == "tag:yaml.org,2002:") && t.suffix == "str"
                });
                let value = if style == TScalarStyle::Plain && !explicit_str {
                    resolve_plain(&text)
                } else {
                    PyValue::Str(text)
                };
                self.push_value(value, anchor);
            }
            Event::SequenceStart(anchor, _) => self.stack.push(Frame::List(Vec::new(), anchor)),
            Event::MappingStart(anchor, _) => {
                self.stack.push(Frame::Map(Vec::new(), None, anchor));
            }
            Event::SequenceEnd | Event::MappingEnd => {
                let (value, anchor) = match self.stack.pop() {
                    Some(Frame::List(items, anchor)) => (PyValue::List(items), anchor),
                    Some(Frame::Map(items, _, anchor)) => (PyValue::Map(items), anchor),
                    None => return,
                };
                self.push_value(value, anchor);
            }
            Event::Alias(anchor) => {
                let value = self.anchors.get(&anchor).cloned().unwrap_or(PyValue::None);
                self.push_value(value, 0);
            }
            _ => {}
        }
    }
}

/// YAML 1.2 核心 schema 的纯量解析（与 ruamel 的 1.2 解析器一致的常见写法）。
fn resolve_plain(text: &str) -> PyValue {
    static INT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:[-+]?0b[01_]+|[-+]?0o[0-7_]+|[-+]?[0-9][0-9_]*|[-+]?0x[0-9a-fA-F_]+)$")
            .expect("合法正则")
    });
    static FLOAT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^(?:[-+]?[0-9][0-9_]*\.[0-9_]*(?:[eE][-+]?[0-9]+)?|[-+]?[0-9][0-9_]*[eE][-+]?[0-9]+|\.[0-9_]+(?:[eE][-+][0-9]+)?)$",
        )
        .expect("合法正则")
    });
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return PyValue::None,
        "true" | "True" | "TRUE" => return PyValue::Bool(true),
        "false" | "False" | "FALSE" => return PyValue::Bool(false),
        ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF" => {
            return PyValue::Float(f64::INFINITY);
        }
        "-.inf" | "-.Inf" | "-.INF" => return PyValue::Float(f64::NEG_INFINITY),
        ".nan" | ".NaN" | ".NAN" => return PyValue::Float(f64::NAN),
        _ => {}
    }
    if INT.is_match(text) {
        let cleaned = text.replace('_', "");
        let (negative, body) = match cleaned.as_bytes().first() {
            Some(b'-') => (true, &cleaned[1..]),
            Some(b'+') => (false, &cleaned[1..]),
            _ => (false, cleaned.as_str()),
        };
        let parsed = if let Some(hex) = body.strip_prefix("0x") {
            i64::from_str_radix(hex, 16).ok()
        } else if let Some(oct) = body.strip_prefix("0o") {
            i64::from_str_radix(oct, 8).ok()
        } else if let Some(bin) = body.strip_prefix("0b") {
            i64::from_str_radix(bin, 2).ok()
        } else {
            body.parse::<i64>().ok()
        };
        if let Some(number) = parsed {
            return PyValue::Int(if negative { -number } else { number });
        }
    }
    if FLOAT.is_match(text)
        && let Ok(number) = text.replace('_', "").parse::<f64>()
    {
        return PyValue::Float(number);
    }
    PyValue::Str(text.to_owned())
}

fn map_get<'a>(items: &'a [(PyValue, PyValue)], key: &str) -> Option<&'a PyValue> {
    items
        .iter()
        .find(|(k, _)| matches!(k, PyValue::Str(text) if text == key))
        .map(|(_, v)| v)
}

// ---------------------------------------------------------------------------
// 迁移
// ---------------------------------------------------------------------------

/// 迁移结果（`LegacyClassificationMigrationResult`）。
#[derive(Debug, Clone, PartialEq)]
pub struct Migration {
    /// 候选策略（revision 1）。
    pub policy: Policy,
    /// 为保留旧规则语义生成的扩展字段定义。
    pub extra_fields: Vec<FieldDefinition>,
    /// 迁移诊断。
    pub issues: Vec<Issue>,
}

impl Migration {
    /// 是否没有阻止自动发布的错误。
    #[must_use]
    pub fn valid(&self) -> bool {
        !self.issues.iter().any(Issue::is_error)
    }
}

#[derive(Default)]
struct Context {
    field_media_types: IndexMap<String, Vec<String>>,
    field_aliases: IndexMap<String, IndexMap<String, String>>,
    diagnostics: Vec<Issue>,
}

impl Context {
    fn add(&mut self, severity: &str, code: &str, message: String, path: &[String]) {
        self.diagnostics.push(Issue::new(
            severity,
            code,
            message,
            path.iter().map(|p| Value::String(p.clone())).collect(),
        ));
    }

    fn error_count(&self) -> usize {
        self.diagnostics.iter().filter(|i| i.is_error()).count()
    }

    fn register_extension_field(&mut self, field_name: &str, media_type: &str) -> String {
        let field_id = format!("{EXTENSION_PREFIX}{field_name}");
        let media_types = self.field_media_types.entry(field_id.clone()).or_default();
        if !media_types.iter().any(|mt| mt == media_type) {
            media_types.push(media_type.to_owned());
        }
        field_id
    }

    fn register_aliases<'a>(
        &mut self,
        field_id: &str,
        values: impl IntoIterator<Item = &'a String>,
    ) {
        let aliases = self.field_aliases.entry(field_id.to_owned()).or_default();
        for value in values {
            let normalized = upper(value);
            if *value != normalized {
                aliases.insert(value.clone(), normalized);
            }
        }
    }

    fn register_standard_aliases<'a>(
        &mut self,
        field_id: &str,
        values: impl IntoIterator<Item = &'a String>,
        canonicalizer: Option<fn(&str) -> String>,
    ) {
        let aliases = self.field_aliases.entry(field_id.to_owned()).or_default();
        for value in values {
            let canonical = canonicalizer.map_or_else(|| casefold(value), |f| f(value));
            for alias in [value.clone(), upper(value), capitalize(value)] {
                if alias != canonical {
                    aliases.insert(alias, canonical.clone());
                }
            }
        }
    }

    fn field_definitions(&self) -> Vec<FieldDefinition> {
        self.field_media_types
            .iter()
            .map(|(field_id, media_types)| legacy_field_definition(field_id, media_types))
            .collect()
    }
}

/// `_legacy_field_definition`：不出现在新规则选择器中的旧 TMDB 字段。
fn legacy_field_definition(field_id: &str, media_types: &[String]) -> FieldDefinition {
    let field_name = field_id.strip_prefix(EXTENSION_PREFIX).unwrap_or(field_id);
    let presentation = match field_name {
        "genre_ids" => Some(("风格（旧规则）", "media.genre_keys")),
        "origin_country" => Some(("原产国家/地区（旧规则）", "media.countries")),
        _ => None,
    };
    let label = presentation.map_or_else(|| format!("TMDB {field_name}"), |p| p.0.to_owned());
    let hint = presentation.map_or_else(String::new, |p| {
        format!("；新增条件请使用{}", p.0.replace("（旧规则）", ""))
    });
    let options: Vec<FieldOption> = if field_name == "origin_country" {
        from_normalized(VOCABULARY.country_options.clone())
    } else {
        Vec::new()
    };
    FieldDefinition {
        id: field_id.to_owned(),
        label,
        group: "旧规则".into(),
        description: Some(format!("从旧分类配置迁移，保留原有匹配方式{hint}")),
        value_type: "string_list".into(),
        operators: ["contains_any", "contains_none", "exists", "not_exists"]
            .map(String::from)
            .to_vec(),
        media_types: media_types.to_vec(),
        options,
        source_options: IndexMap::new(),
        allow_custom_values: true,
        source_support: IndexMap::from([(TMDB_SOURCE.to_owned(), "extension".to_owned())]),
        selectable: false,
        replacement_field: presentation.map(|p| p.1.to_owned()),
    }
}

/// 同向值集合。
struct Token {
    negative: bool,
    values: Vec<String>,
}

/// `_parse_legacy_tokens`：逗号分隔、数字区间展开，同向值合并。
fn parse_tokens(value: &str) -> (Vec<Token>, bool) {
    let raw: Vec<&str> = value.split(',').filter(|item| !item.is_empty()).collect();
    let mut requires_exists = raw.is_empty();
    let mut by_sign: IndexMap<bool, Vec<String>> = IndexMap::new();
    for token in raw {
        let expanded = expand_token(token);
        if expanded.is_empty() {
            requires_exists = true;
            continue;
        }
        for item in expanded {
            let (negative, plain) = match item.strip_prefix('!') {
                Some(rest) => (true, rest.to_owned()),
                None => (false, item),
            };
            by_sign.entry(negative).or_default().push(plain);
        }
    }
    let tokens = by_sign
        .into_iter()
        .map(|(negative, values)| Token { negative, values })
        .collect();
    (tokens, requires_exists)
}

/// `_expand_legacy_token` / `_legacy_expected_values` 的区间展开。
fn expand_token(value: &str) -> Vec<String> {
    let Some((begin, end)) = value.split_once('-') else {
        return vec![value.to_owned()];
    };
    let (prefix, begin) = match begin.strip_prefix('!') {
        Some(rest) => ("!", rest),
        None => ("", begin),
    };
    if is_digits(begin)
        && is_digits(end)
        && let (Ok(start), Ok(stop)) = (begin.parse::<i64>(), end.parse::<i64>())
    {
        return (start..=stop).map(|n| format!("{prefix}{n}")).collect();
    }
    vec![format!("{prefix}{begin}"), format!("{prefix}{end}")]
}

fn cond(field: &str, operator: &str, value: Value) -> Node {
    Node::Condition(Condition::new(field, operator, value))
}

fn strings(values: &[String]) -> Value {
    Value::Array(values.iter().map(|v| Value::String(v.clone())).collect())
}

/// `_all_or_single`：合并相邻 `all` 组，单节点不加组。
fn all_or_single(nodes: Vec<Node>) -> Node {
    let mut flattened = Vec::new();
    for node in nodes {
        match node {
            Node::Group(Group {
                all: Some(children),
                ..
            }) => flattened.extend(children),
            other => flattened.push(other),
        }
    }
    if flattened.len() == 1 {
        return flattened.remove(0);
    }
    Node::Group(Group::all(flattened))
}

/// `_any_or_single`。
fn any_or_single(nodes: Vec<Node>) -> Node {
    let mut flattened = Vec::new();
    for node in nodes {
        match node {
            Node::Group(Group {
                any: Some(children),
                ..
            }) => flattened.extend(children),
            other => flattened.push(other),
        }
    }
    if flattened.len() == 1 {
        return flattened.remove(0);
    }
    Node::Group(Group::any(flattened))
}

fn exists(field: &str) -> Node {
    cond(field, "exists", Value::Null)
}

/// 正项 `contains_any` 取或、负项 `contains_none` 逐组排除。
fn list_condition(field_id: &str, tokens: &[Token], requires_exists: bool) -> Node {
    let positives: Vec<Node> = tokens
        .iter()
        .filter(|t| !t.negative)
        .map(|t| cond(field_id, "contains_any", strings(&t.values)))
        .collect();
    let mut nodes = Vec::new();
    if !positives.is_empty() {
        nodes.push(any_or_single(positives));
    }
    nodes.extend(
        tokens
            .iter()
            .filter(|t| t.negative)
            .map(|t| cond(field_id, "contains_none", strings(&t.values))),
    );
    if nodes.is_empty() && requires_exists {
        return exists(field_id);
    }
    all_or_single(nodes)
}

fn tmdb_identity_condition() -> Node {
    cond("identity.media_source", "equals", Value::from(TMDB_SOURCE))
}

fn retained_output(category_id: &str, archived: bool) -> (&'static str, Target) {
    if archived {
        (
            "label",
            Target {
                category_id: None,
                labels: vec![format!("{ARCHIVED_LABEL_PREFIX}{category_id}")],
            },
        )
    } else {
        (
            "category",
            Target {
                category_id: Some(category_id.to_owned()),
                labels: Vec::new(),
            },
        )
    }
}

fn stable_category_id(media_key: &str, name: &str) -> String {
    let digest = Sha256::digest(format!("{media_key}\0{name}").as_bytes());
    let hex = crate::pyval::hex(&digest);
    format!("legacy.{media_key}.{}", &hex[..16])
}

#[allow(clippy::too_many_arguments)]
fn rule(
    id: String,
    name: &str,
    kind: &str,
    enabled: bool,
    priority: usize,
    media_type: &str,
    sources: Vec<String>,
    when: Node,
    target: Target,
) -> Rule {
    Rule {
        id,
        name: name.to_owned(),
        kind: kind.to_owned(),
        enabled,
        priority: i64::try_from(priority).unwrap_or(i64::MAX),
        media_types: vec![media_type.to_owned()],
        sources,
        when,
        target,
    }
}

fn placeholder_rule(
    category_id: &str,
    name: &str,
    media_type: &str,
    priority: usize,
    archived: bool,
) -> Rule {
    let (kind, target) = retained_output(category_id, archived);
    rule(
        format!("{category_id}.rule"),
        name,
        kind,
        false,
        priority,
        media_type,
        vec![TMDB_SOURCE.into()],
        tmdb_identity_condition(),
        target,
    )
}

fn is_invalid_segment(segment: &str) -> bool {
    segment.is_empty()
        || segment == "."
        || segment == ".."
        || segment != py_strip(segment)
        || segment.ends_with(['.', ' '])
        || segment
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*') || (c as u32) < 32)
}

/// `migrate_legacy_category_config`：把旧配置映射转换为新版策略草稿。
pub fn migrate(root: &PyValue) -> Result<Migration, LegacyYamlError> {
    let empty = Vec::new();
    let items = match root {
        PyValue::Map(items) => items,
        _ => &empty,
    };
    let mut context = Context::default();
    for (key, _) in items {
        if !matches!(key, PyValue::Str(k) if k == "movie" || k == "tv") {
            let key = key.py_str();
            context.add(
                "error",
                "unsupported_legacy_media_type",
                format!("旧分类配置一级键 {key} 不受支持"),
                std::slice::from_ref(&key),
            );
        }
    }
    let mut categories: Vec<Category> = Vec::new();
    let mut rules: Vec<Rule> = Vec::new();
    let mut fallbacks: IndexMap<String, String> = COMMON_FALLBACKS
        .iter()
        .map(|(mt, id)| ((*mt).to_owned(), (*id).to_owned()))
        .collect();
    for (key, media_type) in MEDIA_KEYS {
        migrate_media(
            key,
            media_type,
            map_get(items, key),
            &mut categories,
            &mut rules,
            &mut fallbacks,
            &mut context,
        );
    }
    let common = common_fallback_categories(&categories, &fallbacks);
    categories.extend(common);
    let aliases: Map<String, Value> = context
        .field_aliases
        .iter()
        .filter(|(_, aliases)| !aliases.is_empty())
        .map(|(field, aliases)| {
            (
                field.clone(),
                serde_json::to_value(aliases).unwrap_or_default(),
            )
        })
        .collect();
    let payload = json!({
        "schema_version": 2,
        "revision": 1,
        "mode": "first_match",
        "categories": serde_json::to_value(&categories).unwrap_or_default(),
        "rules": serde_json::to_value(&rules).unwrap_or_default(),
        "fallbacks": fallbacks,
        "field_aliases": aliases,
    });
    let policy = Policy::parse(&payload).map_err(|errors| {
        LegacyYamlError(format!(
            "旧分类配置迁移生成的策略结构无效：{}",
            errors.first().map_or("", |e| e.msg.as_str())
        ))
    })?;
    Ok(Migration {
        policy,
        extra_fields: context.field_definitions(),
        issues: context.diagnostics,
    })
}

#[allow(clippy::too_many_lines)]
fn migrate_media(
    key: &str,
    media_type: &str,
    raw: Option<&PyValue>,
    categories: &mut Vec<Category>,
    rules: &mut Vec<Rule>,
    fallbacks: &mut IndexMap<String, String>,
    context: &mut Context,
) {
    let entries = match raw {
        None | Some(PyValue::None) => return,
        Some(PyValue::Map(entries)) => entries,
        Some(_) => {
            context.add(
                "error",
                "invalid_legacy_category_map",
                format!("旧分类配置 {key} 必须是分类名称映射"),
                &[key.to_owned()],
            );
            return;
        }
    };
    let mut fallback_seen = false;
    for (index, (raw_name, raw_rule)) in entries.iter().enumerate() {
        let name = raw_name.py_str();
        let base_path = vec![key.to_owned(), name.clone()];
        let category_id = stable_category_id(key, &name);
        let unreachable = fallback_seen;
        let path: Vec<String> = name.split('/').map(str::to_owned).collect();
        let invalid_name = !matches!(raw_name, PyValue::Str(_))
            || name.is_empty()
            || name != py_strip(&name)
            || path.iter().any(|segment| is_invalid_segment(segment));
        if invalid_name {
            context.add(
                "error",
                "invalid_legacy_category_name",
                format!("分类名称 {} 不能安全投影为目录路径", str_repr(&name)),
                &base_path,
            );
        }
        categories.push(Category {
            id: category_id.clone(),
            media_type: media_type.to_owned(),
            name: name.clone(),
            path,
            enabled: !unreachable,
            labels: Vec::new(),
        });
        if unreachable {
            context.add(
                "warning",
                "unreachable_legacy_category",
                format!("分类 {name} 位于首个空兜底之后，按旧顺序永远不可达，已保留并禁用"),
                &base_path,
            );
        }
        let mapping = match raw_rule {
            PyValue::Map(items) => Some(items),
            _ => None,
        };
        let is_fallback = !raw_rule.truthy()
            || mapping.is_some_and(|items| items.iter().all(|(_, v)| !v.truthy()));
        if is_fallback {
            if !fallback_seen {
                fallbacks.insert(media_type.to_owned(), category_id.clone());
                fallback_seen = true;
            }
            if let Some(items) = mapping {
                let rule = fallback_metadata_rule(
                    &category_id,
                    &name,
                    media_type,
                    rules.len(),
                    items,
                    &base_path,
                    unreachable,
                    context,
                );
                rules.push(rule);
            } else if unreachable {
                rules.push(placeholder_rule(
                    &category_id,
                    &name,
                    media_type,
                    rules.len(),
                    true,
                ));
            }
            continue;
        }
        let Some(items) = mapping else {
            context.add(
                "error",
                "invalid_legacy_category_rule",
                format!("分类 {name} 的规则必须是字段映射或空值"),
                &base_path,
            );
            rules.push(placeholder_rule(
                &category_id,
                &name,
                media_type,
                rules.len(),
                unreachable,
            ));
            continue;
        };
        let mut nodes = Vec::new();
        let mut has_error = false;
        for (raw_field, raw_value) in items {
            if !raw_value.truthy() {
                continue;
            }
            let mut field_path = base_path.clone();
            field_path.push(raw_field.py_str());
            let before = context.error_count();
            let node = migrate_field(raw_field, raw_value, media_type, &field_path, context);
            has_error = has_error || context.error_count() > before;
            if let Some(node) = node {
                nodes.push(node);
            }
        }
        if nodes.is_empty() {
            nodes.push(tmdb_identity_condition());
            has_error = true;
        }
        let (kind, target) = retained_output(&category_id, unreachable);
        let uses_extension = nodes
            .iter()
            .flat_map(Node::field_ids)
            .any(|field| field.starts_with(EXTENSION_PREFIX));
        let sources = if uses_extension {
            vec![TMDB_SOURCE.to_owned()]
        } else {
            Vec::new()
        };
        rules.push(rule(
            format!("{category_id}.rule"),
            &name,
            kind,
            !unreachable && !has_error,
            index,
            media_type,
            sources,
            all_or_single(nodes),
            target,
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn fallback_metadata_rule(
    category_id: &str,
    name: &str,
    media_type: &str,
    priority: usize,
    items: &[(PyValue, PyValue)],
    path: &[String],
    archived: bool,
    context: &mut Context,
) -> Rule {
    let mut nodes = Vec::new();
    for (raw_field, _) in items {
        let mut field_path = path.to_vec();
        field_path.push(raw_field.py_str());
        match raw_field {
            PyValue::Str(field) if SAFE_FIELD_SEGMENT.is_match(field) => {
                let field_id = context.register_extension_field(field, media_type);
                nodes.push(cond(&field_id, "not_exists", Value::Null));
            }
            other => context.add(
                "error",
                "invalid_legacy_field",
                format!("旧字段 {} 不是安全的小写 TMDB 一级字段段", other.py_str()),
                &field_path,
            ),
        }
    }
    let (kind, target) = retained_output(category_id, archived);
    let when = if nodes.is_empty() {
        tmdb_identity_condition()
    } else {
        all_or_single(nodes)
    };
    rule(
        format!("{category_id}.fallback"),
        name,
        kind,
        false,
        priority,
        media_type,
        vec![TMDB_SOURCE.into()],
        when,
        target,
    )
}

fn migrate_field(
    raw_field: &PyValue,
    raw_value: &PyValue,
    media_type: &str,
    path: &[String],
    context: &mut Context,
) -> Option<Node> {
    let field = match raw_field {
        PyValue::Str(field) if SAFE_FIELD_SEGMENT.is_match(field) => field.as_str(),
        other => {
            context.add(
                "error",
                "invalid_legacy_field",
                format!("旧字段 {} 不是安全的小写 TMDB 一级字段段", other.py_str()),
                path,
            );
            return None;
        }
    };
    let PyValue::Str(value) = raw_value else {
        context.add(
            "error",
            "unsupported_legacy_value",
            format!("旧字段 {field} 的值必须是逗号分隔字符串"),
            path,
        );
        return None;
    };
    let (tokens, requires_exists) = parse_tokens(value);
    Some(match field {
        "genre_ids" => genre_condition(&tokens, requires_exists, media_type, context),
        "original_language" => {
            standard_string_condition("media.language", &tokens, requires_exists, context)
        }
        "origin_country" | "production_countries" => {
            country_condition(&tokens, requires_exists, context)
        }
        "release_year" => numeric_condition(
            "media.year",
            "release_year",
            &tokens,
            requires_exists,
            media_type,
            context,
        ),
        "runtime" => numeric_condition(
            "media.runtime",
            "runtime",
            &tokens,
            requires_exists,
            media_type,
            context,
        ),
        "adult" => boolean_condition(&tokens, requires_exists, media_type, context),
        other => {
            let field_id = context.register_extension_field(other, media_type);
            context.register_aliases(&field_id, tokens.iter().flat_map(|t| &t.values));
            list_condition(&field_id, &tokens, requires_exists)
        }
    })
}

fn standard_string_condition(
    field_id: &str,
    tokens: &[Token],
    requires_exists: bool,
    context: &mut Context,
) -> Node {
    context.register_standard_aliases(field_id, tokens.iter().flat_map(|t| &t.values), None);
    let folded = |t: &Token| {
        Value::Array(
            t.values
                .iter()
                .map(|v| Value::String(casefold(v)))
                .collect(),
        )
    };
    let mut nodes: Vec<Node> = tokens
        .iter()
        .filter(|t| !t.negative)
        .map(|t| cond(field_id, "in", folded(t)))
        .collect();
    nodes.extend(
        tokens
            .iter()
            .filter(|t| t.negative)
            .map(|t| cond(field_id, "not_in", folded(t))),
    );
    if nodes.is_empty() && requires_exists {
        return exists(field_id);
    }
    all_or_single(nodes)
}

/// `_standard_country_code`。
fn standard_country_code(value: &str) -> String {
    let normalized = py_strip(value);
    if normalized.chars().count() == 2 && normalized.chars().all(|c| c.is_ascii_alphabetic()) {
        return normalized.to_ascii_uppercase();
    }
    VOCABULARY
        .country_code_aliases
        .get(&casefold(normalized))
        .cloned()
        .unwrap_or_else(|| upper(normalized))
}

fn country_condition(tokens: &[Token], requires_exists: bool, context: &mut Context) -> Node {
    const FIELD: &str = "media.countries";
    context.register_standard_aliases(
        FIELD,
        tokens.iter().flat_map(|t| &t.values),
        Some(standard_country_code),
    );
    let codes = |t: &Token| {
        Value::Array(
            t.values
                .iter()
                .map(|v| Value::String(standard_country_code(v)))
                .collect(),
        )
    };
    let mut nodes: Vec<Node> = tokens
        .iter()
        .filter(|t| !t.negative)
        .map(|t| cond(FIELD, "contains_any", codes(t)))
        .collect();
    nodes.extend(
        tokens
            .iter()
            .filter(|t| t.negative)
            .map(|t| cond(FIELD, "contains_none", codes(t))),
    );
    if nodes.is_empty() && requires_exists {
        return exists(FIELD);
    }
    all_or_single(nodes)
}

fn combine(
    positive: Vec<Node>,
    negative: Vec<Node>,
    requires_exists: bool,
    extension: Option<&str>,
    field_id: &str,
) -> Node {
    let mut nodes = Vec::new();
    if !positive.is_empty() {
        nodes.push(any_or_single(positive));
    }
    nodes.extend(negative);
    if nodes.is_empty() && requires_exists {
        return exists(extension.unwrap_or(field_id));
    }
    all_or_single(nodes)
}

fn numeric_condition(
    field_id: &str,
    extension_field: &str,
    tokens: &[Token],
    requires_exists: bool,
    media_type: &str,
    context: &mut Context,
) -> Node {
    let mut positive = Vec::new();
    let mut negative = Vec::new();
    let mut extension_id: Option<String> = None;
    for token in tokens {
        let mut numeric = Vec::new();
        let mut unknown = Vec::new();
        for value in &token.values {
            match value.parse::<i64>() {
                Ok(number) if is_digits(value) => numeric.push(Value::from(number)),
                _ => unknown.push(value.clone()),
            }
        }
        let mut token_nodes = Vec::new();
        if !numeric.is_empty() {
            let operator = if token.negative { "not_in" } else { "in" };
            token_nodes.push(cond(field_id, operator, Value::Array(numeric)));
        }
        if !unknown.is_empty() {
            let id = extension_id
                .get_or_insert_with(|| {
                    context.register_extension_field(extension_field, media_type)
                })
                .clone();
            context.register_aliases(&id, &unknown);
            let operator = if token.negative {
                "contains_none"
            } else {
                "contains_any"
            };
            token_nodes.push(cond(&id, operator, strings(&unknown)));
        }
        if token_nodes.is_empty() {
            continue;
        }
        if token.negative {
            negative.extend(token_nodes);
        } else {
            positive.push(any_or_single(token_nodes));
        }
    }
    combine(
        positive,
        negative,
        requires_exists,
        extension_id.as_deref(),
        field_id,
    )
}

fn boolean_condition(
    tokens: &[Token],
    requires_exists: bool,
    media_type: &str,
    context: &mut Context,
) -> Node {
    let mut positive = Vec::new();
    let mut negative = Vec::new();
    let mut extension_id: Option<String> = None;
    for token in tokens {
        let mut nodes = Vec::new();
        let mut unknown = Vec::new();
        for value in &token.values {
            let normalized = casefold(value);
            let truth = match normalized.as_str() {
                "true" | "1" | "yes" => Some(true),
                "false" | "0" | "no" => Some(false),
                _ => None,
            };
            match truth {
                Some(is_true) => {
                    let is_true = is_true != token.negative;
                    let operator = if is_true { "is_true" } else { "is_false" };
                    nodes.push(cond("media.adult", operator, Value::Null));
                }
                None => unknown.push(value.clone()),
            }
        }
        if !unknown.is_empty() {
            let id = extension_id
                .get_or_insert_with(|| context.register_extension_field("adult", media_type))
                .clone();
            context.register_aliases(&id, &unknown);
            let operator = if token.negative {
                "contains_none"
            } else {
                "contains_any"
            };
            nodes.push(cond(&id, operator, strings(&unknown)));
        }
        if nodes.is_empty() {
            continue;
        }
        if token.negative {
            negative.extend(nodes);
        } else {
            positive.push(any_or_single(nodes));
        }
    }
    combine(
        positive,
        negative,
        requires_exists,
        extension_id.as_deref(),
        "media.adult",
    )
}

fn genre_condition(
    tokens: &[Token],
    requires_exists: bool,
    media_type: &str,
    context: &mut Context,
) -> Node {
    let keys = &VOCABULARY.tmdb_genre_keys;
    if tokens
        .iter()
        .flat_map(|t| &t.values)
        .any(|value| !keys.contains_key(&upper(value)))
    {
        let id = context.register_extension_field("genre_ids", media_type);
        context.register_aliases(&id, tokens.iter().flat_map(|t| &t.values));
        return list_condition(&id, tokens, requires_exists);
    }
    let mut positive = Vec::new();
    let mut negative = Vec::new();
    for token in tokens {
        let mut known: Vec<String> = Vec::new();
        for value in &token.values {
            if let Some(key) = keys.get(&upper(value))
                && !known.contains(key)
            {
                known.push(key.clone());
            }
        }
        if known.is_empty() {
            continue;
        }
        let operator = if token.negative {
            "contains_none"
        } else {
            "contains_any"
        };
        let node = cond("media.genre_keys", operator, strings(&known));
        if token.negative {
            negative.push(node);
        } else {
            positive.push(any_or_single(vec![node]));
        }
    }
    combine(
        positive,
        negative,
        requires_exists,
        None,
        "media.genre_keys",
    )
}

fn common_fallback_categories(
    legacy: &[Category],
    fallbacks: &IndexMap<String, String>,
) -> Vec<Category> {
    let mut out = Vec::new();
    for (media_type, category_id) in COMMON_FALLBACKS {
        if fallbacks.get(media_type).map(String::as_str) != Some(category_id) {
            continue;
        }
        let mut path = vec!["未分类".to_owned()];
        if legacy
            .iter()
            .any(|c| c.media_type == media_type && c.path == path)
        {
            path.push("通用".into());
        }
        out.push(Category {
            id: category_id.to_owned(),
            media_type: media_type.to_owned(),
            name: "未分类".into(),
            path,
            enabled: true,
            labels: Vec::new(),
        });
    }
    out
}

/// `legacy_extension_fields_from_policy`：按策略条件与别名重建旧 TMDB 扩展字段定义。
#[must_use]
pub fn extension_fields_from_policy(policy: &Policy) -> Vec<FieldDefinition> {
    let mut context = Context::default();
    for rule in &policy.rules {
        for field_id in rule.when.field_ids() {
            let Some(name) = field_id.strip_prefix(EXTENSION_PREFIX) else {
                continue;
            };
            if !SAFE_FIELD_SEGMENT.is_match(name) {
                continue;
            }
            for media_type in &rule.media_types {
                context.register_extension_field(name, media_type);
            }
        }
    }
    for field_id in policy.field_aliases.keys() {
        if context.field_media_types.contains_key(field_id) {
            continue;
        }
        let Some(name) = field_id.strip_prefix(EXTENSION_PREFIX) else {
            continue;
        };
        if !SAFE_FIELD_SEGMENT.is_match(name) {
            continue;
        }
        for (_, media_type) in MEDIA_KEYS {
            context.register_extension_field(name, media_type);
        }
    }
    context.field_definitions()
}

// ---------------------------------------------------------------------------
// 旧配置快照与投影
// ---------------------------------------------------------------------------

/// 空的旧配置（`CategoryConfig()`）。
#[must_use]
pub fn empty_config() -> Value {
    json!({"movie": {}, "tv": {}})
}

/// `_legacy_config_snapshot`：按 `CategoryConfig` 结构校验旧配置，任一处不符时为空配置。
#[must_use]
pub fn config_snapshot(root: &PyValue) -> Value {
    let PyValue::Map(items) = root else {
        return empty_config();
    };
    let mut out = Map::new();
    for (key, _) in MEDIA_KEYS {
        let value = match map_get(items, key) {
            None => Value::Object(Map::new()),
            Some(PyValue::None) => Value::Null,
            Some(PyValue::Map(entries)) => {
                let mut categories = Map::new();
                for (name, rule) in entries {
                    let PyValue::Str(name) = name else {
                        return empty_config();
                    };
                    let rule = match rule {
                        PyValue::None => Value::Null,
                        PyValue::Map(fields) => match snapshot_rule(fields) {
                            Some(rule) => rule,
                            None => return empty_config(),
                        },
                        _ => return empty_config(),
                    };
                    categories.insert(name.clone(), rule);
                }
                Value::Object(categories)
            }
            Some(_) => return empty_config(),
        };
        out.insert(key.to_owned(), value);
    }
    Value::Object(out)
}

fn snapshot_rule(fields: &[(PyValue, PyValue)]) -> Option<Value> {
    let mut out = Map::new();
    for name in RULE_FIELDS {
        let value = match map_get(fields, name) {
            None | Some(PyValue::None) => Value::Null,
            Some(PyValue::Str(text)) => Value::String(text.clone()),
            Some(_) => return None,
        };
        out.insert(name.to_owned(), value);
    }
    for (key, value) in fields {
        let key = key.py_str();
        if !RULE_FIELDS.contains(&key.as_str()) {
            out.insert(key, value.to_json());
        }
    }
    Some(Value::Object(out))
}

/// `CategoryRule.model_validate(raw)` 的输出形式（声明字段在前，其余追加）。
fn category_rule(raw: &IndexMap<String, Value>) -> Value {
    let mut out = Map::new();
    for name in RULE_FIELDS {
        out.insert(
            name.to_owned(),
            raw.get(name).cloned().unwrap_or(Value::Null),
        );
    }
    for (key, value) in raw {
        if !RULE_FIELDS.contains(&key.as_str()) {
            out.insert(key.clone(), value.clone());
        }
    }
    Value::Object(out)
}

/// 旧格式投影（`LegacyCategoryProjectionResult`）。
#[derive(Debug, Clone, PartialEq)]
pub struct Projection {
    /// `CategoryConfig` 的 JSON 形式。
    pub config: Value,
    /// 不能无损投影的说明。
    pub diagnostics: Vec<Issue>,
}

fn warning(code: &str, message: String, path: Vec<Value>) -> Issue {
    Issue::new("warning", code, message, path)
}

/// `project_policy_to_legacy_category_projection`：把迁移生成的分类与规则投影回旧格式。
#[must_use]
pub fn project(policy: &Policy) -> Projection {
    let mut diagnostics = Vec::new();
    let mut rules_by_category: IndexMap<&str, &Rule> = IndexMap::new();
    for rule in &policy.rules {
        let category_id = rule
            .target
            .category_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .or_else(|| archived_category_id(rule));
        if let Some(id) = category_id.filter(|id| id.starts_with("legacy.")) {
            rules_by_category.entry(id).or_insert(rule);
        }
    }
    let mut projected: IndexMap<&str, Map<String, Value>> =
        IndexMap::from([("movie", Map::new()), ("tv", Map::new())]);
    for (index, category) in policy.categories.iter().enumerate() {
        let Some(key) = media_key(&category.media_type) else {
            continue;
        };
        if !category.id.starts_with(&format!("legacy.{key}.")) {
            continue;
        }
        let target = projected.entry(key).or_default();
        let rule = rules_by_category.get(category.id.as_str()).copied();
        if policy.fallbacks.get(&category.media_type) == Some(&category.id) {
            let value = match rule.filter(|r| r.id.ends_with(".fallback")) {
                Some(rule) => category_rule(&fallback_metadata(rule)),
                None => Value::Null,
            };
            target.insert(category.name.clone(), value);
            continue;
        }
        let Some(rule) = rule else {
            diagnostics.push(warning(
                "missing_legacy_category_rule",
                format!("分类 {} 没有可投影的 TMDB 分类规则", category.name),
                vec![Value::from("categories"), Value::from(index)],
            ));
            target.insert(category.name.clone(), Value::Null);
            continue;
        };
        if is_placeholder(rule) {
            target.insert(category.name.clone(), Value::Null);
            continue;
        }
        let raw = project_rule(rule, policy, &mut diagnostics);
        target.insert(category.name.clone(), category_rule(&raw));
    }
    let mut config = Map::new();
    for (key, value) in projected {
        config.insert(key.to_owned(), Value::Object(value));
    }
    Projection {
        config: Value::Object(config),
        diagnostics,
    }
}

fn archived_category_id(rule: &Rule) -> Option<&str> {
    if rule.enabled || rule.kind != "label" {
        return None;
    }
    rule.target
        .labels
        .iter()
        .find_map(|label| label.strip_prefix(ARCHIVED_LABEL_PREFIX))
}

fn is_placeholder(rule: &Rule) -> bool {
    !rule.enabled
        && matches!(&rule.when, Node::Condition(c)
            if c.field == "identity.media_source" && c.operator == "equals" && c.value == TMDB_SOURCE)
}

fn fallback_metadata(rule: &Rule) -> IndexMap<String, Value> {
    rule.when
        .leaves()
        .into_iter()
        .filter(|c| c.operator == "not_exists")
        .filter_map(|c| c.field.strip_prefix(EXTENSION_PREFIX))
        .map(|name| (name.to_owned(), Value::Null))
        .collect()
}

fn project_rule(
    rule: &Rule,
    policy: &Policy,
    diagnostics: &mut Vec<Issue>,
) -> IndexMap<String, Value> {
    let mut tokens_by_field: IndexMap<String, Vec<String>> = IndexMap::new();
    let media_type = rule.media_types.first().map(String::as_str);
    for condition in rule.when.leaves() {
        let Some((field, values, negative)) =
            project_condition(condition, policy, diagnostics, &rule.id, media_type)
        else {
            continue;
        };
        if condition.operator == "exists" {
            tokens_by_field.entry(field).or_default().push(",".into());
            continue;
        }
        if values.is_empty() {
            continue;
        }
        let tokens = tokens_by_field.entry(field).or_default();
        for value in values {
            let rendered = if negative { format!("!{value}") } else { value };
            if !tokens.contains(&rendered) {
                tokens.push(rendered);
            }
        }
    }
    tokens_by_field
        .into_iter()
        .map(|(field, tokens)| (field, Value::String(tokens.join(","))))
        .collect()
}

#[allow(clippy::too_many_lines)]
fn project_condition(
    condition: &Condition,
    policy: &Policy,
    diagnostics: &mut Vec<Issue>,
    rule_id: &str,
    media_type: Option<&str>,
) -> Option<(String, Vec<String>, bool)> {
    let path = || {
        vec![
            Value::from("rules"),
            Value::from(rule_id),
            Value::from("when"),
        ]
    };
    let operator = condition.operator.as_str();
    if !matches!(
        operator,
        "contains_any" | "contains_none" | "exists" | "in" | "not_in" | "is_true" | "is_false"
    ) {
        diagnostics.push(warning(
            "unsupported_policy_condition",
            format!("规则 {rule_id} 的操作符 {operator} 无法精确投影到旧配置"),
            path(),
        ));
        return None;
    }
    let values: Vec<String> = condition
        .value
        .as_array()
        .map(|items| items.iter().map(py_str).collect())
        .unwrap_or_default();
    let unsupported = |diagnostics: &mut Vec<Issue>, label: &str| {
        diagnostics.push(warning(
            "unsupported_policy_condition",
            format!("规则 {rule_id} 的{label}操作符 {operator} 无法投影到旧配置"),
            path(),
        ));
        None
    };
    let empty = IndexMap::new();
    let aliases = policy.field_aliases.get(&condition.field).unwrap_or(&empty);
    match condition.field.as_str() {
        "media.genre_keys" => {
            let mut projected = Vec::new();
            for value in values {
                match VOCABULARY
                    .tmdb_genre_keys
                    .iter()
                    .rev()
                    .find(|(_, key)| **key == value)
                {
                    Some((id, _)) => projected.push(id.clone()),
                    None => diagnostics.push(warning(
                        "unknown_standard_genre_key",
                        format!("规范类型键 {value} 没有可用的 TMDB 旧 genre ID"),
                        path(),
                    )),
                }
            }
            Some(("genre_ids".into(), projected, operator == "contains_none"))
        }
        "media.language" => {
            if !matches!(operator, "in" | "not_in") {
                return unsupported(diagnostics, "语言");
            }
            let values = values
                .iter()
                .map(|v| original_standard(v, aliases))
                .collect();
            Some(("original_language".into(), values, operator == "not_in"))
        }
        "media.countries" => {
            if !matches!(operator, "contains_any" | "contains_none") {
                return unsupported(diagnostics, "国家");
            }
            let field = if media_type == Some("电影") {
                "production_countries"
            } else {
                "origin_country"
            };
            let values = values
                .iter()
                .map(|v| original_standard(v, aliases))
                .collect();
            Some((field.into(), values, operator == "contains_none"))
        }
        "media.year" | "media.runtime" => {
            if !matches!(operator, "in" | "not_in") {
                return unsupported(
                    diagnostics,
                    if condition.field == "media.year" {
                        "年份"
                    } else {
                        "片长"
                    },
                );
            }
            let field = if condition.field == "media.year" {
                "release_year"
            } else {
                "runtime"
            };
            Some((field.into(), values, operator == "not_in"))
        }
        "media.adult" => {
            if !matches!(operator, "is_true" | "is_false") {
                return unsupported(diagnostics, "成人标记");
            }
            let value = if operator == "is_true" {
                "TRUE"
            } else {
                "FALSE"
            };
            Some(("adult".into(), vec![value.into()], false))
        }
        field => {
            if let Some(name) = field.strip_prefix(EXTENSION_PREFIX) {
                let values = values
                    .iter()
                    .map(|value| {
                        let wanted = upper(value);
                        aliases
                            .iter()
                            .find(|(_, canonical)| **canonical == wanted)
                            .map_or_else(|| value.clone(), |(alias, _)| alias.clone())
                    })
                    .collect();
                return Some((name.to_owned(), values, operator == "contains_none"));
            }
            diagnostics.push(warning(
                "unsupported_policy_field",
                format!("规则 {rule_id} 的字段 {field} 无法投影到旧 TMDB 配置"),
                path(),
            ));
            None
        }
    }
}

/// `_original_standard_value`：恢复迁移前的小写写法。
fn original_standard(value: &str, aliases: &IndexMap<String, String>) -> String {
    aliases
        .iter()
        .find(|(alias, canonical)| {
            *canonical == value && **alias == casefold(alias) && *alias != value
        })
        .map_or_else(|| value.to_owned(), |(alias, _)| alias.clone())
}

// ---------------------------------------------------------------------------
// 旧算法解析与扩展事实
// ---------------------------------------------------------------------------

/// `resolve_legacy_tmdb_category`：策略不可用时按旧 `CategoryHelper` 语义解析 TMDB 目录分类。
#[must_use]
pub fn resolve_tmdb_category(
    config: &Value,
    media_type: &str,
    media_source: &str,
    tmdb_info: Option<&Value>,
) -> String {
    let Some(info) = tmdb_info.and_then(Value::as_object) else {
        return String::new();
    };
    if media_source != TMDB_SOURCE {
        return String::new();
    }
    let Some(key) = media_key(media_type) else {
        return String::new();
    };
    let Some(categories) = config.get(key).and_then(Value::as_object) else {
        return String::new();
    };
    if info.is_empty() || categories.is_empty() {
        return String::new();
    }
    for (name, rule) in categories {
        let Some(rule) = rule.as_object() else {
            return name.clone();
        };
        let mut matched = true;
        for (field, expected) in rule {
            if expected.is_null() || !truthy(expected) {
                continue;
            }
            let actual = if field == "release_year" {
                first_truthy(info, &["release_date", "first_air_date"])
                    .map(|v| Value::String(prefix(&py_str(v), 4).to_owned()))
            } else {
                info.get(field).filter(|v| truthy(v)).cloned()
            };
            let Some(actual) = actual.filter(truthy) else {
                matched = false;
                continue;
            };
            let actual_values = legacy_actual_values(field, &actual);
            let (positive, negative) = expected_values(&py_str(expected));
            if !positive.is_empty() && !positive.iter().any(|v| actual_values.contains(v)) {
                matched = false;
            }
            if !negative.is_empty() && negative.iter().any(|v| actual_values.contains(v)) {
                matched = false;
            }
        }
        if matched {
            return name.clone();
        }
    }
    String::new()
}

fn first_truthy<'a>(info: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    let mut last = None;
    for key in keys {
        let value = info.get(*key);
        if value.is_some_and(truthy) {
            return value;
        }
        last = value;
    }
    last.filter(|v| truthy(v))
}

fn legacy_actual_values(field: &str, value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) if field == "production_countries" => items
            .iter()
            .filter_map(Value::as_object)
            .map(|item| upper(&py_str(item.get("iso_3166_1").unwrap_or(&Value::Null))))
            .collect(),
        Value::Array(items) => items.iter().map(|item| upper(&py_str(item))).collect(),
        other => vec![upper(&py_str(other))],
    }
}

fn expected_values(value: &str) -> (Vec<String>, Vec<String>) {
    let values: Vec<String> = value
        .split(',')
        .filter(|item| !item.is_empty())
        .flat_map(expand_token)
        .map(|item| upper(&item))
        .collect();
    let positive = values
        .iter()
        .filter(|v| !v.starts_with('!'))
        .cloned()
        .collect();
    let negative = values
        .iter()
        .filter_map(|v| v.strip_prefix('!'))
        .map(str::to_owned)
        .collect();
    (positive, negative)
}

/// 策略条件中引用的受控 TMDB 一级字段（`_controlled_tmdb_fields`，策略形式）。
#[must_use]
pub fn controlled_fields_from_policy(policy: &Policy) -> Vec<String> {
    controlled_fields(policy.rules.iter().flat_map(|rule| rule.when.field_ids()))
}

/// 字段定义中声明为 TMDB 扩展的字段（`_controlled_tmdb_fields`，字段定义形式）。
#[must_use]
pub fn controlled_fields_from_definitions(definitions: &[FieldDefinition]) -> Vec<String> {
    controlled_fields(
        definitions
            .iter()
            .filter(|d| d.source_support.get(TMDB_SOURCE).map(String::as_str) == Some("extension"))
            .map(|d| d.id.as_str()),
    )
}

fn controlled_fields<'a>(field_ids: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut fields: Vec<String> = Vec::new();
    for field_id in field_ids {
        let Some(name) = field_id.strip_prefix(EXTENSION_PREFIX) else {
            continue;
        };
        if SAFE_FIELD_SEGMENT.is_match(name) && !fields.iter().any(|f| f == name) {
            fields.push(name.to_owned());
        }
    }
    fields
}

/// `build_legacy_tmdb_extension_facts`：为受控字段构造旧算法比较的大写字符串列表；假值保持缺失。
#[must_use]
pub fn tmdb_extension_facts(fields: &[String], tmdb_info: &Map<String, Value>) -> Extensions {
    let mut values: IndexMap<String, Value> = IndexMap::new();
    for field in fields {
        if let Some(projected) = project_tmdb_field(field, tmdb_info) {
            values.insert(field.clone(), projected);
        }
    }
    if values.is_empty() {
        IndexMap::new()
    } else {
        IndexMap::from([(TMDB_SOURCE.to_owned(), values)])
    }
}

fn project_tmdb_field(field: &str, info: &Map<String, Value>) -> Option<Value> {
    if field == "release_year" {
        let value = first_truthy(info, &["release_date", "first_air_date"])?;
        return Some(json!([upper(prefix(&py_str(value), 4))]));
    }
    let value = info.get(field).filter(|v| truthy(v))?;
    if field == "production_countries" {
        let items = value.as_array()?;
        return Some(Value::Array(
            items
                .iter()
                .filter_map(Value::as_object)
                .map(|item| {
                    Value::String(upper(&py_str(
                        item.get("iso_3166_1").unwrap_or(&Value::Null),
                    )))
                })
                .collect(),
        ));
    }
    Some(Value::Array(
        legacy_actual_values(field, value)
            .into_iter()
            .map(Value::String)
            .collect(),
    ))
}

// ---------------------------------------------------------------------------
// 已移除的来源级兜底
// ---------------------------------------------------------------------------

/// `discard_removed_source_fallbacks`：把旧持久化策略的 `source_fallbacks` 转为末尾的来源限定规则。
#[must_use]
pub fn discard_removed_source_fallbacks(value: &Value) -> Value {
    let Value::Object(state) = value else {
        return value.clone();
    };
    let mut state = state.clone();
    if let Some(Value::Object(active)) = state.get_mut("active") {
        discard_in_policy(active);
    }
    if let Some(Value::Array(history)) = state.get_mut("history") {
        for item in history {
            if let Value::Object(policy) = item {
                discard_in_policy(policy);
            }
        }
    }
    Value::Object(state)
}

fn discard_in_policy(policy: &mut Map<String, Value>) {
    let Some(Value::Object(source_fallbacks)) = policy.remove("source_fallbacks") else {
        return;
    };
    if let (Some(Value::Object(fallbacks)), Some(Value::Object(tmdb))) = (
        policy.get_mut("fallbacks"),
        source_fallbacks.get(TMDB_SOURCE),
    ) {
        for (media_type, category_id) in tmdb {
            let common = common_fallback(media_type).map(Value::from);
            let current = fallbacks.get(media_type);
            let same = match (current, common.as_ref()) {
                (None | Some(Value::Null), None) => true,
                (Some(a), Some(b)) => py_eq(a, b),
                _ => false,
            };
            if same && truthy(category_id) {
                fallbacks.insert(media_type.clone(), category_id.clone());
            }
        }
    }
    let others: Vec<(&String, &Value)> = source_fallbacks
        .iter()
        .filter(|(source, _)| casefold(py_strip(source)) != TMDB_SOURCE)
        .collect();
    promote_source_fallbacks(policy, &others);
}

fn promote_source_fallbacks(policy: &mut Map<String, Value>, sources: &[(&String, &Value)]) {
    if !matches!(policy.get("rules"), Some(Value::Array(_))) {
        policy.insert("rules".into(), Value::Array(Vec::new()));
    }
    let Some(Value::Array(rules)) = policy.get_mut("rules") else {
        return;
    };
    let mut used: Vec<String> = rules
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|rule| rule.get("id").filter(|id| truthy(id)).map(py_str))
        .collect();
    let mut next = rules
        .iter()
        .enumerate()
        .filter_map(|(index, rule)| {
            let rule = rule.as_object()?;
            let index = i64::try_from(index).unwrap_or(i64::MAX);
            Some(match rule.get("priority") {
                Some(Value::Number(n)) => n.as_i64().filter(|_| !n.is_f64()).unwrap_or(index),
                _ => index,
            })
        })
        .max()
        .unwrap_or(-1)
        + 1;
    for (raw_source, raw_fallbacks) in sources {
        let source = casefold(py_strip(raw_source));
        let Value::Object(raw_fallbacks) = raw_fallbacks else {
            continue;
        };
        if source.is_empty() {
            continue;
        }
        for (raw_media_type, raw_category_id) in raw_fallbacks {
            let media_type = py_strip(raw_media_type);
            let category_id = crate::pyval::text_or_empty(Some(raw_category_id));
            let Some(key) = media_key(media_type) else {
                continue;
            };
            if category_id.is_empty() {
                continue;
            }
            let rule_id = format!("compat.source-fallback.{source}.{key}");
            if used.contains(&rule_id) {
                continue;
            }
            rules.push(json!({
                "id": rule_id,
                "name": format!("兼容来源兜底 · {source} · {media_type}"),
                "kind": "category",
                "enabled": true,
                "priority": next,
                "media_types": [media_type],
                "sources": [source],
                "when": {"field": "identity.media_source", "operator": "equals", "value": source},
                "target": {"category_id": category_id},
            }));
            used.push(rule_id);
            next += 1;
        }
    }
}
