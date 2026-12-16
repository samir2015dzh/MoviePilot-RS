//! 分类预览与近期历史影响分析（Python `app/application/classification/analysis.py` 与
//! `app/api/endpoints/classification.py` 的历史详情读取）。

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use futures_util::StreamExt as _;
use indexmap::IndexMap;
use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use regex::Regex;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

use crate::enrichment::BoxFuture;
use crate::execution::{ClassificationExecution, evaluate_facts};
use crate::facts::{Extensions, FactsError, build_facts};
use crate::model::{ClassificationResult, Evaluation, Facts, FieldDefinition, Policy};
use crate::pyval::{casefold, enum_text, is_digits, is_scalar, prefix, text_or_empty};
use crate::runtime::{ClassificationRuntime, RuntimeError};
use crate::schema::format_timestamp;
use crate::vocabulary::field_definition_map;

const UNCLASSIFIED: &str = "__unclassified__";
const RESOLVE_CONCURRENCY: usize = 3;
const BUILTIN_SOURCES: [&str; 6] = ["themoviedb", "douban", "bangumi", "anilist", "imdb", "tvdb"];

static SOURCE_IDENTIFIER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9._-]{0,63}$").expect("来源标识正则有效"));

/// 按来源与编号重新读取完整媒体详情（Python `MediaChain().async_recognize_media`）。
pub trait MediaLookup: Send + Sync {
    /// 读取一条媒体详情；没有结果为 `Ok(None)`。
    fn recognize<'a>(
        &'a self,
        media_source: &'a str,
        media_id: &'a str,
        media_type: MediaType,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>>;
}

// ---------------------------------------------------------------------------
// 预览
// ---------------------------------------------------------------------------

/// 预览输入（规范化后的 `ClassificationPreviewRequest.input`）。
#[derive(Debug, Clone)]
pub enum PreviewInput {
    /// 兼容事实。
    Facts(Box<Facts>),
    /// 媒体详情载荷。
    Media(Map<String, Value>),
}

impl PreviewInput {
    /// 由规范化后的请求体字段构造。
    #[must_use]
    pub fn from_normalized(input: &Value) -> Self {
        if input["kind"] == "media" {
            Self::Media(input["media"].as_object().cloned().unwrap_or_default())
        } else {
            Self::Facts(Box::new(crate::model::from_normalized(
                input["facts"].clone(),
            )))
        }
    }
}

/// pydantic 宽松 `bool`。
fn lax_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => match number.as_f64() {
            Some(0.0) => Some(false),
            Some(1.0) => Some(true),
            _ => None,
        },
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            _ => None,
        },
        _ => None,
    }
}

/// pydantic 宽松 `int`（整数、整值浮点数、十进制整数字符串）。
fn lax_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|f| f.fract() == 0.0 && f.abs() < 9.0e15)
                .map(|f| {
                    #[allow(clippy::cast_possible_truncation)]
                    let n = f as i64;
                    n
                })
        }),
        Value::String(text) => mp_config::parse_py_int(text).and_then(|n| i64::try_from(n).ok()),
        _ => None,
    }
}

fn optional_str(value: Option<&Value>) -> bool {
    matches!(value, None | Some(Value::Null | Value::String(_)))
}

fn optional_str_list(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Array(items)) => items.iter().all(Value::is_string),
        _ => false,
    }
}

/// 规范化内置或插件来源（`MediaSource(value)`）；无效为 `None`。
#[must_use]
pub fn media_source_value(value: &str) -> Option<String> {
    let normalized = casefold(crate::pyval::py_strip(value));
    let normalized = if normalized == "tmdb" {
        "themoviedb".to_owned()
    } else {
        normalized
    };
    (BUILTIN_SOURCES.contains(&normalized.as_str()) || SOURCE_IDENTIFIER.is_match(&normalized))
        .then_some(normalized)
}

