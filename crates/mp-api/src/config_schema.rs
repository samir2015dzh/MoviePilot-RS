//! 设置值与请求体的 pydantic 校验（`contracts/config_write/schema.json`，用户与渠道授权的请求体见
//! `contracts/user/schema.json`，媒体信息与外部整理登记说明见 `contracts/api_docs/schema.json`）。
//!
//! Python 版用 `TypeAdapter(spec.value_annotation)` 校验写入的系统配置，再按 `exclude_unset` 导出 JSON；请求体
//! 由 `FastAPI` 按模型校验。这里解释从同一批注解导出的校验结构，得到规范化后的值或与 pydantic 相同的
//! 位置、文案和错误类型。
//!
//! 与 Python 版不同：错误文本（[`error_text`]）不带 `input_value`、`input_type` 与文档链接，避免把提交的口令、
//! 令牌写进响应。

use std::sync::OnceLock;

use mp_auth::lax::{lax_bool, optional_int, py_int, py_truthy};
use serde_json::{Map, Value, json};

use crate::response::{ApiError, ValidationIssue, int_message, json_body};

fn document() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| {
        serde_json::from_str(include_str!("../../../contracts/config_write/schema.json"))
            .expect("contracts/config_write/schema.json 不是合法 JSON")
    })
}

/// 用户管理与渠道授权（工单 #86）的请求体模型。
fn user_document() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| {
        serde_json::from_str(include_str!("../../../contracts/user/schema.json"))
            .expect("contracts/user/schema.json 不是合法 JSON")
    })
}

/// 个人 MCP 密钥（工单 #95）的请求体模型。
fn mcp_document() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| {
        serde_json::from_str(include_str!("../../../contracts/mcp/keys_schema.json"))
            .expect("contracts/mcp/keys_schema.json 不是合法 JSON")
    })
}

/// 媒体信息与外部整理登记说明（工单 #96）的模型。
fn media_document() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| {
        serde_json::from_str(include_str!("../../../contracts/api_docs/schema.json"))
            .expect("contracts/api_docs/schema.json 不是合法 JSON")
    })
}

/// 内置过滤规则（含 `id` 与 `source`），按 Python 的声明顺序。
pub(crate) fn builtin_rules() -> &'static [Value] {
    document()["builtin_rules"]
        .as_array()
        .map_or(&[], Vec::as_slice)
}

/// 是否内置过滤规则的标识。
pub(crate) fn is_builtin_rule(id: &str) -> bool {
    builtin_rules().iter().any(|rule| rule["id"] == id)
}

/// 按设置合同校验并规范化一项系统配置（`validate_setting_value` 加 `dump_python(mode="json", exclude_unset=True)`）。
///
/// 图片偏好是官方 v3.4.2 新增的，契约里没有，单独校验。
pub(crate) fn setting_value(key: &str, value: &Value) -> Result<Value, String> {
    if key == crate::scraping::SCRAPING_ARTWORK_KEY {
        return mp_scrape::preferences::normalized(value);
    }
    let entry = &document()["settings"][key];
    let title = entry["title"]
        .as_str()
        .ok_or_else(|| format!("系统设置 {key} 没有登记校验结构"))?;
    let checked = check(&entry["schema"], &known_policies(key, value))
        .map_err(|issues| error_text(title, &issues))
        .map(|value| value.unwrap_or(Value::Null))?;
    Ok(restore_policies(key, checked, value))
}

/// 官方版刮削开关另有的策略（页面的「覆盖」与音乐歌词的「质量升级」），契约导出的结构里没有。
const OFFICIAL_POLICIES: [&str; 2] = ["overwrite", "upgrade"];

fn is_official_policy(key: &str, value: &Value) -> bool {
    key == "ScrapingSwitchs"
        && value
            .as_str()
            .is_some_and(|text| OFFICIAL_POLICIES.contains(&text))
}

