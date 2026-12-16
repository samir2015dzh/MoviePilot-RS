//! 目录配置对稳定分类 ID 的引用校验（Python `app/application/classification/reference.py` 的
//! `validate_directory_classification_references`）。

use serde_json::{Value, json};

use crate::model::{Issue, Policy, ValidationResult};
use crate::pyval::{py_repr, text_or_empty, truthy};

/// 一条目录引用。
struct DirectoryReference {
    index: usize,
    directory_name: String,
    category_id: String,
    media_type: Option<&'static str>,
}

/// `classification_media_type`：`电影`/`电视剧` 或 Agent 值（`movie`/`tv`）规范为分类媒体类型。
#[must_use]
pub fn classification_media_type(value: Option<&Value>) -> Option<&'static str> {
    let text = text_or_empty(value);
    match text.as_str() {
        "电影" => Some("电影"),
        "电视剧" => Some("电视剧"),
        _ => mp_recognize::identity::type_from_agent(&text).map(mp_meta::MediaType::as_str),
    }
}

fn reference_path(index: usize, tail: Option<&str>) -> Vec<Value> {
    let mut path = vec![json!("references"), json!("directories"), json!(index)];
    if let Some(tail) = tail {
        path.push(json!(tail));
    }
    path
}

/// `_directory_references`：从目录配置投影稳定引用，损坏配置给出诊断。
fn directory_references(raw: &Value) -> (Vec<DirectoryReference>, Vec<Issue>) {
    let items = match raw {
        Value::Null => return (Vec::new(), Vec::new()),
        Value::Array(items) => items,
        _ => {
            return (
                Vec::new(),
                vec![Issue::new(
                    "error",
                    "directory_reference_config_invalid",
                    "目录配置不是数组，无法验证稳定分类引用",
                    vec![json!("references"), json!("directories")],
                )],
            );
        }
    };
    let mut references = Vec::new();
    let mut issues = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let item = match item {
            Value::Null => continue,
            Value::Object(item) => item,
            _ => {
                issues.push(Issue::new(
                    "error",
                    "directory_reference_config_invalid",
                    format!("第 {} 项目录配置不是对象", index + 1),
                    reference_path(index, None),
                ));
                continue;
            }
        };
        let category_id = text_or_empty(item.get("media_category_id"));
        if category_id.is_empty() {
            continue;
        }
        let raw_media_type = item.get("media_type");
        let media_type = classification_media_type(raw_media_type);
        if let Some(raw) = raw_media_type.filter(|v| truthy(v))
            && media_type.is_none()
        {
            issues.push(Issue::new(
                "error",
                "referenced_category_media_type_mismatch",
                format!(
                    "第 {} 项目录引用分类 {category_id}，但媒体类型 {} 无效",
                    index + 1,
                    py_repr(raw)
                ),
                reference_path(index, Some("media_type")),
            ));
            continue;
        }
        references.push(DirectoryReference {
            index,
            directory_name: text_or_empty(item.get("name")),
            category_id,
            media_type,
        });
    }
    (references, issues)
}

/// `validate_directory_classification_references`：候选策略不能删除、禁用或改变目录引用分类的
/// 媒体类型。`raw_directories` 为系统配置 `Directories` 的值（不存在为 `null`）。
#[must_use]
pub fn validate_directory_references(policy: &Policy, raw_directories: &Value) -> ValidationResult {
    let (references, mut issues) = directory_references(raw_directories);
    for reference in references {
        let category = policy
            .categories
            .iter()
            .rev()
            .find(|category| category.id == reference.category_id);
        let path = reference_path(reference.index, Some("media_category_id"));
        let owner = if reference.directory_name.is_empty() {
            format!("第 {} 项目录", reference.index + 1)
        } else {
            reference.directory_name.clone()
        };
        let id = &reference.category_id;
        let Some(category) = category else {
            issues.push(Issue::new(
                "error",
                "referenced_category_missing",
                format!("目录 {owner} 引用的分类 {id} 不存在，请先解除目录引用"),
                path,
            ));
            continue;
        };
        if !category.enabled {
            issues.push(Issue::new(
                "error",
                "referenced_category_disabled",
                format!("目录 {owner} 引用的分类 {id} 已被禁用，请先解除目录引用"),
                path,
            ));
            continue;
        }
        if let Some(media_type) = reference.media_type
            && category.media_type != media_type
        {
            issues.push(Issue::new(
                "error",
                "referenced_category_media_type_mismatch",
                format!(
                    "目录 {owner} 的媒体类型为 {media_type}，但分类 {id} 已变为 {}",
                    category.media_type
                ),
                path,
            ));
        }
    }
    ValidationResult::from_issues(issues)
}