/// `_preview_media`：载荷的分类相关字段符合 `schemas.MediaInfo` 时按其规则转换（来源规范化、
/// `adult` 缺省 `false`、`runtime` 宽松整数）；否则原样使用（Python 退回 `SimpleNamespace`）。
fn preview_media(payload: &Map<String, Value>) -> MediaInfo {
    let mut fields = payload.clone();
    let source_ok = match payload.get("media_source") {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(text)) => media_source_value(text).map(Some),
        Some(_) => None,
    };
    let schema_ok = source_ok.is_some()
        && [
            "type",
            "title",
            "year",
            "media_id",
            "original_language",
            "content_rating",
        ]
        .iter()
        .all(|key| optional_str(payload.get(*key)))
        && optional_str_list(payload.get("origin_country"))
        && payload
            .get("adult")
            .is_none_or(|v| v.is_null() || lax_bool(v).is_some())
        && payload
            .get("runtime")
            .is_none_or(|v| v.is_null() || lax_int(v).is_some())
        && payload
            .get("tmdb_info")
            .is_none_or(|v| v.is_null() || v.is_object());
    if schema_ok {
        if let Some(Some(source)) = source_ok {
            fields.insert("media_source".into(), Value::String(source));
        }
        let adult = match payload.get("adult") {
            None => Value::Bool(false),
            Some(value) => lax_bool(value).map_or(Value::Null, Value::Bool),
        };
        fields.insert("adult".into(), adult);
        if let Some(runtime) = payload.get("runtime").and_then(lax_int) {
            fields.insert("runtime".into(), json!(runtime));
        }
    }
    let mut media = MediaInfo::new();
    for (key, value) in fields {
        media.set(&key, value);
    }
    if !payload.contains_key("tmdb_info") {
        media.set("tmdb_info", Value::Null);
    }
    media
}

/// `_media_extension_facts`：按 `extensions.<source>.<field>` 整理媒体携带的扩展事实。
fn media_extension_facts(media: &MediaInfo, extra_fields: &[FieldDefinition]) -> Extensions {
    let Some(raw) = media.get("classification_facts").and_then(Value::as_object) else {
        return Extensions::new();
    };
    let definitions = field_definition_map(extra_fields);
    let mut extensions = Extensions::new();
    for (raw_field, value) in raw {
        let field_id = crate::pyval::py_strip(raw_field);
        if !field_id.starts_with("extensions.") {
            continue;
        }
        let allowed = is_scalar(value)
            || value
                .as_array()
                .is_some_and(|items| items.iter().all(is_scalar));
        if !allowed {
            continue;
        }
        let Some(definition) = definitions.get(field_id) else {
            let parts: Vec<&str> = field_id.splitn(3, '.').collect();
            if parts.len() != 3 || parts[1].is_empty() || parts[2].is_empty() {
                continue;
            }
            extensions
                .entry(parts[1].to_owned())
                .or_default()
                .insert(parts[2].to_owned(), value.clone());
            continue;
        };
        let sources = definition.extension_sources();
        let [source] = sources.as_slice() else {
            continue;
        };
        let local = field_id
            .strip_prefix(&format!("extensions.{source}."))
            .unwrap_or(field_id);
        if !source.is_empty() && !local.is_empty() {
            extensions
                .entry((*source).to_owned())
                .or_default()
                .insert(local.to_owned(), value.clone());
        }
    }
    extensions
}

/// `async_preview`：对媒体详情或兼容事实执行活动策略或合法草稿，返回完整命中轨迹。
///
/// 草稿须通过发布校验（否则 [`RuntimeError::Validation`]）；媒体载荷缺少完整身份或类型无效、
/// 无法构造事实时为内层 `Err`（Python 未捕获的 `ValueError`）。
pub async fn preview(
    runtime: &ClassificationRuntime,
    execution: &ClassificationExecution,
    input: &PreviewInput,
    draft: Option<&Policy>,
) -> Result<Result<Evaluation, FactsError>, RuntimeError> {
    let policy = match draft {
        Some(draft) => {
            require_valid(runtime, draft).await?;
            draft.clone()
        }
        None => runtime.active()?,
    };
    let facts = match input {
        PreviewInput::Facts(facts) => (**facts).clone(),
        PreviewInput::Media(payload) => {
            let media = preview_media(payload);
            if let Some(facts) = execution.build_facts(&media, Some(&policy)).await {
                facts
            } else {
                let extensions = media_extension_facts(&media, &runtime.extra_fields());
                match build_facts(&media, Some(&extensions)) {
                    Ok(facts) => facts,
                    Err(error) => return Ok(Err(error)),
                }
            }
        }
    };
    Ok(Ok(evaluate_facts(&policy, &facts, true)))
}

async fn require_valid(
    runtime: &ClassificationRuntime,
    policy: &Policy,
) -> Result<(), RuntimeError> {
    let validation = runtime.validate(policy).await?;
    if validation.valid {
        Ok(())
    } else {
        Err(RuntimeError::Validation(validation))
    }
}

