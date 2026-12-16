//! 缺失标准事实的跨来源补充（Python `app/application/classification/enrichment.py`、
//! `app/startup/composition/enrichment.py` 的 TTL 缓存，以及 `TheMovieDbModule.get_media_classification_facts`）。

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use indexmap::IndexMap;
use mp_meta::MediaType;
use mp_recognize::{MediaInfo, ProjectionContext};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::evaluator::read_fact;
use crate::facts::build_facts;
use crate::model::{FactSource, Facts, FieldDefinition, IdentityFacts, Policy};
use crate::pyval::{is_int, is_scalar, py_in, text_or_empty};
use crate::schema;
use crate::vocabulary::field_definition_map;

/// 装箱的 `Send` future。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 默认总超时（秒）。
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 3.0;
/// 默认并发上限。
pub const DEFAULT_MAX_CONCURRENCY: usize = 3;
const CACHE_MAX_SIZE: usize = 2048;
const CACHE_TTL: Duration = Duration::from_mins(5);

/// 补充请求（`ClassificationEnrichmentRequest`）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EnrichmentRequest {
    /// 主身份。
    pub identity: IdentityFacts,
    /// 媒体类型。
    pub media_type: String,
    /// 需要补充的标准字段。
    pub missing_fields: Vec<String>,
    /// 已知外部 ID（来源 → ID）。
    pub external_ids: IndexMap<String, String>,
    /// 策略修订号。
    pub policy_revision: i64,
    /// 剩余预算（秒）。
    pub timeout_seconds: f64,
}

/// 已校验的补充响应。
#[derive(Debug, Clone, PartialEq)]
pub struct EnrichmentResponse {
    /// 提供事实的数据源。
    pub media_source: String,
    /// 同媒体证明 `{kind, media_source, media_id}`。
    pub matched: Value,
    /// 接受的事实。
    pub facts: IndexMap<String, Value>,
}

/// 补充 provider（宿主模块或插件的 `get_media_classification_facts`）。
pub trait EnrichmentProvider: Send + Sync {
    /// 稳定标识（`host:<模块>` / `plugin:<插件>`）。
    fn provider_id(&self) -> &str;
    /// 显示名称。
    fn provider_name(&self) -> &str;
    /// 声明拥有的媒体来源（空表示不限）。
    fn media_sources(&self) -> &[String];
    /// 读取补充事实，返回响应 JSON（`None` 为确定性空结果）；错误以文本表示。
    fn fetch(&self, request: EnrichmentRequest) -> BoxFuture<'_, Result<Option<Value>, String>>;
}

/// 补充结果缓存（区分未命中与已缓存的空结果）。
pub trait EnrichmentCache: Send + Sync {
    /// 读取；未命中为 `None`，命中空结果为 `Some(None)`。
    fn get(&self, key: &str) -> Option<Option<EnrichmentResponse>>;
    /// 写入。
    fn set(&self, key: &str, response: Option<EnrichmentResponse>);
}

/// 进程内 TTL 缓存（2048 项、300 秒）。
#[derive(Debug, Default)]
pub struct TtlEnrichmentCache {
    items: Mutex<HashMap<String, (Instant, Option<EnrichmentResponse>)>>,
}

impl EnrichmentCache for TtlEnrichmentCache {
    fn get(&self, key: &str) -> Option<Option<EnrichmentResponse>> {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match items.get(key) {
            Some((stored, value)) if stored.elapsed() < CACHE_TTL => Some(value.clone()),
            Some(_) => {
                items.remove(key);
                None
            }
            None => None,
        }
    }

    fn set(&self, key: &str, response: Option<EnrichmentResponse>) {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if items.len() >= CACHE_MAX_SIZE && !items.contains_key(key) {
            items.retain(|_, (stored, _)| stored.elapsed() < CACHE_TTL);
            if items.len() >= CACHE_MAX_SIZE
                && let Some(oldest) = items
                    .iter()
                    .min_by_key(|(_, (stored, _))| *stored)
                    .map(|(k, _)| k.clone())
            {
                items.remove(&oldest);
            }
        }
        items.insert(key.to_owned(), (Instant::now(), response));
    }
}

/// 诊断输出端口。
pub type WarningSink = Arc<dyn Fn(&str) + Send + Sync>;

