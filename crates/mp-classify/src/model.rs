//! 分类模型（字段顺序与 `model_dump(mode="json")` 一致）。
//!
//! 结构校验由 [`crate::schema`] 完成；这里的类型只从规范化后的值反序列化，序列化结果即 Python 的
//! JSON 输出。

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::schema::{self, ErrorItem};

/// 稳定分类。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Category {
    /// 稳定分类 ID。
    pub id: String,
    /// 适用媒体类型。
    pub media_type: String,
    /// 显示名称。
    pub name: String,
    /// 相对媒体类型根目录的路径段。
    #[serde(default)]
    pub path: Vec<String>,
    /// 是否启用。
    #[serde(default = "yes")]
    pub enabled: bool,
    /// 默认附加标签。
    #[serde(default)]
    pub labels: Vec<String>,
}

fn yes() -> bool {
    true
}

/// 条件叶子。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Condition {
    /// 字段 ID。
    pub field: String,
    /// 操作符。
    pub operator: String,
    /// 期望值。
    #[serde(default)]
    pub value: Value,
}

impl Condition {
    /// 新建条件。
    #[must_use]
    pub fn new(field: &str, operator: &str, value: Value) -> Self {
        Self {
            field: field.to_owned(),
            operator: operator.to_owned(),
            value,
        }
    }
}

/// 条件组（`all`/`any`/`not` 恰好一个非空）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Group {
    /// 全部匹配。
    pub all: Option<Vec<Node>>,
    /// 至少一个匹配。
    pub any: Option<Vec<Node>>,
    /// 取反。
    #[serde(rename = "not")]
    pub not: Option<Box<Node>>,
}

impl Group {
    /// `all` 组。
    #[must_use]
    pub fn all(nodes: Vec<Node>) -> Self {
        Self {
            all: Some(nodes),
            any: None,
            not: None,
        }
    }

    /// `any` 组。
    #[must_use]
    pub fn any(nodes: Vec<Node>) -> Self {
        Self {
            all: None,
            any: Some(nodes),
            not: None,
        }
    }

    /// `(组名, 子节点)`；`not` 组的子节点最多一个。
    #[must_use]
    pub fn children(&self) -> (&'static str, Vec<&Node>) {
        if let Some(all) = &self.all {
            return ("all", all.iter().collect());
        }
        if let Some(any) = &self.any {
            return ("any", any.iter().collect());
        }
        ("not", self.not.iter().map(AsRef::as_ref).collect())
    }
}

/// 条件树节点。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Node {
    /// 叶子条件。
    Condition(Condition),
    /// 条件组。
    Group(Group),
}

impl Node {
    /// 树中全部叶子引用的字段 ID（深度优先，保留重复）。
    #[must_use]
    pub fn field_ids(&self) -> Vec<&str> {
        let mut out = Vec::new();
        self.collect_fields(&mut out);
        out
    }

    fn collect_fields<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            Self::Condition(condition) => out.push(&condition.field),
            Self::Group(group) => {
                for child in group.children().1 {
                    child.collect_fields(out);
                }
            }
        }
    }

    /// 全部叶子条件（深度优先）。
    #[must_use]
    pub fn leaves(&self) -> Vec<&Condition> {
        match self {
            Self::Condition(condition) => vec![condition],
            Self::Group(group) => group
                .children()
                .1
                .into_iter()
                .flat_map(Node::leaves)
                .collect(),
        }
    }
}

/// 规则命中目标。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Target {
    /// 目标分类。
    #[serde(default)]
    pub category_id: Option<String>,
    /// 附加标签。
    #[serde(default)]
    pub labels: Vec<String>,
}

/// 分类或标签规则。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    /// 稳定规则 ID。
    pub id: String,
    /// 显示名称。
    pub name: String,
    /// `category` 或 `label`。
    pub kind: String,
    /// 是否启用。
    #[serde(default = "yes")]
    pub enabled: bool,
    /// 顺序投影。
    #[serde(default)]
    pub priority: i64,
    /// 适用媒体类型。
    #[serde(default)]
    pub media_types: Vec<String>,
    /// 适用数据源（空为全部）。
    #[serde(default)]
    pub sources: Vec<String>,
    /// 条件树。
    pub when: Node,
    /// 命中目标。
    #[serde(default)]
    pub target: Target,
}

/// 分类策略。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    /// 结构版本（固定 2）。
    pub schema_version: i64,
    /// 修订号。
    pub revision: i64,
    /// 求值模式。
    pub mode: String,
    /// 跨来源补充模式。
    pub enrichment_mode: String,
    /// 分类。
    pub categories: Vec<Category>,
    /// 规则。
    pub rules: Vec<Rule>,
    /// 媒体类型兜底分类。
    pub fallbacks: IndexMap<String, String>,
    /// 字段值别名。
    pub field_aliases: IndexMap<String, IndexMap<String, String>>,
    /// 最后发布时间（pydantic JSON 形式）。
    pub updated_at: Option<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            schema_version: 2,
            revision: 0,
            mode: "first_match".into(),
            enrichment_mode: "primary_only".into(),
            categories: Vec::new(),
            rules: Vec::new(),
            fallbacks: IndexMap::new(),
            field_aliases: IndexMap::new(),
            updated_at: None,
        }
    }
}

