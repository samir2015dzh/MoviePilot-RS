//! 检查点分类快照（Python `app/application/classification/reference.py` 的
//! `EffectiveClassificationSnapshot`、`effective_classification_snapshot`、
//! `persisted_classification_snapshot`、`apply_persisted_classification_snapshot`，以及
//! `app/application/transfer/checkpoint.py` 的 `read_classification_snapshot`、
//! `legacy_classification_snapshot`）。

use mp_naming::category::validate_category_path;
use mp_recognize::MediaInfo;
use serde_json::{Map, Value, json};

use crate::codec::{JsonMap, stripped_text};
use crate::error::{TransferError, TransferResult};

/// 检查点分类快照的五个字段名（`CLASSIFICATION_SNAPSHOT_FIELDS`）。
pub const CLASSIFICATION_SNAPSHOT_FIELDS: [&str; 5] = [
    "category_id",
    "library_category",
    "classification_rule_id",
    "classification_policy_revision",
    "classification_source",
];

/// 一次已生效分类的稳定快照，不依赖当前活动策略。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClassificationSnapshot {
    /// 稳定分类标识；兼容路径可没有。
    pub category_id: Option<String>,
    /// 相对目录段；空表示未选择路径。
    pub category_path: Vec<String>,
    /// 命中的规则标识。
    pub rule_id: Option<String>,
    /// 生成快照时的策略版本。
    pub policy_revision: Option<i64>,
    /// 选择依据（规则、手动、历史快照、`legacy`）。
    pub source: Option<String>,
}

impl ClassificationSnapshot {
    /// 持久化使用的 POSIX 相对路径（`"/".join(category_path) or None`）。
    #[must_use]
    pub fn path(&self) -> Option<String> {
        (!self.category_path.is_empty()).then(|| self.category_path.join("/"))
    }

    /// 是否声明了稳定分类或兼容路径。
    #[must_use]
    pub fn selected(&self) -> bool {
        self.category_id.is_some() || !self.category_path.is_empty()
    }

    /// 五字段检查点对象（`classification_snapshot_payload`）。
    #[must_use]
    pub fn to_payload(&self) -> JsonMap {
        let mut out = Map::new();
        out.insert("category_id".into(), opt_text(self.category_id.as_deref()));
        out.insert("library_category".into(), opt_text(self.path().as_deref()));
        out.insert(
            "classification_rule_id".into(),
            opt_text(self.rule_id.as_deref()),
        );
        out.insert(
            "classification_policy_revision".into(),
            self.policy_revision.map_or(Value::Null, Value::from),
        );
        out.insert(
            "classification_source".into(),
            opt_text(self.source.as_deref()),
        );
        out
    }

    /// 领域分类选择（`ClassificationSelection` 的 JSON 形式）；空快照为 `None`。
    #[must_use]
    pub fn to_selection(&self) -> Option<Value> {
        self.selected().then(|| {
            json!({
                "category_id": self.category_id,
                "category_path": self.category_path,
                "rule_id": self.rule_id,
                "source": self.source,
            })
        })
    }
}

fn opt_text(value: Option<&str>) -> Value {
    value.map_or(Value::Null, |text| Value::String(text.to_owned()))
}

/// `_path_snapshot`：兼容字符串（按 `/` 拆分）或路径段数组，去空白、丢弃空段后校验。
#[must_use]
pub fn path_snapshot(value: Option<&Value>) -> (Vec<String>, Option<String>) {
    let raw: Vec<String> = match value {
        None | Some(Value::Null) => return (Vec::new(), None),
        Some(Value::String(text)) if text.is_empty() => return (Vec::new(), None),
        Some(Value::String(text)) => text.split('/').map(str::to_owned).collect(),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Value::String(text) = item else {
                    return (Vec::new(), Some("目录路径段必须是字符串".into()));
                };
                out.push(text.clone());
            }
            out
        }
        Some(_) => return (Vec::new(), Some("目录路径段必须是字符串".into())),
    };
    let segments: Vec<String> = raw
        .iter()
        .map(|segment| mp_media::text::py_strip(segment).to_owned())
        .filter(|segment| !segment.is_empty())
        .collect();
    match validate_category_path(&segments) {
        Ok(path) => (path, None),
        Err(message) => (Vec::new(), Some(message)),
    }
}

/// `int(value) if isinstance(value, (int, str)) else None`（无法解析的字符串为 `None`）。
fn revision_value(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => number.as_i64(),
        Value::String(text) => mp_config::parse_py_int(text).and_then(|v| i64::try_from(v).ok()),
        _ => None,
    }
}