/// 补充服务（`ClassificationEnrichmentService`）。
#[derive(Clone)]
pub struct EnrichmentService {
    providers: Vec<Arc<dyn EnrichmentProvider>>,
    cache: Option<Arc<dyn EnrichmentCache>>,
    timeout: f64,
    max_concurrency: usize,
    warn: WarningSink,
}

impl std::fmt::Debug for EnrichmentService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnrichmentService")
            .field("providers", &self.providers.len())
            .field("timeout", &self.timeout)
            .field("max_concurrency", &self.max_concurrency)
            .finish_non_exhaustive()
    }
}

struct Call {
    index: usize,
    provider: Arc<dyn EnrichmentProvider>,
    request: EnrichmentRequest,
    cache_key: String,
}

impl EnrichmentService {
    /// 由 provider 列表（稳定优先级顺序）构造；默认 3 秒总预算、并发 3、日志告警、无缓存。
    #[must_use]
    pub fn new(providers: Vec<Arc<dyn EnrichmentProvider>>) -> Self {
        Self {
            providers,
            cache: None,
            timeout: DEFAULT_TIMEOUT_SECONDS,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            warn: Arc::new(|message| tracing::warn!("{message}")),
        }
    }

    /// 注入缓存。
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<dyn EnrichmentCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// 设置总超时与并发上限。
    ///
    /// # Panics
    ///
    /// 超时不为正或并发为 0 时 panic（Python 抛 `ValueError`）。
    #[must_use]
    pub fn with_limits(mut self, timeout_seconds: f64, max_concurrency: usize) -> Self {
        assert!(timeout_seconds > 0.0, "分类事实补充总超时必须大于 0");
        assert!(max_concurrency > 0, "分类事实补充并发上限必须大于 0");
        self.timeout = timeout_seconds;
        self.max_concurrency = max_concurrency;
        self
    }

    /// 替换诊断输出。
    #[must_use]
    pub fn with_warnings(mut self, warn: WarningSink) -> Self {
        self.warn = warn;
        self
    }

    /// `async_enrich`：只在 `enrich_missing` 模式下、按适用规则引用的缺失标准字段请求补充。
    pub async fn enrich(
        &self,
        policy: &Policy,
        facts: &Facts,
        media: &Map<String, Value>,
    ) -> Facts {
        let calls = self.build_calls(policy, facts, media);
        if calls.is_empty() {
            return facts.clone();
        }
        let responses = self.run(&calls).await;
        merge_responses(facts, &calls, &responses)
    }

    /// 本次补充会发出的请求的缓存键（provider 顺序）。
    #[must_use]
    pub fn cache_keys(
        &self,
        policy: &Policy,
        facts: &Facts,
        media: &Map<String, Value>,
    ) -> Vec<String> {
        self.build_calls(policy, facts, media)
            .into_iter()
            .map(|call| call.cache_key)
            .collect()
    }

    fn build_calls(&self, policy: &Policy, facts: &Facts, media: &Map<String, Value>) -> Vec<Call> {
        if policy.enrichment_mode != "enrich_missing" {
            return Vec::new();
        }
        let missing = referenced_missing_fields(policy, facts);
        if missing.is_empty() || self.providers.is_empty() {
            return Vec::new();
        }
        let definitions = field_definition_map(&[]);
        let external_ids = external_identities(media);
        let mut calls = Vec::new();
        for provider in &self.providers {
            let fields = provider_fields(
                provider.as_ref(),
                &missing,
                &definitions,
                &facts.identity.media_source,
            );
            if fields.is_empty() {
                continue;
            }
            let request = EnrichmentRequest {
                identity: facts.identity.clone(),
                media_type: facts.media.media_type.clone(),
                missing_fields: fields,
                external_ids: external_ids.clone(),
                policy_revision: policy.revision,
                timeout_seconds: self.timeout,
            };
            let cache_key = cache_key(provider.provider_id(), &request);
            calls.push(Call {
                index: calls.len(),
                provider: Arc::clone(provider),
                request,
                cache_key,
            });
        }
        calls
    }

