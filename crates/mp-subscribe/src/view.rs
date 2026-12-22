//! 订阅公开视图（Python `app/schemas/subscribe.py` 的 `Subscribe` 响应投影）与执行状态端口。

use std::collections::HashMap;

use mp_media::text::{is_py_space, parse_py_int};
use mp_recognize::identity::{is_ascii_digits, normalize_source_value, py_strip};
use serde_json::{Map, Value, json};

use crate::error::{SubscribeError, SubscribeResult};
use crate::lookup::BoxFuture;
use crate::priority::TV;

/// 提交空串时保留为显式清空（`None`）的可选设置（`CLEARABLE_OPTIONAL_FIELDS`）。
pub const CLEARABLE_FIELDS: [&str; 13] = [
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

/// 公共写入接口忽略的系统字段与运行事实（`PUBLIC_WRITE_EXCLUDED_FIELDS`）。
pub const WRITE_EXCLUDED_FIELDS: [&str; 19] = [
    "id",
    "poster",
    "backdrop",
    "vote",
    "description",
    "lack_episode",
    "completed_episode",
    "note",
    "state",
    "last_update",
    "username",
    "current_priority",
    "episode_priority",
    "date",
    "classification_rule_id",
    "classification_policy_revision",
    "classification_source",
    "execution_status",
    "last_search",
];

/// 字段的 JSON 形状。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// `Optional[str]`。
    Text,
    /// `Optional[int]`。
    Int,
    /// `Optional[float]`。
    Float,
    /// `Optional[List[int]]`。
    IntList,
    /// `Optional[List[str]]`。
    TextList,
    /// `Optional[Dict[str, int]]`。
    IntMap,
    /// `Optional[MediaSource]`。
    Source,
    /// 执行状态对象（只用于响应）。
    Status,
}

/// 公开字段及形状，按响应顺序；`manual_total_episode` 与 `activity_key` 不对外输出。
pub const VIEW_FIELDS: [(&str, FieldKind); 46] = [
    ("id", FieldKind::Int),
    ("name", FieldKind::Text),
    ("year", FieldKind::Text),
    ("type", FieldKind::Text),
    ("search_interval", FieldKind::Int),
    ("last_search", FieldKind::Text),
    ("keyword", FieldKind::Text),
    ("media_source", FieldKind::Source),
    ("media_id", FieldKind::Text),
    ("season", FieldKind::Int),
    ("poster", FieldKind::Text),
    ("backdrop", FieldKind::Text),
    ("vote", FieldKind::Float),
    ("description", FieldKind::Text),
    ("filter", FieldKind::Text),
    ("include", FieldKind::Text),
    ("exclude", FieldKind::Text),
    ("quality", FieldKind::Text),
    ("resolution", FieldKind::Text),
    ("effect", FieldKind::Text),
    ("total_episode", FieldKind::Int),
    ("start_episode", FieldKind::Int),
    ("lack_episode", FieldKind::Int),
    ("completed_episode", FieldKind::Int),
    ("note", FieldKind::IntList),
    ("state", FieldKind::Text),
    ("last_update", FieldKind::Text),
    ("username", FieldKind::Text),
    ("sites", FieldKind::IntList),
    ("downloader", FieldKind::Text),
    ("best_version", FieldKind::Int),
    ("best_version_full", FieldKind::Int),
    ("current_priority", FieldKind::Int),
    ("episode_priority", FieldKind::IntMap),
    ("save_path", FieldKind::Text),
    ("search_imdbid", FieldKind::Int),
    ("date", FieldKind::Text),
    ("custom_words", FieldKind::Text),
    ("media_category_id", FieldKind::Text),
    ("media_category", FieldKind::Text),
    ("classification_rule_id", FieldKind::Text),
    ("classification_policy_revision", FieldKind::Int),
    ("classification_source", FieldKind::Text),
    ("filter_groups", FieldKind::TextList),
    ("episode_group", FieldKind::Text),
    ("execution_status", FieldKind::Status),
];

