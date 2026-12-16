//! 完整识别结果的分类执行（Python `app/application/classification/execution.py`）。

use std::sync::Arc;

use mp_recognize::MediaInfo;
use serde_json::{Map, Value, json};

use crate::enrichment::EnrichmentService;
use crate::evaluator::evaluate;
use crate::facts::{Extensions, build_facts};
use crate::legacy;
use crate::model::{ClassificationResult, Evaluation, Facts, Policy, Selection};
use crate::pyval::text_or_empty;

const TMDB_SOURCE: &str = "themoviedb";
const LEGACY_RULE_PREFIX: &str = "legacy.";

/// 分类执行只需要的活动策略与旧格式快照端口（`ClassificationRuntimePort`）。
pub trait PolicySource: Send + Sync {
    /// 活动策略；不可用时为 `None`。
    fn active_policy(&self) -> Option<Policy>;
    /// 旧格式配置（`CategoryConfig` 的 JSON 形式）。
    fn legacy_config(&self) -> Value;
}

/// `finalize` 的可选参数。
#[derive(Debug, Clone, Default)]
pub struct FinalizeOptions {
    /// 调用方提供的来源扩展事实（优先级最高）。
    pub extensions: Option<Extensions>,
    /// 显式指定的最终分类。
    pub effective_override: Option<Selection>,
    /// 是否禁止外部事实补充（离线整理）。
    pub offline: bool,
}

/// 分类执行服务（`ClassificationExecutionService`）。
#[derive(Clone)]
pub struct ClassificationExecution {
    runtime: Arc<dyn PolicySource>,
    enrichment: Option<EnrichmentService>,
}

impl std::fmt::Debug for ClassificationExecution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClassificationExecution")
            .field("enrichment", &self.enrichment)
            .finish_non_exhaustive()
    }
}

struct Prepared {
    media: MediaInfo,
    policy: Option<Policy>,
    facts: Option<Facts>,
    effective_override: Option<Selection>,
}

impl ClassificationExecution {
    /// 绑定策略来源与可选的跨来源补充服务。
    #[must_use]
    pub fn new(runtime: Arc<dyn PolicySource>, enrichment: Option<EnrichmentService>) -> Self {
        Self {
            runtime,
            enrichment,
        }
    }

    /// 补充服务。
    #[must_use]
    pub fn enrichment(&self) -> Option<&EnrichmentService> {
        self.enrichment.as_ref()
    }

    /// `async_finalize`：复制并分类完整识别结果，补充失败时保留主来源事实。
    pub async fn finalize(&self, media: &MediaInfo, options: FinalizeOptions) -> MediaInfo {
        let prepared = self.prepare(
            media,
            options.extensions.as_ref(),
            options.effective_override,
            None,
        );
        let (Some(policy), Some(mut facts)) = (prepared.policy, prepared.facts) else {
            return prepared.media;
        };
        if !options.offline
            && let Some(enrichment) = &self.enrichment
        {
            facts = enrichment
                .enrich(&policy, &facts, prepared.media.fields())
                .await;
        }
        apply_evaluation(prepared.media, &policy, &facts, prepared.effective_override)
    }

    /// `async_build_facts`：按指定或活动策略构造并补充事实，不修改媒体。
    pub async fn build_facts(&self, media: &MediaInfo, policy: Option<&Policy>) -> Option<Facts> {
        let prepared = self.prepare(media, None, None, policy);
        let (policy, facts) = (prepared.policy?, prepared.facts?);
        Some(match &self.enrichment {
            Some(enrichment) => {
                enrichment
                    .enrich(&policy, &facts, prepared.media.fields())
                    .await
            }
            None => facts,
        })
    }