    async fn run(&self, calls: &[Call]) -> HashMap<usize, Option<EnrichmentResponse>> {
        let mut responses = HashMap::new();
        let mut queue = Vec::new();
        for call in calls {
            match self.cache.as_ref().and_then(|c| c.get(&call.cache_key)) {
                Some(cached) => {
                    responses.insert(call.index, cached);
                }
                None => queue.push(call),
            }
        }
        if queue.is_empty() {
            return responses;
        }
        let deadline = Instant::now() + Duration::from_secs_f64(self.timeout);
        let mut pending: JoinSet<(usize, Result<Option<EnrichmentResponse>, String>)> =
            JoinSet::new();
        let mut next = 0;
        let submit = |pending: &mut JoinSet<_>, next: &mut usize| {
            let Some(call) = queue.get(*next) else {
                return;
            };
            *next += 1;
            let provider = Arc::clone(&call.provider);
            let mut request = call.request.clone();
            let position = *next - 1;
            pending.spawn(async move {
                let remaining = deadline.saturating_duration_since(Instant::now());
                request.timeout_seconds = remaining.as_secs_f64().max(0.001);
                (position, invoke(provider.as_ref(), request).await)
            });
        };
        for _ in 0..self.max_concurrency.min(queue.len()) {
            submit(&mut pending, &mut next);
        }
        while !pending.is_empty() {
            let Ok(Some(joined)) = tokio::time::timeout_at(deadline, pending.join_next()).await
            else {
                break;
            };
            if let Ok((position, outcome)) = joined {
                let call = queue[position];
                match outcome {
                    Ok(response) => {
                        if let Some(cache) = &self.cache {
                            cache.set(&call.cache_key, response.clone());
                        }
                        responses.insert(call.index, response);
                    }
                    Err(error) => (self.warn)(&format!(
                        "classification_enrichment_error provider={} error={error}",
                        call.provider.provider_id()
                    )),
                }
            }
            submit(&mut pending, &mut next);
        }
        if !pending.is_empty() {
            let count = pending.len();
            pending.abort_all();
            (self.warn)(&format!(
                "classification_enrichment_timeout providers={count}"
            ));
        }
        responses
    }
}

/// `_invoke`：调用 provider 并严格校验响应。
async fn invoke(
    provider: &dyn EnrichmentProvider,
    request: EnrichmentRequest,
) -> Result<Option<EnrichmentResponse>, String> {
    let raw = provider.fetch(request.clone()).await?;
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let normalized = schema::enrichment_response(&raw)
        .map_err(|_| "分类事实 provider 响应结构无效".to_owned())?;
    validated_response(provider, &request, &normalized).map(Some)
}

fn validated_response(
    provider: &dyn EnrichmentProvider,
    request: &EnrichmentRequest,
    response: &Value,
) -> Result<EnrichmentResponse, String> {
    let media_source = response["media_source"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let source_id = crate::pyval::py_strip(&media_source);
    if source_id.is_empty() || source_id == request.identity.media_source {
        return Err("补充 provider 必须返回不同于主身份的有效媒体来源".into());
    }
    if !provider.media_sources().is_empty()
        && !provider.media_sources().iter().any(|s| s == source_id)
    {
        return Err("补充 provider 返回了未声明拥有的媒体来源".into());
    }
    let matched = response["match"].clone();
    let match_source = matched["media_source"].as_str().unwrap_or_default();
    let match_id = matched["media_id"].as_str().unwrap_or_default();
    if matched["kind"] == "external_id" {
        if request.external_ids.get(match_source).map(String::as_str) != Some(match_id) {
            return Err("补充结果没有命中请求中已知的外部 ID".into());
        }
    } else if match_source != request.identity.media_source || match_id != request.identity.media_id
    {
        return Err("明确映射必须回指完整主媒体身份".into());
    }
    let definitions = field_definition_map(&[]);
    let mut accepted = IndexMap::new();
    if let Some(facts) = response["facts"].as_object() {
        for (field_id, value) in facts {
            if !request.missing_fields.contains(field_id)
                || field_id.starts_with("identity.")
                || field_id.starts_with("extensions.")
            {
                continue;
            }
            let Some(definition) = definitions.get(field_id) else {
                continue;
            };
            if !definition.media_types.contains(&request.media_type) {
                continue;
            }
            if definition.source_support.get(source_id).map(String::as_str) == Some("unavailable") {
                continue;
            }
            if value.is_null() || !fact_matches_definition(value, definition) {
                continue;
            }
            accepted.insert(field_id.clone(), value.clone());
        }
    }
    Ok(EnrichmentResponse {
        media_source,
        matched,
        facts: accepted,
    })
}

/// `classification_fact_matches_definition`：按值类型与封闭枚举校验一个事实值。
#[must_use]
pub fn fact_matches_definition(value: &Value, definition: &FieldDefinition) -> bool {
    if value.is_null() {
        return true;
    }
    let valid = match definition.value_type.as_str() {
        "string" => value.is_string(),
        "enum" => is_scalar(value),
        "integer" | "year" => is_int(value),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        _ => value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string)),
    };
    if !valid {
        return false;
    }
    if definition.allow_custom_values || definition.options.is_empty() {
        return true;
    }
    let allowed: Vec<Value> = definition.options.iter().map(|o| o.value.clone()).collect();
    match value {
        Value::Array(items) => items.iter().all(|item| py_in(item, &allowed)),
        other => py_in(other, &allowed),
    }
}