/// 订阅当前执行状态的来源（Python `SubscriptionExecutionStatusService.for_subscriptions`，工单 #75）。
pub trait ExecutionStatusSource: Send + Sync {
    /// 给定订阅的当前执行状态（`SubscriptionExecutionStatus` 的 JSON 对象）；没有执行记录的订阅不出现。
    fn for_subscriptions<'a>(
        &'a self,
        subscribe_ids: &'a [i64],
    ) -> BoxFuture<'a, Result<HashMap<i64, Value>, String>>;
}

/// 执行队列接入前的状态来源：没有执行记录。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoExecutionStatus;

impl ExecutionStatusSource for NoExecutionStatus {
    fn for_subscriptions<'a>(
        &'a self,
        _subscribe_ids: &'a [i64],
    ) -> BoxFuture<'a, Result<HashMap<i64, Value>, String>> {
        Box::pin(async { Ok(HashMap::new()) })
    }
}

/// 省略时的默认值。
#[must_use]
pub fn default_value(field: &str) -> Value {
    match field {
        "vote" => json!(0.0),
        "total_episode" | "start_episode" | "lack_episode" | "search_imdbid" => json!(0),
        "sites" | "filter_groups" => json!([]),
        _ => Value::Null,
    }
}

/// 归一旧文本型 `note`（`_normalize_legacy_note`）：逐层解码 JSON 字符串，列表只保留整数，其余为空值。
#[must_use]
pub fn normalize_note(value: &Value) -> Value {
    if !value.is_string() {
        return value.clone();
    }
    let mut parsed = value.clone();
    while let Value::String(text) = &parsed {
        match serde_json::from_str(text.trim_matches(is_py_space)) {
            Ok(next) => parsed = next,
            Err(_) => return Value::Null,
        }
    }
    match parsed {
        Value::Array(items) => items
            .into_iter()
            .filter(|item| item.is_boolean() || item.is_i64() || item.is_u64())
            .collect(),
        _ => Value::Null,
    }
}

/// 提交或读取的空串归一（`_normalize_empty_strings`）：媒体身份、搜索周期与可清空设置转为空值，
/// 其余字段视为没有提供。
pub fn normalize_empty_strings(data: &mut Map<String, Value>) {
    data.retain(|key, value| {
        if value.as_str() != Some("") {
            return true;
        }
        let clear = matches!(
            key.as_str(),
            "media_source" | "media_id" | "search_interval"
        ) || CLEARABLE_FIELDS.contains(&key.as_str());
        if clear {
            *value = Value::Null;
        }
        clear
    });
}

/// pydantic 宽松整数：整数、布尔、整值浮点与整数文本。
fn lax_int(value: &Value) -> Option<Value> {
    match value {
        Value::Bool(flag) => Some(json!(i64::from(*flag))),
        Value::Number(number) if number.is_f64() =>
        {
            #[allow(clippy::cast_possible_truncation)]
            number
                .as_f64()
                .filter(|f| f.fract() == 0.0)
                .map(|f| json!(f as i64))
        }
        Value::Number(_) => Some(value.clone()),
        Value::String(text) => parse_py_int(text).map(Value::from),
        _ => None,
    }
}

/// 按形状校验并转换一个已存储的值；形状不符为 `None`（Python 抛出校验错误，接口 500）。
fn coerce(kind: FieldKind, value: &Value) -> Option<Value> {
    if value.is_null() {
        return Some(Value::Null);
    }
    match kind {
        FieldKind::Text => value.is_string().then(|| value.clone()),
        FieldKind::Int => lax_int(value),
        FieldKind::Float => value.as_f64().map(|f| json!(f)),
        FieldKind::IntList => value
            .as_array()?
            .iter()
            .map(lax_int)
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        FieldKind::TextList => value
            .as_array()?
            .iter()
            .all(Value::is_string)
            .then(|| value.clone()),
        FieldKind::IntMap => value
            .as_object()?
            .iter()
            .map(|(key, value)| Some((key.clone(), lax_int(value)?)))
            .collect::<Option<Map<_, _>>>()
            .map(Value::Object),
        FieldKind::Source => normalize_source_value(Some(value)).map(Value::from),
        FieldKind::Status => Some(value.clone()),
    }
}

