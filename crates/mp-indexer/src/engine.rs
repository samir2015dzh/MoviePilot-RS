//! 种子列表行解析引擎。
//!
//! 移植自上游 moviepilot-rust `src/indexer/engine.rs` 与 `src/bindings/indexer.rs`（GPL-3.0-or-later），
//! 即生产环境 Python 调用的 `parse_indexer_torrents_fast`：字段按名求值并缓存、支持 Jinja 模板里任意
//! `fields` 引用、文本过滤器、优惠倍率的 `case` 选择器、发布时间只接受标准时间、分类映射为媒体类型。
//! 站点配置按 Python 字典读取（`str()` 取字符串，整数宽松解析），与扩展边界转换一致。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use minijinja::value::Value as TemplateValue;
use minijinja::{Environment, UndefinedBehavior};
use regex::{Regex, RegexBuilder};
use scraper::{ElementRef, Html};
use serde_json::{Map, Value};
use url::Url;
use url::form_urlencoded;

use crate::datetime::{format_date_value, is_standard_datetime, parse_english_elapsed_date};
use crate::selector::{QuerySpec, SiteSelector, parse_selector_plan, pick_indexed_item};

static FILESIZE_UNIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"[KMGTPI]*B?")
        .case_insensitive(true)
        .build()
        .expect("固定正则")
});
static NUMERIC_FACTOR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d+\.?\d*)").expect("固定正则"));
static FIELD_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"fields(?:\.([A-Za-z0-9_]+)|\[\s*['"]([^'"]+)['"]\s*\])"#).expect("固定正则")
});
static ABSOLUTE_DATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d{4}[-/年]\d{1,2}").expect("固定正则"));
static RELATIVE_DATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d+\s*(秒|分钟|分|小时|天|周|月|年)").expect("固定正则"));
static TEMPLATE_ENV: LazyLock<Environment<'static>> = LazyLock::new(|| {
    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Chainable);
    env
});

const OUTPUT_FIELDS: &[(&str, &str)] = &[
    ("title", "title"),
    ("description", "description"),
    ("imdbid", "imdbid"),
    ("size", "size"),
    ("leechers", "peers"),
    ("seeders", "seeders"),
    ("grabs", "grabs"),
    ("date_elapsed", "date_elapsed"),
    ("freedate", "freedate"),
    ("labels", "labels"),
    ("hr", "hit_and_run"),
    ("category", "category"),
];

/// 一行解析结果的字段值。
#[derive(Clone, Debug, PartialEq)]
enum Output {
    String(String),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    Strings(Vec<String>),
}

type Row = BTreeMap<String, Output>;

/// 文本过滤器。
enum TextFilter {
    ReSearch { pattern: String, group_index: i64 },
    Split { delimiter: String, index: i64 },
    Replace { from: String, to: String },
    DateParse { format: String },
    DateEnglishElapsed,
    Strip,
    Lstrip { chars: String },
    AppendLeft { value: String },
    QueryString { key: String },
}

/// 一个字段的配置。
struct FieldSpec {
    name: String,
    text_template: Option<String>,
    default_value: Option<String>,
    filters: Vec<TextFilter>,
    query: Option<QuerySpec>,
    case_selectors: Vec<(SiteSelector, f64)>,
}

/// 站点分类：电影、电视剧、音乐各自的分类 ID。
pub(crate) struct CategoryMap {
    tv: HashSet<String>,
    movie: HashSet<String>,
    music: HashSet<String>,
}

/// 编译好的列表解析配置（列表选择器与全部字段）。
pub(crate) struct ListParser {
    list: SiteSelector,
    fields: Vec<FieldSpec>,
    category: Option<CategoryMap>,
}

/// Python `str(value)`（标量）。
pub(crate) fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, value)| format!("'{key}': {}", py_repr(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::String(text) => format!("'{text}'"),
        other => py_str(other),
    }
}

/// 读取可选字符串：缺失或 `None` 为空，其他值取 `str()`。
pub(crate) fn optional_string(config: &Map<String, Value>, key: &str) -> Option<String> {
    match config.get(key) {
        None | Some(Value::Null) => None,
        Some(value) => Some(py_str(value)),
    }
}