/// 校验前把官方版另有的策略换成结构认识的值。
fn known_policies(key: &str, value: &Value) -> Value {
    let mut value = value.clone();
    for policy in value.as_object_mut().into_iter().flat_map(Map::values_mut) {
        if is_official_policy(key, policy) {
            *policy = json!("always");
        }
    }
    value
}

/// 校验后换回提交的策略。
fn restore_policies(key: &str, mut checked: Value, submitted: &Value) -> Value {
    for (name, policy) in checked.as_object_mut().into_iter().flatten() {
        if is_official_policy(key, &submitted[name.as_str()]) {
            *policy = submitted[name.as_str()].clone();
        }
    }
    checked
}

/// 首个校验问题的文案；通过时为 `None`。`path` 为结构内的下标路径（用于列表项模型）。
pub(crate) fn first_list_item_error(key: &str, item: &Value) -> Option<String> {
    let node = &document()["settings"][key]["schema"]["s"]["s"];
    check(node, item)
        .err()
        .and_then(|issues| issues.into_iter().next())
        .map(|issue| issue.message)
}

/// 解析并校验 JSON 请求体，返回显式提交的字段（未提交的字段不出现）。
pub(crate) fn request(
    model: &str,
    body: &[u8],
    content_type: Option<&str>,
) -> Result<Map<String, Value>, ApiError> {
    let value = json_body(body, content_type).map_err(|issue| ApiError::validation(vec![issue]))?;
    if !value.is_object() {
        return Err(ApiError::validation(vec![issue(
            vec![json!("body")],
            "Input should be a valid dictionary or object to extract fields from",
            "model_attributes_type",
        )]));
    }
    match submodel(model, &value, &[json!("body")]) {
        Ok(Some(fields)) => Ok(fields),
        Ok(None) => Err(ApiError::internal(&format!("请求体模型 {model} 未登记"))),
        Err(issues) => Err(ApiError::validation(issues)),
    }
}

/// 校验请求体里 `location` 处的模型，返回显式提交的字段；模型未登记时为 `None`。
pub(crate) fn submodel(
    model: &str,
    value: &Value,
    location: &[Value],
) -> Result<Option<Map<String, Value>>, Vec<ValidationIssue>> {
    let node = [
        document(),
        user_document(),
        media_document(),
        mcp_document(),
    ]
    .into_iter()
    .find_map(|document| document["requests"].get(model))
    .unwrap_or(&Value::Null);
    match check(node, value) {
        Ok(Some(Value::Object(fields))) => Ok(Some(fields)),
        Ok(_) => Ok(None),
        Err(issues) => Err(body_issues(issues, location)),
    }
}

/// 补上请求体里的位置。`FastAPI` 解析请求体时，非对象项的提示与直接校验模型不同。
fn body_issues(mut issues: Vec<ValidationIssue>, location: &[Value]) -> Vec<ValidationIssue> {
    for issue in &mut issues {
        issue.location.splice(0..0, location.iter().cloned());
        if issue.error_type == "model_type" {
            issue.error_type = "model_attributes_type";
            issue.message =
                "Input should be a valid dictionary or object to extract fields from".into();
        }
    }
    issues
}

/// 与某项系统配置（对象列表）同结构的请求体，返回各项显式提交的字段。
pub(crate) fn setting_body(
    key: &str,
    body: &[u8],
    content_type: Option<&str>,
) -> Result<Vec<Map<String, Value>>, ApiError> {
    let value = json_body(body, content_type).map_err(|issue| ApiError::validation(vec![issue]))?;
    let node = &document()["settings"][key]["schema"]["s"];
    match check(node, &value) {
        Ok(Some(Value::Array(items))) => Ok(items
            .into_iter()
            .filter_map(|item| match item {
                Value::Object(fields) => Some(fields),
                _ => None,
            })
            .collect()),
        Ok(_) => Err(ApiError::internal(&format!(
            "系统设置 {key} 没有登记校验结构"
        ))),
        Err(issues) => Err(ApiError::validation(body_issues(issues, &[json!("body")]))),
    }
}