/// `_referenced_missing_standard_fields`。
fn referenced_missing_fields(policy: &Policy, facts: &Facts) -> Vec<String> {
    let definitions = field_definition_map(&[]);
    let media_type = &facts.media.media_type;
    let media_source = &facts.identity.media_source;
    let value = facts.to_value();
    let mut fields: Vec<String> = Vec::new();
    for rule in &policy.rules {
        if !rule.enabled || !rule.media_types.contains(media_type) {
            continue;
        }
        if !rule.sources.is_empty() && !rule.sources.contains(media_source) {
            continue;
        }
        for field_id in rule.when.field_ids() {
            if field_id.starts_with("identity.") || field_id.starts_with("extensions.") {
                continue;
            }
            let Some(definition) = definitions.get(field_id) else {
                continue;
            };
            if !definition.media_types.contains(media_type) {
                continue;
            }
            if read_fact(&value, field_id).1 && !fields.iter().any(|f| f == field_id) {
                fields.push(field_id.to_owned());
            }
        }
    }
    fields
}

fn provider_fields(
    provider: &dyn EnrichmentProvider,
    missing: &[String],
    definitions: &IndexMap<String, FieldDefinition>,
    primary: &str,
) -> Vec<String> {
    let candidates: Vec<&String> = provider
        .media_sources()
        .iter()
        .filter(|s| *s != primary)
        .collect();
    if !provider.media_sources().is_empty() && candidates.is_empty() {
        return Vec::new();
    }
    missing
        .iter()
        .filter(|field| {
            candidates.is_empty()
                || candidates.iter().any(|source| {
                    definitions[field.as_str()]
                        .source_support
                        .get(source.as_str())
                        .map(String::as_str)
                        != Some("unavailable")
                })
        })
        .cloned()
        .collect()
}

/// `_external_identities`：媒体上可独立验证的外部 ID。
#[must_use]
pub fn external_identities(media: &Map<String, Value>) -> IndexMap<String, String> {
    let fields = [
        ("themoviedb", "tmdb_id"),
        ("imdb", "imdb_id"),
        ("tvdb", "tvdb_id"),
        ("douban", "douban_id"),
        ("bangumi", "bangumi_id"),
        ("anilist", "anilist_id"),
    ];
    let mut out = IndexMap::new();
    for (source, attribute) in fields {
        let text = text_or_empty(media.get(attribute));
        if !text.is_empty() {
            out.insert(source.to_owned(), text);
        }
    }
    out
}

/// `_cache_key`：provider、身份、类型、字段集合、外部 ID 与修订号的 SHA-256。
#[must_use]
pub fn cache_key(provider_id: &str, request: &EnrichmentRequest) -> String {
    let mut missing = request.missing_fields.clone();
    missing.sort();
    let payload = json!({
        "provider_id": provider_id,
        "identity": request.identity,
        "media_type": request.media_type,
        "missing_fields": missing,
        "external_ids": request.external_ids,
        "policy_revision": request.policy_revision,
    });
    let serialized = crate::pyval::dumps_sorted(&payload, true, true);
    crate::pyval::hex(&Sha256::digest(serialized.as_bytes()))
}