/// 宽松读取整数：整数或布尔直接取值，其他值按 `str()` 去空白后解析。
pub(crate) fn lenient_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Null => None,
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.to_string().trim().parse().ok()),
        other => py_str(other).trim().parse().ok(),
    }
}

fn optional_i64(config: &Map<String, Value>, key: &str) -> Option<i64> {
    config.get(key).and_then(lenient_i64)
}

/// 读取 `selector` 或 `selectors`（非空）。
pub(crate) fn selector_text(config: &Map<String, Value>) -> Option<String> {
    ["selector", "selectors"]
        .iter()
        .find_map(|key| optional_string(config, key).filter(|value| !value.is_empty()))
}

impl ListParser {
    /// 编译列表选择器与字段配置。列表选择器两种语义都编译不了时返回错误说明。
    pub(crate) fn compile(
        list_config: &Map<String, Value>,
        fields: &Map<String, Value>,
        category: Option<&Value>,
    ) -> Result<Option<Self>, String> {
        let Some(list_text) = selector_text(list_config) else {
            return Ok(None);
        };
        let list = SiteSelector::compile(&list_text)
            .ok_or_else(|| format!("无法解析列表选择器：{list_text}"))?;
        let fields = fields
            .iter()
            .filter_map(|(name, value)| value.as_object().map(|config| (name, config)))
            .map(|(name, config)| FieldSpec::compile(name, config))
            .collect();
        Ok(Some(Self {
            list,
            fields,
            category: category.and_then(CategoryMap::from_config),
        }))
    }

    /// 是否全部走扩展语义（列表、字段与 `case` 选择器都能被扩展编译）。
    pub(crate) fn is_native(&self) -> bool {
        self.list.is_native()
            && self.fields.iter().all(|field| {
                field.query.as_ref().is_none_or(QuerySpec::is_native)
                    && field
                        .case_selectors
                        .iter()
                        .all(|(selector, _)| selector.is_native())
            })
    }

    /// 选出全部种子行。
    pub(crate) fn rows<'a>(&self, document: &'a Html) -> Vec<ElementRef<'a>> {
        self.list.select(document.root_element())
    }

    /// 解析一行；没有任何字段时返回 `None`。
    pub(crate) fn parse_row(
        &self,
        row: ElementRef<'_>,
        domain: &str,
    ) -> Option<Map<String, Value>> {
        let field_map: HashMap<&str, &FieldSpec> = self
            .fields
            .iter()
            .map(|field| (field.name.as_str(), field))
            .collect();
        parse_indexer_row(row, domain, &field_map, self.category.as_ref()).map(row_to_json)
    }
}

fn row_to_json(row: Row) -> Map<String, Value> {
    row.into_iter()
        .map(|(key, value)| {
            let value = match value {
                Output::String(text) => Value::String(text),
                Output::Integer(number) => Value::from(number),
                Output::Float(number) => {
                    serde_json::Number::from_f64(number).map_or(Value::Null, Value::Number)
                }
                Output::Boolean(flag) => Value::Bool(flag),
                Output::Strings(items) => Value::from(items),
            };
            (key, value)
        })
        .collect()
}

impl CategoryMap {
    fn from_config(category: &Value) -> Option<Self> {
        let category = category.as_object()?;
        let ids = |key: &str| -> HashSet<String> {
            category
                .get(key)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_object)
                        .filter_map(|item| optional_string(item, "id"))
                        .collect()
                })
                .unwrap_or_default()
        };
        Some(Self {
            tv: ids("tv"),
            movie: ids("movie"),
            music: ids("music"),
        })
    }
}