/// `dict[str, Any]` 请求体。
pub(crate) fn object_body(
    body: &[u8],
    content_type: Option<&str>,
) -> Result<Map<String, Value>, ApiError> {
    match json_body(body, content_type) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(ApiError::validation(vec![issue(
            vec![json!("body")],
            "Input should be a valid dictionary",
            "dict_type",
        )])),
        Err(issue) => Err(ApiError::validation(vec![issue])),
    }
}

/// `Union[list, dict, bool, int, str] | None` 请求体：空体与 `null` 为空值。
pub(crate) fn scalar_or_container_body(
    body: &[u8],
    content_type: Option<&str>,
) -> Result<Value, ApiError> {
    static NODE: OnceLock<Value> = OnceLock::new();
    let node = NODE.get_or_init(|| {
        json!({"t": "union", "s": [
            {"label": "list[any]", "s": {"t": "list", "s": {"t": "any"}}},
            {"label": "dict[str,any]", "s": {"t": "dict", "v": {"t": "any"}}},
            {"label": "bool", "s": {"t": "bool"}},
            {"label": "int", "s": {"t": "int"}},
            {"label": "str", "s": {"t": "str"}},
        ]})
    });
    let value = match json_body(body, content_type) {
        Ok(value) => value,
        Err(issue) if issue.error_type == "missing" => return Ok(Value::Null),
        Err(issue) => return Err(ApiError::validation(vec![issue])),
    };
    check(node, &value)
        .map(|value| value.unwrap_or(Value::Null))
        .map_err(|mut issues| {
            for issue in &mut issues {
                issue.location.insert(0, json!("body"));
            }
            ApiError::validation(issues)
        })
}

/// pydantic `str(ValidationError)`，不带输入值与文档链接。
pub(crate) fn error_text(title: &str, issues: &[ValidationIssue]) -> String {
    use std::fmt::Write as _;
    let plural = if issues.len() == 1 { "" } else { "s" };
    let mut out = format!("{} validation error{plural} for {title}", issues.len());
    for issue in issues {
        let location: Vec<String> = issue
            .location
            .iter()
            .map(|part| match part {
                Value::String(name) if name.contains('.') => format!("`{name}`"),
                Value::String(name) => name.clone(),
                other => other.to_string(),
            })
            .collect();
        if !location.is_empty() {
            let _ = write!(out, "\n{}", location.join("."));
        }
        let _ = write!(out, "\n  {} [type={}]", issue.message, issue.error_type);
    }
    out
}

fn issue(
    location: Vec<Value>,
    message: impl Into<String>,
    error_type: &'static str,
) -> ValidationIssue {
    ValidationIssue {
        location,
        message: message.into(),
        error_type,
    }
}

type Checked = Result<Option<Value>, Vec<ValidationIssue>>;

/// 校验一个值；`Ok(None)` 只在结构未登记时出现。
fn check(node: &Value, value: &Value) -> Checked {
    let mut checker = Checker {
        location: Vec::new(),
        issues: Vec::new(),
        strict: false,
    };
    let out = checker.node(node, value);
    if checker.issues.is_empty() {
        Ok(out)
    } else {
        Err(checker.issues)
    }
}

struct Checker {
    location: Vec<Value>,
    issues: Vec<ValidationIssue>,
    strict: bool,
}

impl Checker {
    fn fail(&mut self, message: impl Into<String>, error_type: &'static str) -> Option<Value> {
        let location = self.location.clone();
        self.issues.push(issue(location, message, error_type));
        None
    }

    fn at(&mut self, part: Value, node: &Value, value: &Value) -> Option<Value> {
        self.location.push(part);
        let out = self.node(node, value);
        self.location.pop();
        out
    }

