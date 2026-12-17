//! 由冻结计划快照与整理结果提取整理历史写入事实（Python `app/application/transfer/history.py`
//! 的 `success_fields`、`failure_fields` 在 `restore_planned_task` 恢复的元数据与媒体信息上的取值）。
//!
//! 元数据与媒体信息以 `to_jsonable_python` 冻结快照的形式保存在计划中（元数据只有数据类字段），
//! 这里直接读取快照字段并按 Python 属性的派生规则计算名称与季集文本；分类优先取计划中的分类快照
//! （`apply_persisted_classification_snapshot` 之后 `effective_classification_snapshot` 的结果）。

use mp_history::write::{MediaFacts, MetaFacts, SourceFacts, TransferFacts};
use mp_storage::FileItem;
use serde_json::{Map, Value};

use crate::plan::PlanView;
use crate::transferinfo::{TransferInfo, item_json};

/// `FileItem.model_dump()`（Python 模式：纳秒时间为整数）。
#[must_use]
pub fn item_dump(item: &FileItem) -> Value {
    let mut value = item_json(item);
    convert_ns(&mut value);
    value
}

fn convert_ns(value: &mut Value) {
    let Value::Object(map) = value else {
        return;
    };
    for key in ["modify_time_ns", "change_time_ns"] {
        if let Some(Value::String(text)) = map.get(key)
            && let Ok(number) = text.parse::<i64>()
        {
            map.insert(key.into(), Value::from(number));
        }
    }
    if let Some(Value::Array(children)) = map.get_mut("children") {
        children.iter_mut().for_each(convert_ns);
    }
}

fn snapshot<'a>(plan: &'a PlanView, key: &str) -> Option<&'a Map<String, Value>> {
    plan.payload
        .get(key)
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
}

fn text(map: &Map<String, Value>, key: &str) -> Option<String> {
    match map.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
    }
}

fn int(map: &Map<String, Value>, key: &str) -> Option<i64> {
    map.get(key).and_then(Value::as_i64)
}

fn pad(value: i64) -> String {
    format!("{value:02}")
}

/// `MetaBase.season`（结束季存在时总是输出区间，与 Python 一致）。
fn season(map: &Map<String, Value>) -> String {
    match (int(map, "begin_season"), int(map, "end_season")) {
        (Some(begin), Some(end)) => format!("S{}-S{}", pad(begin), pad(end)),
        (Some(begin), None) => format!("S{}", pad(begin)),
        (None, _) if map.get("type").and_then(Value::as_str) == Some("电视剧") => "S01".into(),
        (None, _) => String::new(),
    }
}

/// `MetaBase.episode`。
fn episode(map: &Map<String, Value>) -> String {
    match (int(map, "begin_episode"), int(map, "end_episode")) {
        (Some(begin), Some(end)) => format!("E{}-E{}", pad(begin), pad(end)),
        (Some(begin), None) => format!("E{}", pad(begin)),
        (None, _) => String::new(),
    }
}

/// `normalize_media_source`：快照中的来源已是规范值，这里只兼容内置别名 `tmdb`。
fn media_source(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim().to_lowercase();
    match text.as_str() {
        "" => None,
        "tmdb" => Some("themoviedb".to_owned()),
        _ => Some(text),
    }
}