fn int(view: &Map<String, Value>, field: &str) -> i64 {
    view.get(field).and_then(Value::as_i64).unwrap_or(0)
}

/// “已完成”集数派生值（`compute_subscribe_completed_episode`）；不是电视剧或没有总集数时为 `None`。
#[must_use]
pub fn completed_episode(view: &Map<String, Value>) -> Option<i64> {
    let total = int(view, "total_episode");
    if view.get("type").and_then(Value::as_str) != Some(TV) || total == 0 {
        return None;
    }
    let start = match int(view, "start_episode") {
        0 => 1,
        start => start,
    };
    if int(view, "best_version") == 0 {
        return Some((total - int(view, "lack_episode")).max(0));
    }
    let skipped = (start - 1).max(0).min(total);
    let current = view.get("current_priority").and_then(Value::as_i64);
    if int(view, "best_version_full") != 0 {
        let targets = if current == Some(100) {
            (total - start + 1).max(0)
        } else {
            0
        };
        return Some((skipped + targets).min(total));
    }
    let priorities = view
        .get("episode_priority")
        .and_then(Value::as_object)
        .filter(|map| !map.is_empty());
    let completed = match (priorities, current) {
        (Some(map), _) => map
            .iter()
            .filter(|(key, value)| {
                value.as_i64() == Some(100)
                    && is_ascii_digits(key)
                    && parse_py_int(key).is_some_and(|episode| (start..=total).contains(&episode))
            })
            .count(),
        // 只有整体优先级的洗版快照：视为目标范围内每集都是该优先级
        (None, Some(100)) => usize::try_from(total - start + 1).unwrap_or(0),
        (None, _) => 0,
    };
    Some(skipped + i64::try_from(completed).unwrap_or(i64::MAX))
}

/// 把快照字典投影为公开视图（Python `Subscribe.model_validate(record.to_dict())`）；
/// 空字典得到空订阅。
///
/// # Errors
///
/// 存储值的形状不符合公开字段类型，或媒体身份不成对。
pub fn public_view(info: &Map<String, Value>) -> SubscribeResult<Map<String, Value>> {
    let mut data = info.clone();
    if let Some(note) = data.get_mut("note") {
        *note = normalize_note(note);
    }
    normalize_empty_strings(&mut data);
    let mut view = Map::new();
    for (field, kind) in &VIEW_FIELDS {
        let value = match data.get(*field) {
            Some(value) => coerce(*kind, value)
                .ok_or_else(|| SubscribeError::Json(format!("订阅字段 {field} 的值无效")))?,
            None => default_value(field),
        };
        view.insert((*field).to_owned(), value);
    }
    if view["search_interval"]
        .as_i64()
        .is_some_and(|hours| !(1..=8760).contains(&hours))
    {
        return Err(SubscribeError::Json(
            "订阅字段 search_interval 的值无效".into(),
        ));
    }
    let media_id = view["media_id"].as_str().map(py_strip).map(str::to_owned);
    let has_id = media_id.as_deref().is_some_and(|id| !id.is_empty());
    if view["media_source"].is_null() == has_id || media_id.as_deref() == Some("0") {
        return Err(SubscribeError::Json(
            "media_source 和 media_id 必须同时提供".into(),
        ));
    }
    view["media_id"] = Value::from(media_id);
    if view["completed_episode"].is_null() {
        view["completed_episode"] = Value::from(completed_episode(&view));
    }
    Ok(view)
}

/// 批量附加当前执行状态（Python `_attach_execution_status`）；没有执行记录的订阅保持空值。
///
/// # Errors
///
/// 读取执行状态失败。
pub async fn attach_execution_status(
    views: &mut [Map<String, Value>],
    source: &dyn ExecutionStatusSource,
) -> Result<(), String> {
    let ids: Vec<i64> = views
        .iter()
        .filter_map(|view| view.get("id").and_then(Value::as_i64))
        .collect();
    let mut statuses = source.for_subscriptions(&ids).await?;
    for view in views {
        if let Some(id) = view.get("id").and_then(Value::as_i64)
            && let Some(status) = statuses.remove(&id)
        {
            view.insert("execution_status".to_owned(), status);
        }
    }
    Ok(())
}