    fn node(&mut self, node: &Value, value: &Value) -> Option<Value> {
        match node["t"].as_str()? {
            "any" => Some(value.clone()),
            "nullable" if value.is_null() => Some(Value::Null),
            "nullable" => self.node(&node["s"], value),
            "bool" => self.boolean(value),
            "int" => self.integer(node, value),
            "float" => self.float(value),
            "str" => self.string(node, value),
            "literal" => {
                if is_choice(node, value) {
                    Some(value.clone())
                } else {
                    self.fail(choices_message(node), "literal_error")
                }
            }
            "media_source" => {
                match value
                    .as_str()
                    .and_then(mp_classify::analysis::media_source_value)
                {
                    Some(source) => Some(Value::String(source)),
                    None => self.fail(choices_message(node), "enum"),
                }
            }
            "list" => self.list(node, value),
            "tuple" => self.tuple(node, value),
            "dict" => self.dict(node, value),
            "union" => self.union(node, value),
            "model" => self.model(node, value),
            "fields" => self.fields(node, value, "ignore"),
            "before" => {
                let value = before(node["hook"].as_str().unwrap_or_default(), value);
                self.node(&node["s"], &value)
            }
            "after" => {
                let start = self.issues.len();
                let value = self.node(&node["s"], value)?;
                if self.issues.len() > start {
                    return None;
                }
                match after(node["hook"].as_str().unwrap_or_default(), value) {
                    Ok(value) => Some(value),
                    Err(message) => self.fail(format!("Value error, {message}"), "value_error"),
                }
            }
            _ => None,
        }
    }

    fn boolean(&mut self, value: &Value) -> Option<Value> {
        if let Value::Bool(_) = value {
            return Some(value.clone());
        }
        let fractional = value.as_f64().is_some_and(|number| number.fract() != 0.0);
        let error = match lax_bool(value) {
            Ok(flag) if !self.strict => return Some(Value::Bool(flag)),
            Err(error) if !self.strict && !fractional => error.0,
            _ => "bool_type",
        };
        self.fail(
            if error == "bool_parsing" {
                "Input should be a valid boolean, unable to interpret input"
            } else {
                "Input should be a valid boolean"
            },
            error,
        )
    }

    fn integer(&mut self, node: &Value, value: &Value) -> Option<Value> {
        let parsed = if value.is_null() || (self.strict && !value.is_i64()) {
            Err("int_type")
        } else {
            optional_int(Some(value)).map_err(|error| error.0)
        };
        let number = match parsed {
            Ok(Some(number)) => number,
            Ok(None) => return self.fail(int_message("int_type"), "int_type"),
            Err(error) => return self.fail(int_message(error), error),
        };
        if let Some(limit) = node["ge"].as_i64()
            && number < limit
        {
            return self.fail(
                format!("Input should be greater than or equal to {limit}"),
                "greater_than_equal",
            );
        }
        if let Some(limit) = node["le"].as_i64()
            && number > limit
        {
            return self.fail(
                format!("Input should be less than or equal to {limit}"),
                "less_than_equal",
            );
        }
        Some(json!(number))
    }

    fn float(&mut self, value: &Value) -> Option<Value> {
        let number = match value {
            Value::Number(number) => number.as_f64(),
            Value::Bool(flag) if !self.strict => Some(f64::from(u8::from(*flag))),
            Value::String(text) if !self.strict => {
                let Ok(number) = text.trim().replace('_', "").parse::<f64>() else {
                    return self.fail(
                        "Input should be a valid number, unable to parse string as a number",
                        "float_parsing",
                    );
                };
                Some(number)
            }
            _ => None,
        };
        match number {
            // JSON 没有 NaN 与无穷大，`mode="json"` 导出为 null。
            Some(number) => Some(json!(number)),
            None => self.fail("Input should be a valid number", "float_type"),
        }
    }