/// `resolve_media_identity(media=...)`。
fn identity(map: &Map<String, Value>) -> (Option<String>, Option<String>) {
    let source = media_source(map.get("media_source"));
    let id = match map.get("media_id") {
        Some(Value::String(s)) => Some(s.trim().to_owned()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    match (source, id) {
        (Some(source), Some(id)) if !id.is_empty() && id != "0" => (Some(source), Some(id)),
        _ => (None, None),
    }
}

/// `is_all_chinese`：除空格外全部是 CJK 统一表意文字（空串为真）。
fn is_all_chinese(value: &str) -> bool {
    value
        .chars()
        .all(|c| c == ' ' || ('\u{4e00}'..='\u{9fff}').contains(&c))
}

/// `MetaBase.name`：快照只保存数据类字段，名称由中英文名派生。
fn meta_name(meta: &Map<String, Value>) -> String {
    let cn_name = meta
        .get("cn_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let en_name = meta
        .get("en_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    match (cn_name, en_name) {
        (Some(cn), _) if is_all_chinese(cn) => cn.to_owned(),
        (_, Some(en)) => en.to_owned(),
        (Some(cn), None) => cn.to_owned(),
        (None, None) => String::new(),
    }
}

/// 元数据快照中的历史字段。
#[must_use]
pub fn meta_facts(plan: &PlanView) -> Option<MetaFacts> {
    let meta = snapshot(plan, "resolved_meta")?;
    let (media_source, media_id) = identity(meta);
    let season = season(meta);
    let episode = episode(meta);
    Some(MetaFacts {
        name: Some(meta_name(meta)).filter(|n| !n.is_empty()),
        season: Some(season),
        episode: Some(episode),
        year: text(meta, "year"),
        media_type: text(meta, "type"),
        media_source,
        media_id,
    })
}

fn trimmed(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `_path_snapshot`：字符串按 `/` 切分、数组逐段去空白，空段丢弃。
fn category_path(value: Option<&Value>) -> Option<String> {
    let segments: Vec<String> = match value? {
        Value::String(text) => text
            .split('/')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        Value::Array(items) => {
            let mut segments = Vec::new();
            for item in items {
                let segment = item.as_str()?.trim();
                if !segment.is_empty() {
                    segments.push(segment.to_owned());
                }
            }
            segments
        }
        _ => return None,
    };
    (!segments.is_empty()).then(|| segments.join("/"))
}

/// 最终分类标量（`classification_fields`）。
struct Classification {
    category_id: Option<String>,
    category: Option<String>,
    rule_id: Option<String>,
    policy_revision: Option<i32>,
    source: Option<String>,
}

fn revision(value: Option<&Value>) -> Option<i32> {
    value
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
}

/// 冻结分类快照优先（`apply_persisted_classification_snapshot`），否则读取媒体载荷自身的
/// 生效分类，再退回旧分类路径（`effective_classification_snapshot`）。
fn classification(plan: &PlanView, media: &Map<String, Value>) -> Classification {
    let media_classification = media.get("classification").and_then(Value::as_object);
    let media_revision =
        media_classification.map(|c| revision(c.get("policy_revision")).unwrap_or(0));
    if let Some(snapshot) = plan
        .payload
        .get("classification_snapshot")
        .and_then(Value::as_object)
    {
        let category_id = trimmed(snapshot, "category_id");
        let category = category_path(snapshot.get("library_category"));
        if category_id.is_some() || category.is_some() {
            return Classification {
                category_id,
                category,
                rule_id: trimmed(snapshot, "classification_rule_id"),
                policy_revision: Some(
                    revision(snapshot.get("classification_policy_revision"))
                        .or(media_revision)
                        .unwrap_or(0),
                ),
                source: trimmed(snapshot, "classification_source"),
            };
        }
    }
    if let Some(effective) = media_classification
        .and_then(|c| c.get("effective"))
        .and_then(Value::as_object)
    {
        return Classification {
            category_id: trimmed(effective, "category_id"),
            category: category_path(effective.get("category_path")),
            rule_id: trimmed(effective, "rule_id"),
            policy_revision: media_revision,
            source: trimmed(effective, "source"),
        };
    }
    let legacy = [media.get("library_category"), media.get("category")]
        .into_iter()
        .flatten()
        .find(|v| v.as_str().is_some_and(|s| !s.is_empty()));
    let category = category_path(legacy);
    Classification {
        category_id: None,
        source: category.as_ref().map(|_| "legacy".to_owned()),
        category,
        rule_id: None,
        policy_revision: None,
    }
}

/// 媒体信息快照中的历史字段。
#[must_use]
pub fn media_facts(plan: &PlanView) -> Option<MediaFacts> {
    let media = snapshot(plan, "resolved_mediainfo")?;
    let (media_source, media_id) = identity(media);
    let classification = classification(plan, media);
    Some(MediaFacts {
        media_type: text(media, "type").unwrap_or_default(),
        media_category_id: classification.category_id,
        category: classification.category,
        classification_rule_id: classification.rule_id,
        classification_policy_revision: classification.policy_revision,
        classification_source: classification.source,
        title: text(media, "title").filter(|t| !t.is_empty()),
        year: text(media, "year"),
        media_source,
        media_id,
        image: Some(
            text(media, "poster_path")
                .filter(|p| !p.is_empty())
                .map_or_else(String::new, |p| p.replace("original", "w500")),
        ),
        episode_group: text(media, "episode_group"),
    })
}

/// 源文件事实。
#[must_use]
pub fn source_facts(fileitem: &FileItem) -> SourceFacts {
    SourceFacts {
        path: fileitem
            .has_path()
            .then(|| fileitem.path_os().to_string_lossy().into_owned()),
        storage: fileitem.storage.clone(),
        fileitem: item_dump(fileitem),
    }
}

/// 整理结果事实。
#[must_use]
pub fn transfer_facts(info: &TransferInfo) -> TransferFacts {
    TransferFacts {
        target_item: info.target_item.as_ref().map(item_dump),
        target_path: info
            .target_item
            .as_ref()
            .and_then(|t| t.path.as_ref())
            .map(|p| p.to_string_lossy().into_owned()),
        target_storage: info.target_item.as_ref().and_then(|t| t.storage.clone()),
        message: info.message.clone(),
        overwrite_skipped: info.is_overwrite_skipped(),
        failure_stage: info.failure_stage.clone(),
        recovery_action: info.recovery_action.clone(),
        cleanup_status: info.cleanup_status.clone(),
        cleanup_error: info.cleanup_error.clone(),
        file_list: info
            .file_list
            .as_ref()
            .map_or(Value::Null, |l| Value::from(l.clone())),
    }
}