// ---------------------------------------------------------------------------
// 影响分析
// ---------------------------------------------------------------------------

/// 影响分析请求（规范化后的 `ClassificationImpactRequest`）。
#[derive(Debug, Clone)]
pub struct ImpactRequest {
    /// 期望的活动 revision。
    pub expected_revision: i64,
    /// 候选策略。
    pub policy: Policy,
    /// 最多比较的样本数。
    pub sample_limit: usize,
    /// 最多返回的变化示例数。
    pub example_limit: usize,
    /// 请求自带的事实样本。
    pub samples: Vec<Facts>,
}

impl ImpactRequest {
    /// 由规范化后的请求体构造。
    #[must_use]
    pub fn from_normalized(body: &Value) -> Self {
        let count = |key: &str| usize::try_from(body[key].as_i64().unwrap_or(0)).unwrap_or(0);
        Self {
            expected_revision: body["expected_revision"].as_i64().unwrap_or(0),
            policy: crate::model::from_normalized(body["policy"].clone()),
            sample_limit: count("sample_limit"),
            example_limit: count("example_limit"),
            samples: crate::model::from_normalized(body["samples"].clone()),
        }
    }
}

/// 一批成对样本（`ClassificationImpactSampleBatch`）。
struct SampleBatch {
    source: &'static str,
    facts: Vec<Facts>,
    candidate_facts: Option<Vec<Facts>>,
    scanned: usize,
    skipped: usize,
    unresolved: usize,
    truncated: bool,
    warnings: Vec<String>,
}

/// 下载或整理历史中稳定保存的字段。
struct HistoryRecord {
    kind: &'static str,
    id: i32,
    date: Option<String>,
    media_type: Option<String>,
    title: Option<String>,
    year: Option<String>,
    media_source: Option<String>,
    media_id: Option<String>,
}

async fn recent_history(pool: &PgPool, limit: usize) -> Result<Vec<HistoryRecord>, sqlx::Error> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let downloads = sqlx::query(
        "SELECT id, type, title, year, media_source, media_id, date FROM downloadhistory \
         ORDER BY date DESC, id DESC LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let transfers = sqlx::query(
        "SELECT id, type, title, year, media_source, media_id, date FROM transferhistory \
         WHERE status = true ORDER BY date DESC LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let mut records = Vec::with_capacity(downloads.len() + transfers.len());
    for (kind, rows) in [("download", downloads), ("transfer", transfers)] {
        for row in rows {
            records.push(HistoryRecord {
                kind,
                id: row.try_get("id")?,
                date: row.try_get("date")?,
                media_type: row.try_get("type")?,
                title: row.try_get("title")?,
                year: row.try_get("year")?,
                media_source: row.try_get("media_source")?,
                media_id: row.try_get("media_id")?,
            });
        }
    }
    Ok(records)
}

fn text_value(value: Option<&String>) -> Value {
    value.map_or(Value::Null, |text| Value::String(text.clone()))
}

/// `_history_media_type`/`_classification_media_type`：兼容历史中的中英文媒体类型。
fn history_media_type(value: Option<&String>) -> Option<MediaType> {
    match casefold(&enum_text(Some(&text_value(value)))).as_str() {
        "电影" | "movie" => Some(MediaType::Movie),
        "电视剧" | "tv" | "电视" => Some(MediaType::Tv),
        _ => None,
    }
}

/// `_history_facts`：把历史中的身份、类型、标题与年份投影为部分事实。
fn history_facts(record: &HistoryRecord) -> Option<Facts> {
    let media_source = enum_text(Some(&text_value(record.media_source.as_ref())));
    let media_id = text_or_empty(Some(&text_value(record.media_id.as_ref())));
    let media_type = history_media_type(record.media_type.as_ref())?;
    if media_source.is_empty() || media_id.is_empty() {
        return None;
    }
    let title = text_or_empty(Some(&text_value(record.title.as_ref())));
    let year_text = enum_text(Some(&text_value(record.year.as_ref())));
    let year = Some(prefix(&year_text, 4))
        .filter(|text| is_digits(text))
        .and_then(|text| text.parse::<i64>().ok());
    Facts::parse(&json!({
        "identity": {"media_source": media_source, "media_id": media_id},
        "media": {
            "type": media_type.as_str(),
            "title": if title.is_empty() { Value::Null } else { Value::String(title) },
            "year": year,
        },
    }))
    .ok()
}