    fn string(&mut self, node: &Value, value: &Value) -> Option<Value> {
        let Value::String(text) = value else {
            return self.fail("Input should be a valid string", "string_type");
        };
        let length = text.chars().count() as u64;
        let characters = |limit: u64| if limit == 1 { "" } else { "s" };
        if let Some(limit) = node["min_length"].as_u64()
            && length < limit
        {
            return self.fail(
                format!(
                    "String should have at least {limit} character{}",
                    characters(limit)
                ),
                "string_too_short",
            );
        }
        if let Some(limit) = node["max_length"].as_u64()
            && length > limit
        {
            return self.fail(
                format!(
                    "String should have at most {limit} character{}",
                    characters(limit)
                ),
                "string_too_long",
            );
        }
        Some(value.clone())
    }

    fn list(&mut self, node: &Value, value: &Value) -> Option<Value> {
        let Value::Array(items) = value else {
            return self.fail("Input should be a valid list", "list_type");
        };
        if let Some(limit) = node["max_length"].as_u64()
            && items.len() as u64 > limit
        {
            return self.fail(
                format!(
                    "List should have at most {limit} item{} after validation, not {}",
                    if limit == 1 { "" } else { "s" },
                    items.len()
                ),
                "too_long",
            );
        }
        let checked: Vec<Option<Value>> = items
            .iter()
            .enumerate()
            .map(|(index, item)| self.at(json!(index), &node["s"], item))
            .collect();
        checked.into_iter().collect::<Option<_>>().map(Value::Array)
    }

    fn tuple(&mut self, node: &Value, value: &Value) -> Option<Value> {
        let Value::Array(items) = value else {
            return self.fail("Input should be a valid tuple", "tuple_type");
        };
        let nodes = node["s"].as_array()?;
        if items.len() > nodes.len() {
            return self.fail(
                format!(
                    "Tuple should have at most {} items after validation, not {}",
                    nodes.len(),
                    items.len()
                ),
                "too_long",
            );
        }
        let mut checked = Vec::with_capacity(nodes.len());
        for (index, node) in nodes.iter().enumerate() {
            checked.push(match items.get(index) {
                Some(item) => self.at(json!(index), node, item),
                None => self.missing(json!(index)),
            });
        }
        checked.into_iter().collect::<Option<_>>().map(Value::Array)
    }

    fn missing(&mut self, part: Value) -> Option<Value> {
        self.location.push(part);
        self.fail("Field required", "missing");
        self.location.pop();
        None
    }

    fn dict(&mut self, node: &Value, value: &Value) -> Option<Value> {
        let Value::Object(object) = value else {
            return self.fail("Input should be a valid dictionary", "dict_type");
        };
        let mut out = Map::new();
        for (key, item) in object {
            let name = self.dict_key(&node["k"], key);
            if let Some(item) = self.at(json!(key), &node["v"], item)
                && let Some(name) = name
            {
                out.insert(name, item);
            }
        }
        Some(Value::Object(out))
    }

    /// 字典的键；只有整数键需要校验，规范化为十进制写法。
    fn dict_key(&mut self, node: &Value, key: &str) -> Option<String> {
        if node["t"] != "int" {
            return Some(key.to_owned());
        }
        self.location.push(json!(key));
        let out = self.at(json!("[key]"), node, &json!(key));
        self.location.pop();
        out.map(|number| number.to_string())
    }

    /// 智能模式：先按严格模式逐项尝试，再按宽松模式取首个成功的分支；都失败时列出各分支的问题。
    fn union(&mut self, node: &Value, value: &Value) -> Option<Value> {
        let choices = node["s"].as_array()?;
        let strict = self.strict;
        let start = self.issues.len();
        for mode in [true, strict] {
            self.strict = mode;
            for choice in choices {
                let out = self.node(&choice["s"], value);
                let failed = self.issues.len() > start;
                self.issues.truncate(start);
                if !failed {
                    self.strict = strict;
                    return out;
                }
            }
        }
        for choice in choices {
            self.at(choice["label"].clone(), &choice["s"], value);
        }
        None
    }