impl Policy {
    /// 结构校验并解析。
    pub fn parse(value: &Value) -> Result<Self, Vec<ErrorItem>> {
        let normalized = schema::policy(value)?;
        Ok(from_normalized(normalized))
    }

    /// JSON 形式。
    #[must_use]
    pub fn to_value(&self) -> Value {
        to_value(self)
    }
}

/// 活动策略与历史。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyState {
    /// 活动策略。
    pub active: Policy,
    /// 历史（从新到旧，最多 10 个）。
    pub history: Vec<Policy>,
}

impl PolicyState {
    /// 结构校验并解析。
    pub fn parse(value: &Value) -> Result<Self, Vec<ErrorItem>> {
        Ok(from_normalized(schema::state(value)?))
    }
}

/// 媒体身份事实。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct IdentityFacts {
    /// 主身份来源。
    pub media_source: String,
    /// 来源原生 ID。
    pub media_id: String,
}

/// 通用媒体事实。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct MediaFacts {
    /// 媒体类型。
    #[serde(rename = "type")]
    pub media_type: String,
    /// 标题。
    pub title: Option<String>,
    /// 年份。
    pub year: Option<i64>,
    /// 语言。
    pub language: Option<String>,
    /// 国家或地区。
    pub countries: Option<Vec<String>>,
    /// 规范风格键。
    pub genre_keys: Option<Vec<String>>,
    /// 来源风格名称。
    pub genre_names: Option<Vec<String>>,
    /// 成人内容。
    pub adult: Option<bool>,
    /// 时长（分钟）。
    pub runtime: Option<i64>,
    /// 内容分级。
    pub content_rating: Option<String>,
    /// 出品公司。
    pub companies: Option<Vec<String>>,
    /// 电视台或平台。
    pub networks: Option<Vec<String>>,
}

/// 跨来源补充事实的提供者。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactSource {
    /// 提供事实的数据源。
    pub media_source: String,
    /// provider ID。
    pub provider_id: String,
    /// provider 名称。
    pub provider_name: String,
}

/// 分类事实。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Facts {
    /// 身份。
    pub identity: IdentityFacts,
    /// 通用事实。
    pub media: MediaFacts,
    /// 来源扩展事实。
    #[serde(default)]
    pub extensions: IndexMap<String, IndexMap<String, Value>>,
    /// 跨来源补充事实的来源。
    #[serde(default)]
    pub field_sources: IndexMap<String, FactSource>,
}

impl Facts {
    /// 结构校验并解析。
    pub fn parse(value: &Value) -> Result<Self, Vec<ErrorItem>> {
        Ok(from_normalized(schema::facts(value)?))
    }

    /// JSON 形式。
    #[must_use]
    pub fn to_value(&self) -> Value {
        to_value(self)
    }

    /// `(media_source, media_id, type)`。
    #[must_use]
    pub fn identity_key(&self) -> (String, String, String) {
        (
            self.identity.media_source.clone(),
            self.identity.media_id.clone(),
            self.media.media_type.clone(),
        )
    }
}

/// 分类选择。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Selection {
    /// 分类 ID。
    #[serde(default)]
    pub category_id: Option<String>,
    /// 路径快照。
    #[serde(default)]
    pub category_path: Vec<String>,
    /// 命中规则。
    #[serde(default)]
    pub rule_id: Option<String>,
    /// 选择来源（`automatic`/`fallback`/`manual`/`subscription`/`legacy`）。
    #[serde(default)]
    pub source: Option<String>,
}

/// 分类结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClassificationResult {
    /// 自动推荐。
    #[serde(default)]
    pub recommended: Option<Selection>,
    /// 生效结果。
    #[serde(default)]
    pub effective: Option<Selection>,
    /// 标签。
    #[serde(default)]
    pub labels: Vec<String>,
    /// 策略修订号。
    #[serde(default)]
    pub policy_revision: i64,
    /// 求值状态。
    #[serde(default = "not_evaluated")]
    pub state: String,
}

fn not_evaluated() -> String {
    "not_evaluated".into()
}

impl Default for ClassificationResult {
    fn default() -> Self {
        Self {
            recommended: None,
            effective: None,
            labels: Vec::new(),
            policy_revision: 0,
            state: not_evaluated(),
        }
    }
}