/// `_resolve_history_facts`：读取一次历史媒体详情，再按两套策略分别准备事实。
async fn resolve_history_facts(
    execution: &ClassificationExecution,
    lookup: &dyn MediaLookup,
    record: &HistoryRecord,
    active: &Policy,
    candidate: &Policy,
) -> Option<(Facts, Facts)> {
    let media_source = enum_text(Some(&text_value(record.media_source.as_ref())));
    let media_id = text_or_empty(Some(&text_value(record.media_id.as_ref())));
    let media_type = history_media_type(record.media_type.as_ref())?;
    if media_source.is_empty() || media_id.is_empty() {
        return None;
    }
    let source = media_source_value(&media_source)?;
    let media = lookup
        .recognize(&source, &media_id, media_type)
        .await
        .ok()??;
    let previous = execution.build_facts(&media, Some(active)).await?;
    let proposed = execution.build_facts(&media, Some(candidate)).await?;
    Some((previous, proposed))
}

/// `RecentHistoryClassificationSampleProvider.load`。
async fn history_batch(
    runtime: &ClassificationRuntime,
    execution: &ClassificationExecution,
    lookup: &dyn MediaLookup,
    limit: usize,
    active: &Policy,
    candidate: &Policy,
) -> Result<SampleBatch, sqlx::Error> {
    let mut records = recent_history(runtime.pool(), limit).await?;
    records.sort_by(|a, b| {
        let key = |r: &HistoryRecord| (r.date.clone().unwrap_or_default(), r.id, r.kind);
        key(b).cmp(&key(a))
    });
    let mut unique: Vec<(&HistoryRecord, Facts)> = Vec::new();
    let mut seen = HashSet::new();
    let mut skipped = 0;
    for record in &records {
        let Some(projected) = history_facts(record) else {
            skipped += 1;
            continue;
        };
        if !seen.insert(projected.identity_key()) {
            skipped += 1;
            continue;
        }
        unique.push((record, projected));
    }
    let to_resolve = &unique[..unique.len().min(limit)];
    skipped += unique.len() - to_resolve.len();
    let pending: Vec<BoxFuture<'_, Option<(Facts, Facts)>>> = to_resolve
        .iter()
        .map(
            |(record, projected)| -> BoxFuture<'_, Option<(Facts, Facts)>> {
                let expected = projected.identity_key();
                Box::pin(async move {
                    let facts =
                        resolve_history_facts(execution, lookup, record, active, candidate).await?;
                    (facts.0.identity_key() == expected && facts.1.identity_key() == expected)
                        .then_some(facts)
                })
            },
        )
        .collect();
    let resolved: Vec<Option<(Facts, Facts)>> = futures_util::stream::iter(pending)
        .buffered(RESOLVE_CONCURRENCY)
        .collect()
        .await;
    let mut facts = Vec::new();
    let mut candidate_facts = Vec::new();
    let mut unresolved = 0;
    for item in resolved {
        if let Some((previous, proposed)) = item {
            facts.push(previous);
            candidate_facts.push(proposed);
        } else {
            unresolved += 1;
            skipped += 1;
        }
    }
    let mut warnings = vec![
        "系统会按近期下载和整理记录中的来源与编号重新读取完整媒体信息；无法读取的记录不会参与比较"
            .to_owned(),
    ];
    if unresolved > 0 {
        warnings.push(format!(
            "{unresolved} 条记录无法获取完整媒体信息，未纳入比较"
        ));
    }
    if unique.len() > limit {
        warnings.push(format!(
            "符合条件的记录超过 {limit} 条，本次最多比较 {limit} 条"
        ));
    }
    Ok(SampleBatch {
        source: "recent_history",
        facts,
        candidate_facts: Some(candidate_facts),
        scanned: records.len(),
        skipped,
        unresolved,
        truncated: unique.len() > limit,
        warnings,
    })
}