    fn model(&mut self, node: &Value, value: &Value) -> Option<Value> {
        if !value.is_object() {
            return if node["attributes"] == true {
                self.fail(
                    "Input should be a valid dictionary or object to extract fields from",
                    "model_attributes_type",
                )
            } else {
                self.fail(
                    format!(
                        "Input should be a valid dictionary or instance of {}",
                        node["name"].as_str().unwrap_or_default()
                    ),
                    "model_type",
                )
            };
        }
        let mut inner = &node["s"];
        let mut value = value.clone();
        while inner["t"] == "before" {
            value = before(inner["hook"].as_str().unwrap_or_default(), &value);
            inner = &inner["s"];
        }
        self.fields(inner, &value, node["extra"].as_str().unwrap_or("ignore"))
    }

    fn fields(&mut self, node: &Value, value: &Value, extra: &str) -> Option<Value> {
        let Value::Object(object) = value else {
            return self.fail("Input should be a valid dictionary", "dict_type");
        };
        let fields = node["fields"].as_array()?;
        let mut out = Map::new();
        for field in fields {
            let name = field["n"].as_str()?;
            match object.get(name) {
                Some(item) => {
                    if let Some(item) = self.at(json!(name), &field["s"], item) {
                        out.insert(name.to_owned(), item);
                    }
                }
                None if field["req"] == true => {
                    self.missing(json!(name));
                }
                None => {}
            }
        }
        for (key, item) in object {
            if extra == "ignore" || fields.iter().any(|field| field["n"] == key.as_str()) {
                continue;
            }
            if extra == "forbid" {
                self.location.push(json!(key));
                self.fail("Extra inputs are not permitted", "extra_forbidden");
                self.location.pop();
            } else {
                out.insert(key.clone(), item.clone());
            }
        }
        Some(Value::Object(out))
    }
}

fn is_choice(node: &Value, value: &Value) -> bool {
    node["v"]
        .as_array()
        .is_some_and(|choices| choices.contains(value))
}

/// `Input should be 'a', 'b' or 'c'`。
fn choices_message(node: &Value) -> String {
    let choices: Vec<String> = node["v"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|choice| format!("'{choice}'"))
        .collect();
    let listed = match choices.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        Some((last, _)) => last.clone(),
        None => String::new(),
    };
    format!("Input should be {listed}")
}

/// 表单清空后保留为空值的订阅字段（`Subscribe.CLEARABLE_OPTIONAL_FIELDS`，加媒体身份与搜索间隔）。
const CLEARABLE_FIELDS: &[&str] = &[
    "media_source",
    "media_id",
    "search_interval",
    "filter",
    "include",
    "exclude",
    "quality",
    "resolution",
    "effect",
    "custom_words",
    "keyword",
    "save_path",
    "episode_group",
    "downloader",
    "media_category_id",
    "media_category",
];