    fn prepare(
        &self,
        media: &MediaInfo,
        extensions: Option<&Extensions>,
        effective_override: Option<Selection>,
        policy_override: Option<&Policy>,
    ) -> Prepared {
        let effective_override = effective_override.or_else(|| explicit_override(media));
        let mut finalized = media.clone();
        let policy = policy_override
            .cloned()
            .or_else(|| self.runtime.active_policy());
        let Some(policy) = policy else {
            self.apply_invalid_policy_fallback(&mut finalized, effective_override.as_ref());
            return Prepared {
                media: finalized,
                policy: None,
                facts: None,
                effective_override,
            };
        };
        let mut merged: Extensions = extensions.cloned().unwrap_or_default();
        if text_or_empty(finalized.get("media_source")) == TMDB_SOURCE
            && let Some(info) = finalized.get("tmdb_info").and_then(Value::as_object)
        {
            let fields = legacy::controlled_fields_from_policy(&policy);
            for (source, values) in legacy::tmdb_extension_facts(&fields, info) {
                merged.entry(source).or_default().extend(values);
            }
        }
        if let Ok(facts) = build_facts(&finalized, Some(&merged)) {
            Prepared {
                media: finalized,
                policy: Some(policy),
                facts: Some(facts),
                effective_override,
            }
        } else {
            let result = ClassificationResult {
                effective: effective_override.clone(),
                policy_revision: policy.revision,
                ..ClassificationResult::default()
            };
            let library = effective_override
                .as_ref()
                .map(path_snapshot)
                .unwrap_or_default();
            finalized.set_classification(Some(result.to_value()), &library);
            Prepared {
                media: finalized,
                policy: Some(policy),
                facts: None,
                effective_override,
            }
        }
    }

    /// 策略不可用时只恢复旧格式 TMDB 目录分类并标记 `invalid_policy`。
    fn apply_invalid_policy_fallback(
        &self,
        media: &mut MediaInfo,
        effective_override: Option<&Selection>,
    ) {
        let legacy_category = legacy::resolve_tmdb_category(
            &self.runtime.legacy_config(),
            &text_or_empty(media.get("type")),
            &text_or_empty(media.get("media_source")),
            media.get("tmdb_info"),
        );
        let selection = (!legacy_category.is_empty()).then(|| Selection {
            category_path: vec![legacy_category],
            source: Some("legacy".into()),
            ..Selection::default()
        });
        let effective = effective_override.cloned().or_else(|| selection.clone());
        let result = ClassificationResult {
            recommended: selection,
            effective: effective.clone(),
            state: "invalid_policy".into(),
            ..ClassificationResult::default()
        };
        let library = effective.as_ref().map(path_snapshot).unwrap_or_default();
        media.set_classification(Some(result.to_value()), &library);
    }
}

impl mp_recognize::MediaFinalizer for ClassificationExecution {
    fn finalize(&self, media: MediaInfo) -> mp_recognize::hooks::BoxFuture<'_, MediaInfo> {
        Box::pin(async move { Self::finalize(self, &media, FinalizeOptions::default()).await })
    }
}

fn path_snapshot(selection: &Selection) -> String {
    selection.category_path.join("/")
}

fn stored_result(media: &MediaInfo) -> Option<ClassificationResult> {
    media
        .classification()
        .and_then(ClassificationResult::from_value)
}

/// `_explicit_effective_override`：保留人工或订阅指定的最终分类。
fn explicit_override(media: &MediaInfo) -> Option<Selection> {
    let effective = stored_result(media)?.effective?;
    matches!(effective.source.as_deref(), Some("manual" | "subscription")).then_some(effective)
}

fn apply_evaluation(
    mut media: MediaInfo,
    policy: &Policy,
    facts: &Facts,
    effective_override: Option<Selection>,
) -> MediaInfo {
    let mut result = evaluate_facts(policy, facts, false).result;
    if let Some(carried) = degraded_selection(&media, policy, &result) {
        result.effective = Some(carried);
    }
    if let Some(selection) = effective_override {
        result.effective = Some(selection);
    }
    let library = result.selection().map(path_snapshot).unwrap_or_default();
    media.set_classification(Some(result.to_value()), &library);
    media
}

/// `_degraded_automatic_selection`：事实缺失导致同策略结果兜底化时沿用既有自动分类。
fn degraded_selection(
    media: &MediaInfo,
    policy: &Policy,
    result: &ClassificationResult,
) -> Option<Selection> {
    if result.state != "partial" {
        return None;
    }
    if let Some(proposed) = result.selection()
        && proposed.source.as_deref() != Some("fallback")
    {
        return None;
    }
    let carried = stored_result(media)?;
    if carried.policy_revision != policy.revision
        || !matches!(carried.state.as_str(), "complete" | "partial")
    {
        return None;
    }
    let selection = carried.selection()?;
    if selection.source.as_deref() != Some("automatic") {
        return None;
    }
    if crate::pyval::py_strip(selection.category_id.as_deref().unwrap_or_default()).is_empty() {
        return None;
    }
    Some(selection.clone())
}