/// 请求自带事实样本（`_sample_batch` 的请求分支）。
fn request_batch(samples: &[Facts], limit: usize) -> SampleBatch {
    let mut selected: Vec<Facts> = Vec::new();
    let mut seen = HashSet::new();
    let mut skipped = 0;
    for sample in samples {
        let key = sample.identity_key();
        if crate::pyval::py_strip(&sample.identity.media_source).is_empty()
            || crate::pyval::py_strip(&sample.identity.media_id).is_empty()
            || seen.contains(&key)
            || selected.len() >= limit
        {
            skipped += 1;
            continue;
        }
        seen.insert(key);
        selected.push(sample.clone());
    }
    let mut warnings = Vec::new();
    if samples.len() > limit {
        warnings.push(format!(
            "显式事实共 {} 条，仅比较前 {limit} 条",
            samples.len()
        ));
    }
    if skipped > 0 {
        warnings.push("显式事实中存在重复或缺少稳定身份的记录，已跳过".to_owned());
    }
    SampleBatch {
        source: "request",
        facts: selected,
        candidate_facts: None,
        scanned: samples.len(),
        skipped,
        unresolved: 0,
        truncated: skipped > 0 || samples.len() > limit,
        warnings,
    }
}

/// `impact`：在有界样本内比较活动策略与合法候选策略。
///
/// revision 与活动策略不一致为 [`RuntimeError::Conflict`]，候选策略不合法为
/// [`RuntimeError::Validation`]。
pub async fn impact(
    runtime: &ClassificationRuntime,
    execution: &ClassificationExecution,
    lookup: &dyn MediaLookup,
    request: &ImpactRequest,
) -> Result<Value, RuntimeError> {
    let active = runtime.active()?;
    if request.expected_revision != active.revision {
        return Err(RuntimeError::Conflict {
            expected: request.expected_revision,
            current: active.revision,
        });
    }
    let mut candidate = request.policy.clone();
    candidate.revision = active.revision + 1;
    require_valid(runtime, &candidate).await?;
    let batch = if request.samples.is_empty() {
        history_batch(
            runtime,
            execution,
            lookup,
            request.sample_limit,
            &active,
            &candidate,
        )
        .await?
    } else {
        request_batch(&request.samples, request.sample_limit)
    };
    Ok(build_impact(
        runtime,
        &active,
        &candidate,
        &batch,
        request.sample_limit,
        request.example_limit,
    ))
}

fn category_id(result: &ClassificationResult) -> String {
    result
        .selection()
        .and_then(|s| s.category_id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| UNCLASSIFIED.to_owned())
}

/// `_changed_result_fields`：真正影响分类行为的结果字段。
fn changed_fields(
    previous: &ClassificationResult,
    candidate: &ClassificationResult,
) -> Vec<&'static str> {
    let (p, c) = (previous.selection(), candidate.selection());
    let mut fields = Vec::new();
    if p.and_then(|s| s.category_id.as_ref()) != c.and_then(|s| s.category_id.as_ref()) {
        fields.push("category_id");
    }
    let path = |s: Option<&crate::model::Selection>| {
        s.map(|s| s.category_path.clone()).unwrap_or_default()
    };
    if path(p) != path(c) {
        fields.push("category_path");
    }
    if p.and_then(|s| s.rule_id.as_ref()) != c.and_then(|s| s.rule_id.as_ref()) {
        fields.push("rule_id");
    }
    if p.and_then(|s| s.source.as_ref()) != c.and_then(|s| s.source.as_ref()) {
        fields.push("source");
    }
    if previous.labels != candidate.labels {
        fields.push("labels");
    }
    if previous.state != candidate.state {
        fields.push("state");
    }
    fields
}

#[derive(Default)]
struct Counters {
    partial: usize,
    degraded: usize,
    category_changed: usize,
    path_only_changed: usize,
    rule_changed_only: usize,
    became_fallback: usize,
}