/// `persisted_classification_snapshot`：从数据库标量构造安全历史快照。
#[must_use]
pub fn persisted_snapshot(
    category_id: Option<&Value>,
    category_path: Option<&Value>,
    rule_id: Option<&Value>,
    policy_revision: Option<&Value>,
    source: Option<&Value>,
) -> ClassificationSnapshot {
    let (path, error) = path_snapshot(category_path);
    let path = if error.is_some() { Vec::new() } else { path };
    let legacy = (!path.is_empty()).then(|| "legacy".to_owned());
    ClassificationSnapshot {
        category_id: stripped_text(category_id),
        rule_id: stripped_text(rule_id),
        policy_revision: revision_value(policy_revision),
        source: stripped_text(source).or(legacy),
        category_path: path,
    }
}

/// `read_classification_snapshot`：从检查点标量恢复安全分类快照，禁止路径穿越与描述性分类。
pub fn read_snapshot(
    payload: Option<&Value>,
    require_all_fields: bool,
) -> TransferResult<ClassificationSnapshot> {
    let Some(Value::Object(payload)) = payload else {
        return Err(TransferError::invalid("整理计划分类快照必须是 JSON 对象"));
    };
    if require_all_fields {
        if CLASSIFICATION_SNAPSHOT_FIELDS
            .iter()
            .any(|key| !payload.contains_key(*key))
        {
            return Err(TransferError::invalid("整理计划分类快照缺少必需字段"));
        }
        for key in [
            "category_id",
            "library_category",
            "classification_rule_id",
            "classification_source",
        ] {
            if payload
                .get(key)
                .is_some_and(|value| !value.is_null() && !value.is_string())
            {
                return Err(TransferError::invalid(format!(
                    "整理计划分类字段 {key} 必须是字符串或空值"
                )));
            }
        }
    }
    let raw_path = payload.get("library_category");
    if let Some(Value::String(text)) = raw_path
        && (text.starts_with('/') || text.starts_with('\\') || text.contains('\\'))
    {
        return Err(TransferError::invalid(
            "整理计划分类路径必须是 POSIX 相对路径",
        ));
    }
    let snapshot = persisted_snapshot(
        payload.get("category_id"),
        raw_path,
        payload.get("classification_rule_id"),
        payload.get("classification_policy_revision"),
        payload.get("classification_source"),
    );
    let raw_is_empty = match raw_path {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Array(items)) => items.is_empty(),
        Some(_) => false,
    };
    let path = snapshot.path();
    if !raw_is_empty && path.is_none() {
        return Err(TransferError::invalid("整理计划分类路径无效"));
    }
    if require_all_fields
        && let Some(Value::String(text)) = raw_path
        && !text.is_empty()
        && Some(text) != path.as_ref()
    {
        return Err(TransferError::invalid(
            "整理计划分类路径必须是规范 POSIX 相对路径",
        ));
    }
    match payload.get("classification_policy_revision") {
        None | Some(Value::Null) => {}
        Some(Value::String(_)) if snapshot.policy_revision.is_some() => {}
        Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {
            if snapshot.policy_revision.is_none() {
                return Err(revision_error());
            }
        }
        Some(_) => return Err(revision_error()),
    }
    Ok(snapshot)
}

fn revision_error() -> TransferError {
    TransferError::invalid("整理计划分类策略版本必须是整数或空值")
}

/// `legacy_classification_snapshot`：只从 v1 检查点自身的媒体载荷恢复分类；历史脏值返回空快照。
#[must_use]
pub fn legacy_snapshot(payload: &JsonMap) -> ClassificationSnapshot {
    let mut media = payload.get("resolved_mediainfo").and_then(Value::as_object);
    if media.is_none()
        && let Some(Value::Object(invocation)) = payload.get("provider_invocation")
    {
        media = invocation.get("mediainfo").and_then(Value::as_object);
    }
    let Some(media) = media else {
        return ClassificationSnapshot::default();
    };
    let classification = media.get("classification").and_then(Value::as_object);
    if let Some(effective) = classification
        .and_then(|c| c.get("effective"))
        .and_then(Value::as_object)
    {
        let candidate = json!({
            "category_id": effective.get("category_id").cloned().unwrap_or(Value::Null),
            "library_category": effective.get("category_path").cloned().unwrap_or(Value::Null),
            "classification_rule_id": effective.get("rule_id").cloned().unwrap_or(Value::Null),
            "classification_policy_revision": classification
                .and_then(|c| c.get("policy_revision"))
                .cloned()
                .unwrap_or(Value::Null),
            "classification_source": effective.get("source").cloned().unwrap_or(Value::Null),
        });
        return read_snapshot(Some(&candidate), false).unwrap_or_default();
    }
    let legacy_path = media
        .get("library_category")
        .filter(|value| crate::codec::truthy(Some(value)))
        .or_else(|| media.get("category"))
        .cloned()
        .unwrap_or(Value::Null);
    let source = if crate::codec::truthy(Some(&legacy_path)) {
        Value::String("legacy".into())
    } else {
        Value::Null
    };
    let candidate = json!({
        "category_id": null,
        "library_category": legacy_path,
        "classification_rule_id": null,
        "classification_policy_revision": null,
        "classification_source": source,
    });
    read_snapshot(Some(&candidate), false).unwrap_or_default()
}

