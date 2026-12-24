//! 稳定分类 ID 引用（Python `app/application/classification/reference.py`）：目录配置的引用校验
//! （`validate_directory_classification_references`），以及写入载荷里分类 ID 与兼容路径快照的解析
//! （`ClassificationCategoryResolver.resolve`、`normalize_classification_reference_payload`）。

use mp_meta::identity::MUSIC_TYPE;
use serde_json::{Map, Value, json};

use crate::model::{Issue, Policy, ValidationResult};
use crate::pyval::{py_repr, py_strip, text_or_empty, truthy};
use crate::validation::category_path_violations;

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
        // 官方版的音乐目录指向读取时略去的音乐分类，不归这里检查。
        if raw_media_type.and_then(Value::as_str) == Some(MUSIC_TYPE) {
            continue;
        }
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

/// 分类引用解析后的状态（`ClassificationReferenceState`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceState {
    /// 稳定 ID 已在当前策略中解析成功。
    Resolved,
    /// 只有兼容路径快照。
    Legacy,
    /// 没有提供引用。
    Missing,
    /// 分类策略不可用。
    PolicyUnavailable,
    /// 分类已删除或不存在。
    CategoryMissing,
    /// 分类已禁用。
    CategoryDisabled,
    /// 分类属于其他媒体类型。
    MediaTypeMismatch,
    /// 路径无效。
    InvalidPath,
}

impl ReferenceState {
    /// Python 状态文本。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::Legacy => "legacy",
            Self::Missing => "missing",
            Self::PolicyUnavailable => "policy_unavailable",
            Self::CategoryMissing => "category_missing",
            Self::CategoryDisabled => "category_disabled",
            Self::MediaTypeMismatch => "media_type_mismatch",
            Self::InvalidPath => "invalid_path",
        }
    }
}

/// 一次分类引用解析的结果（`ClassificationCategoryResolution`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryResolution {
    /// 调用方提供或成功解析的稳定分类 ID。
    pub category_id: Option<String>,
    /// 可安全拼装的相对目录段；为空表示没有可用路径。
    pub path: Vec<String>,
    /// 解析状态。
    pub state: ReferenceState,
    /// 解析时采用的策略版本；未使用策略时为 0。
    pub policy_revision: i64,
    /// 降级或拒绝引用的原因。
    pub message: Option<String>,
}

impl CategoryResolution {
    /// 调用方是否提供了分类 ID 或路径快照。
    #[must_use]
    pub fn requested(&self) -> bool {
        self.category_id.is_some()
            || !self.path.is_empty()
            || self.state == ReferenceState::InvalidPath
    }

    /// 分类 ID 是否已在当前策略中解析成功。
    #[must_use]
    pub fn stable(&self) -> bool {
        self.state == ReferenceState::Resolved && self.category_id.is_some()
    }
}

/// `_path_snapshot`：把字符串或路径段列表转换为安全路径段。
fn path_snapshot(raw: Option<&Value>) -> Result<Vec<String>, String> {
    let segments: Vec<&str> = match raw {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::String(text)) if text.is_empty() => return Ok(Vec::new()),
        Some(Value::String(text)) => text.split('/').collect(),
        Some(Value::Array(items)) => items
            .iter()
            .map(Value::as_str)
            .collect::<Option<_>>()
            .ok_or("目录路径段必须是字符串")?,
        Some(_) => return Err("目录路径段必须是字符串".into()),
    };
    let segments = segments
        .into_iter()
        .map(py_strip)
        .filter(|segment| !segment.is_empty())
        .map(str::to_owned)
        .collect();
    checked_path(segments)
}

fn checked_path(segments: Vec<String>) -> Result<Vec<String>, String> {
    match category_path_violations(&segments).into_iter().next() {
        Some(violation) => Err(violation.message),
        None => Ok(segments),
    }
}