impl FieldSpec {
    fn compile(name: &str, config: &Map<String, Value>) -> Self {
        let query = selector_text(config).and_then(|selector| {
            let removes: Vec<String> = optional_string(config, "remove")
                .map(|value| {
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            QuerySpec::compile(
                selector,
                optional_string(config, "attribute"),
                &removes,
                optional_i64(config, "contents"),
                optional_i64(config, "index"),
            )
        });
        let case_selectors = config
            .get("case")
            .and_then(Value::as_object)
            .map(|cases| {
                cases
                    .iter()
                    .filter_map(|(selector, value)| {
                        let factor = match value {
                            Value::Number(number) => number.as_f64().unwrap_or(1.0),
                            Value::Bool(flag) => f64::from(u8::from(*flag)),
                            _ => 1.0,
                        };
                        SiteSelector::compile(selector).map(|selector| (selector, factor))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            name: name.to_string(),
            text_template: optional_string(config, "text"),
            default_value: optional_string(config, "default_value"),
            filters: parse_text_filters(config.get("filters")),
            query,
            case_selectors,
        }
    }
}

fn parse_text_filters(filters: Option<&Value>) -> Vec<TextFilter> {
    let Some(Value::Array(filters)) = filters else {
        return Vec::new();
    };
    filters
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|filter| {
            let name = optional_string(filter, "name")?;
            parse_text_filter(&name, filter.get("args"))
        })
        .collect()
}

fn parse_text_filter(name: &str, args: Option<&Value>) -> Option<TextFilter> {
    let string_arg = |value: Option<&Value>| -> String {
        match value {
            None | Some(Value::Null) => String::new(),
            Some(value) => py_str(value),
        }
    };
    let pair = |args: Option<&Value>| -> Option<(Value, Value)> {
        let items = args?.as_array()?;
        if items.len() < 2 {
            return None;
        }
        Some((items[0].clone(), items[items.len() - 1].clone()))
    };
    Some(match name {
        "re_search" => {
            let (pattern, index) = pair(args)?;
            TextFilter::ReSearch {
                pattern: pattern.as_str()?.to_string(),
                group_index: lenient_i64(&index).unwrap_or(0),
            }
        }
        "split" => {
            let (delimiter, index) = pair(args)?;
            TextFilter::Split {
                delimiter: delimiter.as_str()?.to_string(),
                index: lenient_i64(&index).unwrap_or(0),
            }
        }
        "replace" => {
            let (from, to) = pair(args)?;
            TextFilter::Replace {
                from: from.as_str()?.to_string(),
                to: to.as_str()?.to_string(),
            }
        }
        "dateparse" => TextFilter::DateParse {
            format: string_arg(args),
        },
        "date_en_elapsed_parse" => TextFilter::DateEnglishElapsed,
        "strip" => TextFilter::Strip,
        "lstrip" => TextFilter::Lstrip {
            chars: match args {
                Some(Value::Array(items)) => items.first().map(py_str).unwrap_or_default(),
                other => string_arg(other),
            },
        },
        "appendleft" => TextFilter::AppendLeft {
            value: string_arg(args),
        },
        "querystring" => TextFilter::QueryString {
            key: string_arg(args),
        },
        _ => return None,
    })
}

struct Eval<'r, 'f> {
    row: ElementRef<'r>,
    fields: &'f HashMap<&'f str, &'f FieldSpec>,
    cache: BTreeMap<String, String>,
    resolving: HashSet<String>,
}

#[allow(clippy::too_many_lines)]
fn parse_indexer_row(
    row: ElementRef<'_>,
    domain: &str,
    fields: &HashMap<&str, &FieldSpec>,
    category: Option<&CategoryMap>,
) -> Option<Row> {
    let mut eval = Eval {
        row,
        fields,
        cache: BTreeMap::new(),
        resolving: HashSet::new(),
    };
    let mut output = Row::new();

    if let Some(value) = eval.field("details").filter(|value| !value.is_empty()) {
        output.insert(
            "page_url".into(),
            Output::String(normalize_site_link(domain, &value, true)),
        );
    }
    if let Some(value) = eval.field("download").filter(|value| !value.is_empty()) {
        output.insert(
            "enclosure".into(),
            Output::String(normalize_site_link(domain, &value, false)),
        );
    }
    if let Some(value) = eval.factor("downloadvolumefactor") {
        output.insert("downloadvolumefactor".into(), Output::Float(value));
    }
    if let Some(value) = eval.factor("uploadvolumefactor") {
        output.insert("uploadvolumefactor".into(), Output::Float(value));
    }
    if let Some(value) = eval.pubdate().filter(|value| !value.is_empty()) {
        output.insert("pubdate".into(), Output::String(value));
    }

    for (source, target) in OUTPUT_FIELDS {
        let target = (*target).to_string();
        match *source {
            "labels" => {
                if let Some(labels) = eval.labels() {
                    output.insert(target, Output::Strings(labels));
                }
            }
            "hr" => {
                if let Some(value) = eval.hit_and_run() {
                    output.insert(target, Output::Boolean(value));
                }
            }
            "category" => {
                if let Some(value) = eval.field(source) {
                    output.insert(
                        target,
                        Output::String(map_category_value(&value, category).to_string()),
                    );
                }
            }
            "size" => {
                if let Some(value) = eval.field(source) {
                    output.insert(
                        target,
                        Output::Integer(parse_filesize_text(value.replace('\n', "").trim())),
                    );
                }
            }
            "leechers" | "seeders" | "grabs" => {
                if let Some(value) = eval.field(source) {
                    output.insert(target, Output::Integer(parse_peer_count(&value)));
                }
            }
            _ => {
                if let Some(value) = eval.field(source).filter(|value| !value.is_empty()) {
                    output.insert(
                        target,
                        Output::String(value.replace('\n', " ").trim().to_string()),
                    );
                }
            }
        }
    }
    (!output.is_empty()).then_some(output)
}

impl Eval<'_, '_> {
    /// 按字段名求值并缓存；循环引用时取空串。
    fn field(&mut self, name: &str) -> Option<String> {
        if let Some(value) = self.cache.get(name) {
            return Some(value.clone());
        }
        if self.resolving.contains(name) {
            return Some(String::new());
        }
        let spec = *self.fields.get(name)?;
        self.resolving.insert(name.to_string());
        let value = self.eval_spec(spec);
        self.resolving.remove(name);
        if let Some(value) = &value {
            self.cache.insert(name.to_string(), value.clone());
        }
        value
    }

    fn eval_spec(&mut self, spec: &FieldSpec) -> Option<String> {
        let mut value = match spec.text_template.as_deref() {
            Some(template) => Some(self.render_template(template, None)),
            None => spec
                .query
                .as_ref()
                .and_then(|query| query.first_value(self.row)),
        };
        if let Some(current) = value.as_deref()
            && contains_jinja_syntax(current)
        {
            let current = current.to_string();
            value = Some(self.render_template(&current, Some(&spec.name)));
        }
        if !spec.filters.is_empty() {
            value = Some(apply_text_filters(value.unwrap_or_default(), &spec.filters));
        }
        if value.as_deref().is_none_or(str::is_empty)
            && let Some(default_value) = &spec.default_value
        {
            value = Some(default_value.clone());
        }
        value
    }

    /// 渲染模板，只求值模板实际引用的字段；`current` 为字段值里内嵌的模板所属字段（自引用取空）。
    fn render_template(&mut self, template: &str, current: Option<&str>) -> String {
        let mut values = BTreeMap::new();
        for key in extract_template_field_names(template) {
            let value = if Some(key.as_str()) == current {
                String::new()
            } else {
                self.field(&key).unwrap_or_default()
            };
            values.insert(key, value);
        }
        render_jinja_template(template, values).unwrap_or_default()
    }

    fn factor(&mut self, key: &str) -> Option<f64> {
        let spec = *self.fields.get(key)?;
        if !spec.case_selectors.is_empty() {
            for (selector, value) in &spec.case_selectors {
                if selector.exists(self.row) {
                    return Some(*value);
                }
            }
            return Some(1.0);
        }
        if let Some(value) = self.field(key)
            && let Some(number) = NUMERIC_FACTOR_RE
                .captures(&value)
                .and_then(|captures| captures.get(1))
                .and_then(|item| item.as_str().parse::<f64>().ok())
        {
            return Some(number);
        }
        Some(1.0)
    }

    fn labels(&self) -> Option<Vec<String>> {
        let spec = *self.fields.get("labels")?;
        let Some(query) = spec.query.as_ref() else {
            return Some(Vec::new());
        };
        Some(
            query
                .all_values(self.row)
                .into_iter()
                .filter(|item| !item.is_empty())
                .collect(),
        )
    }

    fn hit_and_run(&self) -> Option<bool> {
        let spec = *self.fields.get("hr")?;
        Some(
            spec.query
                .as_ref()
                .is_some_and(|query| query.selector.exists(self.row)),
        )
    }

    /// 发布时间：优先 `date_added`，其次按发布时间语义解析 `date`，只接受标准时间。
    fn pubdate(&mut self) -> Option<String> {
        if let Some(date_added) = self.date_component("date_added")
            && let Some(normalized) = normalize_pubdate_candidate(&date_added)
        {
            return Some(normalized);
        }
        self.date_for_pubdate()
            .and_then(|value| normalize_pubdate_candidate(&value))
    }

    fn date_for_pubdate(&mut self) -> Option<String> {
        let spec = *self.fields.get("date")?;
        let Some(template) = spec.text_template.as_deref() else {
            return self.field("date");
        };
        let mut values = BTreeMap::new();
        for key in extract_template_field_names(template) {
            let value = if key == "date_elapsed" || key == "date_added" {
                self.date_component(&key).unwrap_or_default()
            } else {
                self.field(&key).unwrap_or_default()
            };
            values.insert(key, value);
        }
        let rendered = render_jinja_template(template, values).unwrap_or_default();
        if rendered.trim().eq_ignore_ascii_case("now") || is_relative_pubdate_text(&rendered) {
            return None;
        }
        if spec.filters.is_empty() {
            Some(rendered)
        } else {
            Some(apply_text_filters(rendered, &spec.filters))
        }
    }

    /// 读取 `date_elapsed`/`date_added`；不可用时从 `> span` 选择器的父单元格兜底（`NexusPHP` 发生时间模式）。
    fn date_component(&mut self, name: &str) -> Option<String> {
        let value = self.field(name);
        if value.as_deref().is_none_or(is_invalid_pubdate_source_text) {
            let fallback = self.date_cell_fallback(name);
            if fallback
                .as_deref()
                .is_none_or(is_invalid_pubdate_source_text)
            {
                return None;
            }
            return fallback;
        }
        value
    }

    fn date_cell_fallback(&self, name: &str) -> Option<String> {
        let spec = *self.fields.get(name)?;
        let query = spec.query.as_ref()?;
        if !query.selector_text.contains("> span") {
            return None;
        }
        let cell_selector = query.selector_text.split("> span").next()?.trim();
        // 上游只用扩展语义编译父单元格选择器，编译不了时不兜底。
        parse_selector_plan(cell_selector)?;
        let cell = QuerySpec::compile(
            cell_selector.to_string(),
            None,
            &[],
            query.contents,
            query.index,
        )?;
        cell.first_value(self.row)
    }
}

fn extract_template_field_names(template: &str) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for captures in FIELD_REF_RE.captures_iter(template) {
        let Some(key) = captures.get(1).or_else(|| captures.get(2)) else {
            continue;
        };
        if !keys.iter().any(|item| item == key.as_str()) {
            keys.push(key.as_str().to_string());
        }
    }
    keys
}

/// 用 minijinja 渲染字段模板（`Template.render(fields=...)`，未定义值可链式访问）。
fn render_jinja_template(template: &str, fields: BTreeMap<String, String>) -> Option<String> {
    let fields: BTreeMap<String, TemplateValue> = fields
        .into_iter()
        .map(|(key, value)| (key, TemplateValue::from(value)))
        .collect();
    let context = TemplateValue::from(BTreeMap::from([(
        "fields".to_string(),
        TemplateValue::from(fields),
    )]));
    TEMPLATE_ENV
        .template_from_str(template)
        .ok()?
        .render(context)
        .ok()
}

fn contains_jinja_syntax(value: &str) -> bool {
    value.contains("{{") || value.contains("{%") || value.contains("{#")
}

fn map_category_value(value: &str, category: Option<&CategoryMap>) -> &'static str {
    let Some(category) = category else {
        return "未知";
    };
    let matches: Vec<&str> = [
        (category.movie.contains(value), "电影"),
        (category.tv.contains(value), "电视剧"),
        (category.music.contains(value), "音乐"),
    ]
    .into_iter()
    .filter_map(|(matched, media_type)| matched.then_some(media_type))
    .collect();
    if let [single] = matches.as_slice() {
        single
    } else {
        "未知"
    }
}

/// 人数类字段：取 `/` 前部分、去千分位逗号后解析，失败为 0。
fn parse_peer_count(value: &str) -> i64 {
    value
        .split('/')
        .next()
        .unwrap_or("")
        .replace(',', "")
        .trim()
        .parse()
        .unwrap_or(0)
}

/// 是否为相对时间文本。
pub(crate) fn is_relative_pubdate_text(value: &str) -> bool {
    let text = value.trim().to_lowercase();
    if text.is_empty() || text.contains("ago") {
        return text.contains("ago");
    }
    if ABSOLUTE_DATE_RE.is_match(&text) {
        return false;
    }
    RELATIVE_DATE_RE.is_match(&text)
}

fn normalize_pubdate_candidate(value: &str) -> Option<String> {
    let value = value.replace('\n', " ").trim().to_string();
    if is_invalid_pubdate_source_text(&value) {
        return None;
    }
    let normalized = format_date_value(&value, "%Y-%m-%d %H:%M:%S").unwrap_or(value);
    is_standard_datetime(&normalized).then_some(normalized)
}

fn is_invalid_pubdate_source_text(value: &str) -> bool {
    let value = value.trim();
    value.is_empty()
        || value == "0"
        || value.eq_ignore_ascii_case("now")
        || is_relative_pubdate_text(value)
}

fn apply_text_filters(mut current: String, filters: &[TextFilter]) -> String {
    for filter in filters {
        if current.is_empty() {
            break;
        }
        match filter {
            TextFilter::ReSearch {
                pattern,
                group_index,
            } => {
                let Ok(regex) = Regex::new(pattern) else {
                    continue;
                };
                if let Some(captures) = regex.captures(&current)
                    && let Some(value) = usize::try_from(*group_index)
                        .ok()
                        .and_then(|index| captures.get(index))
                {
                    current = value.as_str().to_string();
                }
            }
            TextFilter::Split { delimiter, index } => {
                let parts: Vec<&str> = current.split(delimiter.as_str()).collect();
                if let Some(value) = pick_indexed_item(&parts, *index) {
                    current = (*value).to_string();
                }
            }
            TextFilter::Replace { from, to } => current = current.replace(from.as_str(), to),
            TextFilter::DateParse { format } => {
                if let Some(value) = format_date_value(&current, format) {
                    current = value;
                }
            }
            TextFilter::DateEnglishElapsed => {
                if let Some(value) = parse_english_elapsed_date(&current) {
                    current = value;
                }
            }
            TextFilter::Strip => current = current.trim().to_string(),
            TextFilter::Lstrip { chars } => {
                current = if chars.is_empty() {
                    current.trim_start().to_string()
                } else {
                    current
                        .trim_start_matches(|ch| chars.contains(ch))
                        .to_string()
                };
            }
            TextFilter::AppendLeft { value } => current = format!("{value}{current}"),
            TextFilter::QueryString { key } => {
                current = query_param_value(&current, key).unwrap_or_default();
            }
        }
    }
    current.trim().to_string()
}

/// 文件大小文本转字节数（上游 `parse_filesize_text`）。
fn parse_filesize_text(text: &str) -> i64 {
    let raw = text.trim();
    if raw.is_empty() {
        return 0;
    }
    if raw.chars().all(|ch| ch.is_ascii_digit()) {
        return raw.parse().unwrap_or(0);
    }
    let normalized = raw.replace([',', ' '], "").to_uppercase();
    let size_text = FILESIZE_UNIT_RE.replace_all(&normalized, "");
    let Ok(mut size) = size_text.parse::<f64>() else {
        return 0;
    };
    let factor = if normalized.contains("PB") || normalized.contains("PIB") {
        1024_f64.powi(5)
    } else if normalized.contains("TB") || normalized.contains("TIB") {
        1024_f64.powi(4)
    } else if normalized.contains("GB") || normalized.contains("GIB") {
        1024_f64.powi(3)
    } else if normalized.contains("MB") || normalized.contains("MIB") {
        1024_f64.powi(2)
    } else if normalized.contains("KB") || normalized.contains("KIB") {
        1024_f64
    } else {
        1.0
    };
    size *= factor;
    #[allow(clippy::cast_possible_truncation)]
    let bytes = size.round() as i64;
    bytes
}

/// 拼接详情与下载地址（上游 `normalize_site_link`）。
fn normalize_site_link(domain: &str, link: &str, protocol_relative: bool) -> String {
    if Url::parse(link).is_ok() || link.starts_with("magnet:") || link.starts_with("data:") {
        return link.to_string();
    }
    if protocol_relative && link.starts_with("//") {
        let scheme = domain.split(':').next().unwrap_or("http");
        return format!("{scheme}:{link}");
    }
    if !protocol_relative
        && let Ok(base) = Url::parse(&crate::pyurl::standardize_base_url(domain))
        && let Some(host) = base.host_str()
        && link.contains(host)
    {
        return if link.starts_with('/') {
            format!("{}:{link}", base.scheme())
        } else {
            format!("{}://{link}", base.scheme())
        };
    }
    match link.strip_prefix('/') {
        Some(stripped) => format!("{domain}{stripped}"),
        None => format!("{domain}{link}"),
    }
}

/// URL 查询参数的第一个值（上游 `query_param_value`）。
fn query_param_value(text: &str, key: &str) -> Option<String> {
    let query = if let Ok(url) = Url::parse(text) {
        url.query().unwrap_or("").to_string()
    } else {
        text.split_once('?')
            .map(|(_, query)| query.split('#').next().unwrap_or("").to_string())
            .unwrap_or_default()
    };
    form_urlencoded::parse(query.as_bytes())
        .find(|(param_key, _)| param_key == key)
        .map(|(_, value)| value.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filesize_units() {
        assert_eq!(parse_filesize_text("1.5 GiB"), 1_610_612_736);
        assert_eq!(parse_filesize_text("512 MiB"), 536_870_912);
        assert_eq!(parse_filesize_text("1,234"), 1234);
        assert_eq!(parse_filesize_text("n/a"), 0);
        assert_eq!(parse_filesize_text("1234"), 1234);
    }

    #[test]
    fn filters_apply_in_order() {
        let filters = [
            TextFilter::Replace {
                from: "-".into(),
                to: " ".into(),
            },
            TextFilter::Strip,
        ];
        assert_eq!(apply_text_filters("  WEB-DL  ".into(), &filters), "WEB DL");
    }

    #[test]
    fn site_links() {
        assert_eq!(
            normalize_site_link("https://example.com/", "details.php?id=1", true),
            "https://example.com/details.php?id=1"
        );
        assert_eq!(
            normalize_site_link("https://example.com/", "//cdn.example.com/x", true),
            "https://cdn.example.com/x"
        );
    }

    #[test]
    fn category_mapping() {
        let category = CategoryMap::from_config(&serde_json::json!({
            "tv": [{"id": 2}], "movie": [{"id": "1"}], "music": [{"id": 3}]
        }))
        .unwrap();
        assert_eq!(map_category_value("3", Some(&category)), "音乐");
        assert_eq!(map_category_value("1", Some(&category)), "电影");
        assert_eq!(map_category_value("2", Some(&category)), "电视剧");
        assert_eq!(map_category_value("9", Some(&category)), "未知");
    }

    #[test]
    fn template_arithmetic() {
        let mut fields = BTreeMap::new();
        fields.insert("missing_days".to_string(), "2".to_string());
        assert_eq!(
            render_jinja_template("{{ (fields['missing_days']|int)*86400 }}", fields).as_deref(),
            Some("172800")
        );
    }
}