/// 校验前的自定义转换。
fn before(hook: &str, value: &Value) -> Value {
    match (hook, value) {
        // `MediaServerConf.validate_sync_interval`：空值与无法取整的值为空，其余 `int()`。
        ("sync_interval", _) => {
            if value.is_null() || value == "" {
                Value::Null
            } else {
                py_int(value).map_or(Value::Null, |number| json!(number))
            }
        }
        // `Subscribe._normalize_legacy_note`：历史数据可能是一层或多层 JSON 字符串。
        ("note", Value::String(text)) => {
            let mut parsed = Value::String(text.clone());
            while let Value::String(text) = &parsed {
                match serde_json::from_str(text) {
                    Ok(next) => parsed = next,
                    Err(_) => return Value::Null,
                }
            }
            match parsed {
                Value::Array(items) => Value::Array(
                    items
                        .into_iter()
                        .filter(|item| item.is_boolean() || item.is_i64() || item.is_u64())
                        .collect(),
                ),
                _ => Value::Null,
            }
        }
        // `Subscribe._normalize_empty_strings`。
        ("empty_strings", Value::Object(object)) => Value::Object(
            object
                .iter()
                .filter_map(|(key, item)| {
                    if item != "" {
                        Some((key.clone(), item.clone()))
                    } else if CLEARABLE_FIELDS.contains(&key.as_str()) {
                        Some((key.clone(), Value::Null))
                    } else {
                        None
                    }
                })
                .collect(),
        ),
        // `MediaInfo._normalize_category_compatibility`：旧 `category` 归一为媒体库分类，两个字段保持相同。
        ("category", Value::Object(object)) => {
            let mut object = object.clone();
            let library = object
                .get("library_category")
                .filter(|value| !value.is_null() && *value != "");
            let library = library.or(object.get("category").filter(|value| py_truthy(value)));
            let library = library.cloned().unwrap_or_else(|| json!(""));
            object.insert("library_category".to_owned(), library.clone());
            object.insert("category".to_owned(), library);
            Value::Object(object)
        }
        // `OptionalMediaIdentityMixin._normalize_legacy_media_source`：旧 `source` 键迁移为 `media_source`。
        ("legacy_source", Value::Object(object)) => {
            let source = object
                .get("source")
                .and_then(Value::as_str)
                .filter(|source| mp_classify::analysis::media_source_value(source).is_some());
            match source {
                Some(source)
                    if !object.contains_key("media_source") && object.contains_key("media_id") =>
                {
                    let mut object = object.clone();
                    object.insert("media_source".to_owned(), json!(source));
                    Value::Object(object)
                }
                _ => value.clone(),
            }
        }
        _ => value.clone(),
    }
}