/// 优先解析稳定分类 ID；失败时只使用通过安全校验的路径快照
/// （`ClassificationCategoryResolver.resolve`）。`policy` 为 `None` 表示策略不可用。
#[must_use]
pub fn resolve_category_reference(
    policy: Option<&Policy>,
    category_id: Option<&Value>,
    path: Option<&Value>,
    media_type: Option<&Value>,
) -> CategoryResolution {
    let id = text_or_empty(category_id);
    let snapshot = path_snapshot(path);
    if id.is_empty() {
        let (path, state, message) = match snapshot {
            Err(error) => (Vec::new(), ReferenceState::InvalidPath, Some(error)),
            Ok(path) if path.is_empty() => (path, ReferenceState::Missing, None),
            Ok(path) => (path, ReferenceState::Legacy, None),
        };
        return CategoryResolution {
            category_id: None,
            path,
            state,
            policy_revision: 0,
            message,
        };
    }
    let policy_revision = policy.map_or(0, |policy| policy.revision);
    let (state, message) = match locate(policy, &id, classification_media_type(media_type)) {
        Ok(path) => {
            return CategoryResolution {
                category_id: Some(id),
                path,
                state: ReferenceState::Resolved,
                policy_revision,
                message: None,
            };
        }
        Err(failure) => failure,
    };
    let (path, state, message) = match snapshot {
        Ok(path) => (path, state, message),
        Err(error) => (
            Vec::new(),
            ReferenceState::InvalidPath,
            format!("{message}；路径快照无效：{error}"),
        ),
    };
    CategoryResolution {
        category_id: Some(id),
        path,
        state,
        policy_revision,
        message: Some(message),
    }
}

/// 在策略中定位启用且类型一致的分类，返回其当前路径，或降级状态与说明。
fn locate(
    policy: Option<&Policy>,
    id: &str,
    media_type: Option<&'static str>,
) -> Result<Vec<String>, (ReferenceState, String)> {
    let Some(policy) = policy else {
        return Err((
            ReferenceState::PolicyUnavailable,
            "分类策略不可用，已降级为兼容路径快照".into(),
        ));
    };
    let Some(category) = policy.categories.iter().find(|item| item.id == id) else {
        return Err((
            ReferenceState::CategoryMissing,
            format!("分类 {id} 已删除或不存在，已降级为兼容路径快照"),
        ));
    };
    if !category.enabled {
        return Err((
            ReferenceState::CategoryDisabled,
            format!("分类 {id} 已禁用，已降级为兼容路径快照"),
        ));
    }
    if let Some(media_type) = media_type
        && category.media_type != media_type
    {
        return Err((
            ReferenceState::MediaTypeMismatch,
            format!(
                "分类 {id} 属于 {}，与 {media_type} 不一致，已降级为兼容路径快照",
                category.media_type
            ),
        ));
    }
    checked_path(category.path.clone()).map_err(|error| {
        (
            ReferenceState::InvalidPath,
            format!("分类 {id} 的当前路径无效：{error}"),
        )
    })
}

/// 规范化写入载荷中的 `media_category_id` 与 `media_category`，保留“提交空 ID 即清空”的语义
/// （`normalize_classification_reference_payload`）。
///
/// # Errors
///
/// 提交的 ID 无法在当前策略中解析，或只提交路径而路径无效；错误文本与 Python `ValueError` 相同。
pub fn normalize_reference_payload(
    policy: Option<&Policy>,
    payload: &Map<String, Value>,
    media_type: Option<&Value>,
) -> Result<Map<String, Value>, String> {
    const ID_FIELD: &str = "media_category_id";
    const PATH_FIELD: &str = "media_category";
    let mut normalized = payload.clone();
    let has_id = normalized.contains_key(ID_FIELD);
    if !has_id && !normalized.contains_key(PATH_FIELD) {
        return Ok(normalized);
    }
    if has_id && text_or_empty(normalized.get(ID_FIELD)).is_empty() {
        normalized.insert(ID_FIELD.into(), Value::Null);
        normalized.insert(PATH_FIELD.into(), Value::Null);
        return Ok(normalized);
    }
    let resolution = resolve_category_reference(
        policy,
        normalized.get(ID_FIELD),
        normalized.get(PATH_FIELD),
        media_type,
    );
    if has_id && !resolution.stable() {
        return Err(resolution.message.unwrap_or_else(|| "分类 ID 无效".into()));
    }
    if !has_id && resolution.requested() && resolution.path.is_empty() {
        return Err(resolution.message.unwrap_or_else(|| "分类引用无效".into()));
    }
    let path = (!resolution.path.is_empty()).then(|| resolution.path.join("/"));
    normalized.insert(ID_FIELD.into(), Value::from(resolution.category_id));
    normalized.insert(PATH_FIELD.into(), Value::from(path));
    Ok(normalized)
}