/// `evaluate_classification_facts`：按真实执行路径求值，并让非 TMDB 来源复用旧 TMDB 规则。
#[must_use]
pub fn evaluate_facts(policy: &Policy, facts: &Facts, trace: bool) -> Evaluation {
    let evaluation = evaluate(policy, facts, trace);
    if uses_fallback(&evaluation.result)
        && let Some(legacy) = evaluate_legacy_compat(policy, facts, trace)
    {
        return legacy;
    }
    evaluation
}

fn uses_fallback(result: &ClassificationResult) -> bool {
    result.selection().is_none_or(|s| {
        matches!(
            s.source.as_deref(),
            None | Some("fallback" | "source_fallback")
        )
    })
}

fn evaluate_legacy_compat(policy: &Policy, facts: &Facts, trace: bool) -> Option<Evaluation> {
    if facts.identity.media_source == TMDB_SOURCE {
        return None;
    }
    let rules: Vec<_> = policy
        .rules
        .iter()
        .filter(|rule| rule.id.starts_with(LEGACY_RULE_PREFIX))
        .map(|rule| {
            let mut rule = rule.clone();
            rule.sources.clear();
            rule
        })
        .collect();
    if rules.is_empty() {
        return None;
    }
    let compat_policy = Policy {
        rules,
        ..policy.clone()
    };
    let mut compat_facts = facts.clone();
    let info = legacy_info_from_facts(facts);
    let fields = legacy::controlled_fields_from_policy(policy);
    for (source, values) in legacy::tmdb_extension_facts(&fields, &info) {
        let target = compat_facts.extensions.entry(source).or_default();
        for (field, value) in values {
            target.entry(field).or_insert(value);
        }
    }
    Some(evaluate(&compat_policy, &compat_facts, trace))
}

/// `_legacy_tmdb_info_from_standard_facts`：旧规则投影所需的有限 TMDB 字段。
fn legacy_info_from_facts(facts: &Facts) -> Map<String, Value> {
    let media = &facts.media;
    let mut info = Map::new();
    if let Some(language) = media.language.as_ref().filter(|l| !l.is_empty()) {
        info.insert("original_language".into(), Value::String(language.clone()));
    }
    if let Some(countries) = media.countries.as_ref() {
        let countries: Vec<&String> = countries.iter().filter(|c| !c.is_empty()).collect();
        if !countries.is_empty() {
            info.insert("origin_country".into(), json!(countries));
            info.insert(
                "production_countries".into(),
                Value::Array(countries.iter().map(|c| json!({"iso_3166_1": c})).collect()),
            );
        }
    }
    if let Some(year) = media.year {
        info.insert("release_date".into(), Value::String(year.to_string()));
    }
    let value = facts.to_value();
    for field in [
        "adult",
        "runtime",
        "content_rating",
        "companies",
        "networks",
    ] {
        let item = &value["media"][field];
        let empty = match item {
            Value::Null => true,
            Value::String(text) => text.is_empty(),
            Value::Array(items) => items.is_empty(),
            _ => false,
        };
        if !empty {
            info.insert(field.into(), item.clone());
        }
    }
    info
}

/// `MediaInfo` 的分类快照字段（`classification`、`library_category`、`category`、身份），契约比较用。
#[must_use]
pub fn classification_snapshot(media: &MediaInfo) -> Value {
    json!({
        "classification": media.classification().cloned().unwrap_or(Value::Null),
        "library_category": media.get("library_category").cloned().unwrap_or(Value::Null),
        "category": media.get("category").cloned().unwrap_or(Value::Null),
        "media_source": media.get("media_source").cloned().unwrap_or(Value::Null),
        "media_id": media.get("media_id").cloned().unwrap_or(Value::Null),
    })
}