/// `effective_classification_snapshot`：从最终媒体对象投影分类事实（不读描述性 `metadata_category`）。
#[must_use]
pub fn effective_snapshot(media: Option<&MediaInfo>) -> ClassificationSnapshot {
    let Some(media) = media else {
        return ClassificationSnapshot::default();
    };
    if let Some(classification) = media.classification().and_then(Value::as_object)
        && let Some(selection) = classification.get("effective").and_then(Value::as_object)
    {
        let (path, error) = path_snapshot(selection.get("category_path"));
        return ClassificationSnapshot {
            category_id: stripped_text(selection.get("category_id")),
            category_path: if error.is_some() { Vec::new() } else { path },
            rule_id: stripped_text(selection.get("rule_id")),
            policy_revision: Some(
                classification
                    .get("policy_revision")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            ),
            source: stripped_text(selection.get("source")),
        };
    }
    let mut legacy = media.get("library_category");
    if !crate::codec::truthy(legacy) {
        legacy = media.get("category");
    }
    let (path, error) = path_snapshot(legacy);
    let path = if error.is_some() { Vec::new() } else { path };
    ClassificationSnapshot {
        source: (!path.is_empty()).then(|| "legacy".to_owned()),
        category_path: path,
        ..ClassificationSnapshot::default()
    }
}

/// 分类选择的完整 JSON 形式（`ClassificationSelection.model_dump()`）。
fn selection_dump(value: Option<&Value>) -> Value {
    let Some(Value::Object(selection)) = value else {
        return Value::Null;
    };
    let field = |key: &str| selection.get(key).cloned().unwrap_or(Value::Null);
    json!({
        "category_id": field("category_id"),
        "category_path": selection.get("category_path").cloned().unwrap_or_else(|| json!([])),
        "rule_id": field("rule_id"),
        "source": field("source"),
    })
}

/// 分类结果的完整 JSON 形式（`ClassificationResult.model_dump()`，缺省字段取模型默认值）。
#[must_use]
pub fn classification_result_dump(result: &JsonMap) -> Value {
    json!({
        "recommended": selection_dump(result.get("recommended")),
        "effective": selection_dump(result.get("effective")),
        "labels": result.get("labels").cloned().unwrap_or_else(|| json!([])),
        "policy_revision": result.get("policy_revision").cloned().unwrap_or_else(|| json!(0)),
        "state": result.get("state").cloned().unwrap_or_else(|| json!("not_evaluated")),
    })
}

/// `apply_persisted_classification_snapshot`：把历史分类原样冻结到媒体副本。
#[must_use]
pub fn apply_snapshot(media: &MediaInfo, snapshot: &ClassificationSnapshot) -> MediaInfo {
    let mut frozen = media.clone();
    let Some(selection) = snapshot.to_selection() else {
        return frozen;
    };
    let result = if let Some(Value::Object(existing)) = media.classification() {
        let mut result = existing.clone();
        result.insert("effective".into(), selection);
        if let Some(revision) = snapshot.policy_revision {
            result.insert("policy_revision".into(), Value::from(revision));
        }
        classification_result_dump(&result)
    } else {
        json!({
            "recommended": null,
            "effective": selection,
            "labels": [],
            "policy_revision": snapshot.policy_revision.unwrap_or(0),
            "state": "complete",
        })
    };
    frozen.set_classification(Some(result), &snapshot.path().unwrap_or_default());
    frozen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_snapshot_normalizes_like_python() {
        let snapshot = persisted_snapshot(
            Some(&json!(" c ")),
            Some(&json!(" 电影 / 华语 ")),
            None,
            Some(&json!(" 12 ")),
            None,
        );
        assert_eq!(snapshot.category_id.as_deref(), Some("c"));
        assert_eq!(snapshot.path().as_deref(), Some("电影/华语"));
        assert_eq!(snapshot.policy_revision, Some(12));
        assert_eq!(snapshot.source.as_deref(), Some("legacy"));
    }

    #[test]
    fn read_snapshot_rejects_traversal() {
        let payload = json!({
            "category_id": null, "library_category": "../x", "classification_rule_id": null,
            "classification_policy_revision": null, "classification_source": null,
        });
        assert_eq!(
            read_snapshot(Some(&payload), true).unwrap_err().to_string(),
            "整理计划分类路径无效"
        );
    }
}