/// `_build_impact_analysis`：执行有界纯求值比较，按稳定分类 ID 聚合统计。
#[allow(clippy::too_many_lines)]
fn build_impact(
    runtime: &ClassificationRuntime,
    active: &Policy,
    candidate: &Policy,
    batch: &SampleBatch,
    requested_limit: usize,
    example_limit: usize,
) -> Value {
    let mut previous_categories: BTreeMap<String, usize> = BTreeMap::new();
    let mut candidate_categories: BTreeMap<String, usize> = BTreeMap::new();
    let mut groups: BTreeMap<(String, String), [usize; 3]> = BTreeMap::new();
    let mut changes: Vec<Value> = Vec::new();
    let mut counters = Counters::default();
    let candidate_facts = batch.candidate_facts.as_ref().unwrap_or(&batch.facts);
    for (facts, proposed_facts) in batch.facts.iter().zip(candidate_facts) {
        let previous = evaluate_facts(active, facts, false).result;
        let proposed = evaluate_facts(candidate, proposed_facts, false).result;
        *previous_categories
            .entry(category_id(&previous))
            .or_default() += 1;
        *candidate_categories
            .entry(category_id(&proposed))
            .or_default() += 1;
        if previous.state == "partial" || proposed.state == "partial" {
            counters.partial += 1;
        }
        let degraded = previous.state == "complete" && proposed.state == "partial";
        if degraded {
            counters.degraded += 1;
        }
        let changed_keys = changed_fields(&previous, &proposed);
        if changed_keys.contains(&"category_id") {
            counters.category_changed += 1;
        } else if changed_keys.contains(&"category_path") {
            counters.path_only_changed += 1;
        } else if changed_keys.contains(&"rule_id") {
            counters.rule_changed_only += 1;
        }
        let is_fallback = |r: &ClassificationResult| {
            r.selection()
                .is_some_and(|s| s.source.as_deref() == Some("fallback"))
        };
        if is_fallback(&proposed) && !is_fallback(&previous) {
            counters.became_fallback += 1;
        }
        let group = groups
            .entry((
                facts.media.media_type.clone(),
                facts.identity.media_source.clone(),
            ))
            .or_default();
        group[0] += 1;
        group[1] += usize::from(!changed_keys.is_empty());
        group[2] += usize::from(degraded);
        if !changed_keys.is_empty() {
            changes.push(json!({
                "identity": crate::model::to_value(&facts.identity),
                "media_type": facts.media.media_type,
                "title": facts.media.title,
                "changed_fields": changed_keys,
                "previous": previous.to_value(),
                "candidate": proposed.to_value(),
            }));
        }
    }
    let mut warnings = batch.warnings.clone();
    if counters.partial > 0 {
        warnings.push(format!(
            "{} 个样本存在事实缺失，影响结果只反映当前可用字段",
            counters.partial
        ));
    }
    let sample_count = batch.facts.len();
    let changed_count = changes.len();
    let truncated = batch.truncated
        || batch.scanned > sample_count + batch.skipped
        || changed_count > example_limit;
    let counts = |map: BTreeMap<String, usize>| -> Map<String, Value> {
        map.into_iter().map(|(k, v)| (k, json!(v))).collect()
    };
    changes.truncate(example_limit);
    let groups: Vec<Value> = groups
        .into_iter()
        .map(
            |((media_type, media_source), [sampled, changed, degraded])| {
                json!({
                    "media_type": media_type,
                    "media_source": media_source,
                    "sampled": sampled,
                    "changed": changed,
                    "degraded": degraded,
                })
            },
        )
        .collect();
    let mut out: IndexMap<&str, Value> = IndexMap::new();
    out.insert("estimated", json!(true));
    out.insert("sampled_at", json!(format_timestamp(runtime.now())));
    out.insert("sample_source", json!(batch.source));
    out.insert("baseline_revision", json!(active.revision));
    out.insert("candidate_revision", json!(candidate.revision));
    out.insert("requested_limit", json!(requested_limit));
    out.insert("scanned_count", json!(batch.scanned));
    out.insert("skipped_count", json!(batch.skipped));
    out.insert("unresolved_count", json!(batch.unresolved));
    out.insert("truncated", json!(truncated));
    out.insert("sample_count", json!(sample_count));
    out.insert("changed_count", json!(changed_count));
    out.insert("unchanged_count", json!(sample_count - changed_count));
    out.insert("category_changed_count", json!(counters.category_changed));
    out.insert("path_only_changed_count", json!(counters.path_only_changed));
    out.insert("rule_changed_only_count", json!(counters.rule_changed_only));
    out.insert("became_fallback_count", json!(counters.became_fallback));
    out.insert("partial_count", json!(counters.partial));
    out.insert("degraded_count", json!(counters.degraded));
    out.insert(
        "previous_categories",
        Value::Object(counts(previous_categories)),
    );
    out.insert(
        "candidate_categories",
        Value::Object(counts(candidate_categories)),
    );
    out.insert("groups", Value::Array(groups));
    out.insert("changes", Value::Array(changes));
    out.insert("warnings", json!(warnings));
    json!(out)
}