impl ClassificationResult {
    /// 从媒体信息里保存的 JSON 恢复（结构无效时为 `None`）。
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        if !value.is_object() {
            return None;
        }
        schema::result(value).ok().map(from_normalized)
    }

    /// `effective or recommended`。
    #[must_use]
    pub fn selection(&self) -> Option<&Selection> {
        self.effective.as_ref().or(self.recommended.as_ref())
    }

    /// JSON 形式。
    #[must_use]
    pub fn to_value(&self) -> Value {
        to_value(self)
    }
}

/// 条件求值记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConditionTrace {
    /// 字段。
    pub field: String,
    /// 操作符。
    pub operator: String,
    /// 期望值。
    pub expected: Value,
    /// 实际值。
    pub actual: Value,
    /// 补充来源。
    pub source: Option<FactSource>,
    /// 是否匹配。
    pub matched: bool,
    /// 条件位置。
    pub path: Vec<Value>,
}

/// 规则求值记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleTrace {
    /// 规则 ID。
    pub rule_id: String,
    /// 是否命中。
    pub matched: bool,
    /// 叶子条件记录。
    pub conditions: Vec<ConditionTrace>,
}

/// 求值提示。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluationWarning {
    /// 提示代码。
    pub code: String,
    /// 提示文本。
    pub message: String,
    /// 条件位置。
    pub path: Vec<Value>,
    /// 字段。
    pub field: Option<String>,
    /// 主身份来源。
    pub source: Option<String>,
}

/// 一次求值。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evaluation {
    /// 使用的事实。
    pub facts: Facts,
    /// 结果。
    pub result: ClassificationResult,
    /// 规则命中解释。
    pub trace: Vec<RuleTrace>,
    /// 提示。
    pub warnings: Vec<EvaluationWarning>,
}

/// 字段可选值。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldOption {
    /// 保存的值。
    pub value: Value,
    /// 显示文本。
    pub label: String,
}

/// 字段定义。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldDefinition {
    /// 字段 ID。
    pub id: String,
    /// 显示名称。
    pub label: String,
    /// 分组。
    #[serde(default = "default_group")]
    pub group: String,
    /// 说明。
    #[serde(default)]
    pub description: Option<String>,
    /// 值类型。
    pub value_type: String,
    /// 允许的操作符。
    #[serde(default)]
    pub operators: Vec<String>,
    /// 适用媒体类型。
    #[serde(default)]
    pub media_types: Vec<String>,
    /// 可选值。
    #[serde(default)]
    pub options: Vec<FieldOption>,
    /// 按来源的候选值。
    #[serde(default)]
    pub source_options: IndexMap<String, Vec<FieldOption>>,
    /// 是否允许自定义值。
    #[serde(default = "yes")]
    pub allow_custom_values: bool,
    /// 来源支持等级。
    #[serde(default)]
    pub source_support: IndexMap<String, String>,
    /// 是否可用于新规则。
    #[serde(default = "yes")]
    pub selectable: bool,
    /// 退役字段的替换字段。
    #[serde(default)]
    pub replacement_field: Option<String>,
}

fn default_group() -> String {
    "通用".into()
}

impl FieldDefinition {
    /// 唯一的 `extension` 来源。
    #[must_use]
    pub fn extension_sources(&self) -> Vec<&str> {
        self.source_support
            .iter()
            .filter(|(_, support)| *support == "extension")
            .map(|(source, _)| source.as_str())
            .collect()
    }
}

/// 校验问题。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Issue {
    /// `error` 或 `warning`。
    pub severity: String,
    /// 问题代码。
    pub code: String,
    /// 说明。
    pub message: String,
    /// 位置。
    pub path: Vec<Value>,
}

impl Issue {
    /// 新建问题。
    #[must_use]
    pub fn new(severity: &str, code: &str, message: impl Into<String>, path: Vec<Value>) -> Self {
        Self {
            severity: severity.to_owned(),
            code: code.to_owned(),
            message: message.into(),
            path,
        }
    }

    /// 是否为错误。
    #[must_use]
    pub fn is_error(&self) -> bool {
        self.severity == "error"
    }
}

/// 校验结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValidationResult {
    /// 是否可发布。
    pub valid: bool,
    /// 错误与警告。
    pub issues: Vec<Issue>,
}

impl ValidationResult {
    /// 按问题列表计算 `valid`。
    #[must_use]
    pub fn from_issues(issues: Vec<Issue>) -> Self {
        Self {
            valid: !issues.iter().any(Issue::is_error),
            issues,
        }
    }
}

/// 从规范化值反序列化（结构已由 [`crate::schema`] 保证）。
///
/// # Panics
///
/// 规范化值与类型不符时 panic（属于实现错误）。
#[must_use]
pub fn from_normalized<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("规范化后的值与模型结构一致")
}

/// 序列化为 JSON。
#[must_use]
pub fn to_value<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// 字符串切片转 JSON 路径。
#[must_use]
pub fn path(parts: &[&str]) -> Vec<Value> {
    parts.iter().map(|p| Value::from(*p)).collect()
}