fn merge_responses(
    facts: &Facts,
    calls: &[Call],
    responses: &HashMap<usize, Option<EnrichmentResponse>>,
) -> Facts {
    let mut merged = facts.to_value();
    let mut sources: IndexMap<String, FactSource> = facts.field_sources.clone();
    for call in calls {
        let Some(Some(response)) = responses.get(&call.index) else {
            continue;
        };
        for (field_id, value) in &response.facts {
            if !read_fact(&merged, field_id).1 {
                continue;
            }
            let Some(attribute) = field_id.strip_prefix("media.").filter(|a| !a.is_empty()) else {
                continue;
            };
            let Some(media) = merged.get_mut("media").and_then(Value::as_object_mut) else {
                continue;
            };
            if !media.contains_key(attribute) {
                continue;
            }
            media.insert(attribute.to_owned(), value.clone());
            sources.insert(
                field_id.clone(),
                FactSource {
                    media_source: response.media_source.clone(),
                    provider_id: call.provider.provider_id().to_owned(),
                    provider_name: call.provider.provider_name().to_owned(),
                },
            );
        }
    }
    merged["field_sources"] = serde_json::to_value(&sources).unwrap_or_default();
    serde_json::from_value(merged).unwrap_or_else(|_| facts.clone())
}

// ---------------------------------------------------------------------------
// TMDB provider
// ---------------------------------------------------------------------------

/// TMDB 模块的补充 provider（`TheMovieDbModule.get_media_classification_facts`）。
#[derive(Clone)]
pub struct TmdbEnrichmentProvider {
    api: mp_media::tmdb::TmdbApi,
    projection: ProjectionContext,
    sources: Vec<String>,
}

impl std::fmt::Debug for TmdbEnrichmentProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmdbEnrichmentProvider")
            .finish_non_exhaustive()
    }
}

impl TmdbEnrichmentProvider {
    /// 由 TMDB 客户端与投影配置构造。
    #[must_use]
    pub fn new(api: mp_media::tmdb::TmdbApi, projection: ProjectionContext) -> Self {
        Self {
            api,
            projection,
            sources: vec!["themoviedb".into()],
        }
    }

    async fn facts(&self, request: EnrichmentRequest) -> Result<Option<Value>, String> {
        let media_type = match request.media_type.as_str() {
            "电影" => MediaType::Movie,
            "电视剧" => MediaType::Tv,
            _ => return Ok(None),
        };
        let Some(raw_id) = request
            .external_ids
            .get("themoviedb")
            .filter(|v| !v.is_empty())
        else {
            return Ok(None);
        };
        let Some(tmdb_id) = mp_config::parse_py_int(raw_id).and_then(|n| i64::try_from(n).ok())
        else {
            return Ok(None);
        };
        let info = self
            .api
            .get_info(Some(media_type), tmdb_id, false)
            .await
            .map_err(|error| error.to_string())?;
        let Some(info) = info.filter(|info| !info.is_empty()) else {
            return Ok(None);
        };
        let media = MediaInfo::from_tmdb(&info, &self.projection);
        let facts = build_facts(&media, None).map_err(|error| error.to_string())?;
        let value = facts.to_value();
        let mut supplied = Map::new();
        for field_id in &request.missing_fields {
            let (fact, missing) = read_fact(&value, field_id);
            if !missing {
                supplied.insert(field_id.clone(), fact);
            }
        }
        Ok(Some(json!({
            "media_source": "themoviedb",
            "match": {"kind": "external_id", "media_source": "themoviedb", "media_id": raw_id},
            "facts": supplied,
        })))
    }
}

impl EnrichmentProvider for TmdbEnrichmentProvider {
    fn provider_id(&self) -> &'static str {
        "host:TheMovieDbModule"
    }

    fn provider_name(&self) -> &'static str {
        "TheMovieDb"
    }

    fn media_sources(&self) -> &[String] {
        &self.sources
    }

    fn fetch(&self, request: EnrichmentRequest) -> BoxFuture<'_, Result<Option<Value>, String>> {
        Box::pin(self.facts(request))
    }
}

/// 已校验响应的 JSON 形式（契约比较用）。
#[must_use]
pub fn response_to_value(response: &EnrichmentResponse) -> Value {
    json!({"media_source": response.media_source, "match": response.matched, "facts": response.facts})
}