/// 校验后的自定义检查与派生字段。
fn after(hook: &str, value: Value) -> Result<Value, &'static str> {
    // `McpApiKeyCreateRequest._normalize_name`；分类的去重与排序在 `mp_auth::mcpkeys` 里做。
    if hook == "mcp_key_name" {
        let name = mp_config::py_strip(value.as_str().unwrap_or_default());
        return if name.is_empty() {
            Err("密钥名称不能为空")
        } else {
            Ok(json!(name))
        };
    }
    let Value::Object(mut object) = value else {
        return Ok(value);
    };
    match hook {
        // `OptionalMediaIdentityMixin._validate_optional_media_identity`。
        "identity" => {
            const PAIR: &str = "media_source 和 media_id 必须同时提供";
            let source = object.get("media_source");
            let id = object.get("media_id");
            if source.is_some() != id.is_some() {
                return Err(PAIR);
            }
            let id = id
                .and_then(Value::as_str)
                .map(|id| mp_config::py_strip(id).to_owned());
            if source.is_some_and(py_truthy) != id.as_ref().is_some_and(|id| !id.is_empty()) {
                return Err(PAIR);
            }
            if id.as_deref() == Some("0") {
                return Err("media_id 不能为 0");
            }
            if object.contains_key("media_id") {
                object.insert("media_id".to_owned(), json!(id));
            }
        }
        // `Subscribe._fill_completed_episode`：派生字段赋值后算作已设置，会出现在导出结果里。
        "completed_episode" if object.get("completed_episode").is_none_or(Value::is_null) => {
            let completed = mp_subscribe::view::completed_episode(&object);
            object.insert("completed_episode".to_owned(), json!(completed));
        }
        _ => {}
    }
    Ok(Value::Object(object))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contract(name: &str) -> Value {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../contracts/config_write")
            .join(name);
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// 键没有登记的节点类型或自定义转换时，结构导出与这里的实现不同步。
    #[test]
    fn every_node_is_supported() {
        fn walk(node: &Value, seen: &mut usize) {
            match node {
                Value::Object(object) => {
                    if let Some(kind) = object.get("t") {
                        *seen += 1;
                        assert!(
                            [
                                "any",
                                "nullable",
                                "bool",
                                "int",
                                "float",
                                "str",
                                "literal",
                                "media_source",
                                "list",
                                "tuple",
                                "dict",
                                "union",
                                "model",
                                "fields",
                                "before",
                                "after"
                            ]
                            .contains(&kind.as_str().unwrap()),
                            "{kind}"
                        );
                        if let Some(hook) = object.get("hook") {
                            assert!(
                                [
                                    "sync_interval",
                                    "note",
                                    "empty_strings",
                                    "legacy_source",
                                    "category",
                                    "identity",
                                    "completed_episode"
                                ]
                                .contains(&hook.as_str().unwrap()),
                                "{hook}"
                            );
                        }
                    }
                    object.values().for_each(|child| walk(child, seen));
                }
                Value::Array(items) => items.iter().for_each(|child| walk(child, seen)),
                _ => {}
            }
        }
        let mut seen = 0;
        walk(&document()["settings"], &mut seen);
        walk(&document()["requests"], &mut seen);
        walk(&user_document()["requests"], &mut seen);
        walk(&media_document()["requests"], &mut seen);
        assert!(seen > 100, "{seen}");
        assert_eq!(builtin_rules().len(), 35);
    }

    #[test]
    fn setting_values_match_python() {
        let contract = contract("values.json");
        let cases = contract["cases"].as_array().unwrap();
        assert_eq!(json!(cases.len()), contract["meta"]["cases"]);
        for case in cases {
            let key = case["key"].as_str().unwrap();
            let actual =
                crate::config_write::prepare_value(key, &Value::Null, case["value"].clone());
            match case.get("ok") {
                Some(expected) => {
                    assert_eq!(actual.as_ref(), Ok(expected), "{key} {}", case["value"]);
                }
                None => assert_eq!(
                    actual.unwrap_err(),
                    case["error"].as_str().unwrap(),
                    "{key} {}",
                    case["value"]
                ),
            }
        }
    }

    /// 官方版页面能选的「覆盖」与「质量升级」原样保存，退回官方版后还是同一个选择；不认识的照样拒绝。
    #[test]
    fn official_scraping_policies_are_kept() {
        let value =
            json!({"movie_nfo": "overwrite", "movie_poster": "always", "tv_nfo": "upgrade"});
        let saved = setting_value("ScrapingSwitchs", &value).unwrap();
        for (name, policy) in value.as_object().unwrap() {
            assert_eq!(&saved[name.as_str()], policy, "{name}");
        }
        assert!(setting_value("ScrapingSwitchs", &json!({"movie_nfo": "sometimes"})).is_err());
    }

    /// 图片偏好不在契约里，按自己的规则校验；多余的字段和取值照样拒绝。
    #[test]
    fn artwork_preferences_are_checked() {
        let value = json!({"names": {"movie_poster": ["poster", "folder", "poster"]}});
        let saved = setting_value("ScrapingArtwork", &value);
        assert_eq!(
            saved,
            Ok(json!({"names": {"movie_poster": ["poster", "folder"]}}))
        );
        for value in [
            json!({"names": {"movie_poster": ["../poster"]}}),
            json!({"names": {"movie_poster": []}}),
            json!({"sources": {"movie_poster": "douban"}}),
            json!({"preferences": {"poster_resolution": "8k"}}),
            json!({"unknown": {}}),
        ] {
            assert!(setting_value("ScrapingArtwork", &value).is_err(), "{value}");
        }
    }

    /// 校验失败的提示不带提交的值。
    #[test]
    fn errors_never_echo_the_submitted_value() {
        let secret = "synthetic-secret-value";
        for (key, value) in [
            ("Downloaders", json!([{"name": "qb", "config": secret}])),
            ("Notifications", json!([{"config": [secret]}])),
            ("Storages", json!([{"config": secret, "id": 1}])),
            ("SubscribeSearchStrategy", json!(secret)),
        ] {
            let error = setting_value(key, &value).unwrap_err();
            assert!(!error.contains(secret), "{error}");
        }
    }
}
