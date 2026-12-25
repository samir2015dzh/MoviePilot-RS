//! 分类词表与标准字段目录（Python `app/domain/classification/vocabulary.py`、`fields.py`、`sources.py`
//! 与内置默认策略）。
//!
//! 数据取自 `contracts/classification/vocabulary.json`（由导出脚本从 Python 常量生成），编译期嵌入。

use std::sync::LazyLock;

use indexmap::IndexMap;
use serde_json::Value;

use crate::model::{FieldDefinition, Policy, from_normalized};

/// 分类策略结构限制（`ClassificationPolicyLimits`）。
pub const MAX_CATEGORY_DEPTH: usize = 4;
/// 单个分类路径段最大长度。
pub const MAX_CATEGORY_SEGMENT_LENGTH: usize = 64;
/// 分类相对路径最大总长度。
pub const MAX_CATEGORY_PATH_LENGTH: usize = 240;
/// 条件树最大嵌套深度。
pub const MAX_CONDITION_DEPTH: usize = 3;
/// 单条规则最大叶子条件数量。
pub const MAX_CONDITIONS_PER_RULE: usize = 30;
/// 策略最大规则数量。
pub const MAX_RULES: usize = 1000;
/// 策略最大叶子条件总数。
pub const MAX_TOTAL_CONDITIONS: usize = MAX_RULES * MAX_CONDITIONS_PER_RULE;

/// 词表数据。
#[derive(Debug)]
pub struct Vocabulary {
    /// TMDB genre ID → 规范风格键。
    pub tmdb_genre_keys: IndexMap<String, String>,
    /// TMDB 组合 genre ID → 规范风格键列表。
    pub tmdb_composite_genre_keys: IndexMap<String, Vec<String>>,
    /// 风格名称别名 → 规范风格键。
    pub genre_key_aliases: IndexMap<String, String>,
    /// 国家名称别名 → ISO 代码。
    pub country_code_aliases: IndexMap<String, String>,
    /// 值类型 → 允许的操作符。
    pub value_type_operators: IndexMap<String, Vec<String>>,
    /// 标准字段定义（声明顺序）。
    pub standard_fields: Vec<FieldDefinition>,
    /// `media.countries` 的可选值（用于旧规则国家字段）。
    pub country_options: Value,
    /// 内置默认策略（revision 0）。
    pub default_policy: Policy,
    raw: Value,
}

const SOURCE: &str = include_str!("../../../contracts/classification/vocabulary.json");

/// 全局词表。
pub static VOCABULARY: LazyLock<Vocabulary> = LazyLock::new(|| {
    let raw: Value = serde_json::from_str(SOURCE).expect("vocabulary.json 是合法 JSON");
    Vocabulary {
        tmdb_genre_keys: from_normalized(raw["tmdb_genre_keys"].clone()),
        tmdb_composite_genre_keys: from_normalized(raw["tmdb_composite_genre_keys"].clone()),
        genre_key_aliases: from_normalized(raw["genre_key_aliases"].clone()),
        country_code_aliases: from_normalized(raw["country_code_aliases"].clone()),
        value_type_operators: from_normalized(raw["value_type_operators"].clone()),
        standard_fields: with_official_fields(from_normalized(raw["standard_fields"].clone())),
        country_options: raw["country_options"].clone(),
        default_policy: from_normalized(raw["default_policy"].clone()),
        raw,
    }
});

/// 契约导出之后官方版（v3.3.7 起）增加的影视字段：片名与关键词。识别链不取关键词，来源支持标为不可用。
fn with_official_fields(mut fields: Vec<FieldDefinition>) -> Vec<FieldDefinition> {
    let like = |id: &str| {
        let found = fields.iter().find(|field| field.id == id);
        found.expect("标准字段齐全").clone()
    };
    let support = |level: &str| {
        ["themoviedb", "douban"]
            .map(|source| (source.to_owned(), level.to_owned()))
            .into_iter()
            .collect()
    };
    let title = FieldDefinition {
        id: "media.title".to_owned(),
        label: "媒体标题".to_owned(),
        description: Some("标准媒体标题，可配合包含、前缀、后缀等条件按标题关键词分类".to_owned()),
        options: Vec::new(),
        source_support: support("native"),
        ..like("media.language")
    };
    let keywords = FieldDefinition {
        id: "media.keywords".to_owned(),
        label: "关键词".to_owned(),
        description: Some("当前版本不获取关键词，使用此条件的规则不会命中".to_owned()),
        source_support: support("unavailable"),
        ..like("media.companies")
    };
    let after_type = fields
        .iter()
        .position(|field| field.id == "media.type")
        .map_or(0, |index| index + 1);
    fields.insert(after_type, title);
    fields.push(keywords);
    fields
}

impl Vocabulary {
    /// 原始 JSON（契约测试比较用）。
    #[must_use]
    pub fn raw(&self) -> &Value {
        &self.raw
    }

    /// 标准字段 ID 集合中是否有此字段。
    #[must_use]
    pub fn is_standard(&self, field_id: &str) -> bool {
        self.standard_fields.iter().any(|f| f.id == field_id)
    }
}

/// `merge_field_definitions`：标准字段在前，按 ID 去重（先出现者保留）。
#[must_use]
pub fn merge_field_definitions(extra: &[FieldDefinition]) -> Vec<FieldDefinition> {
    let mut merged: Vec<FieldDefinition> = Vec::new();
    for definition in VOCABULARY.standard_fields.iter().chain(extra) {
        if merged.iter().any(|item| item.id == definition.id) {
            continue;
        }
        merged.push(definition.clone());
    }
    merged
}

/// `field_definition_map`。
#[must_use]
pub fn field_definition_map(extra: &[FieldDefinition]) -> IndexMap<String, FieldDefinition> {
    merge_field_definitions(extra)
        .into_iter()
        .map(|definition| (definition.id.clone(), definition))
        .collect()
}

/// 内置默认分类策略（`build_default_classification_policy`）。
#[must_use]
pub fn default_policy() -> Policy {
    VOCABULARY.default_policy.clone()
}
