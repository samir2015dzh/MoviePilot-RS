//! 回放 `contracts/classification/execution.json`：分类执行（收口、兼容回退、人工覆盖、降级保护）与
//! 跨来源事实补充（provider 过滤、响应校验、超时、缓存键）。

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mp_classify::enrichment::{
    BoxFuture, EnrichmentProvider, EnrichmentRequest, EnrichmentService, TtlEnrichmentCache,
};
use mp_classify::execution::{
    ClassificationExecution, FinalizeOptions, PolicySource, classification_snapshot,
};
use mp_classify::model::{Facts, Policy, Selection};
use mp_recognize::MediaInfo;
use serde_json::{Value, json};

fn load() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/classification/execution.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

struct Runtime {
    policy: Option<Policy>,
    legacy: Value,
}

impl PolicySource for Runtime {
    fn active_policy(&self) -> Option<Policy> {
        self.policy.clone()
    }

    fn legacy_config(&self) -> Value {
        self.legacy.clone()
    }
}

type Log = Arc<Mutex<Vec<Value>>>;

struct MockProvider {
    spec: Value,
    sources: Vec<String>,
    log: Log,
}

impl EnrichmentProvider for MockProvider {
    fn provider_id(&self) -> &str {
        self.spec["provider_id"].as_str().unwrap()
    }

    fn provider_name(&self) -> &str {
        self.spec["provider_name"].as_str().unwrap()
    }

    fn media_sources(&self) -> &[String] {
        &self.sources
    }

    fn fetch(&self, request: EnrichmentRequest) -> BoxFuture<'_, Result<Option<Value>, String>> {
        Box::pin(async move {
            let mut dumped = serde_json::to_value(&request).unwrap();
            dumped["timeout_seconds"] = json!("<remaining>");
            self.log
                .lock()
                .unwrap()
                .push(json!({"provider_id": self.provider_id(), "request": dumped}));
            if let Some(seconds) = self.spec.get("sleep").and_then(Value::as_f64) {
                tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
            }
            if let Some(error) = self.spec.get("raises") {
                return Err(error.as_str().unwrap().to_owned());
            }
            Ok(Some(self.spec["response"].clone()).filter(|v| !v.is_null()))
        })
    }
}

fn providers(contract: &Value, names: &Value, log: &Log) -> Vec<Arc<dyn EnrichmentProvider>> {
    names
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|name| {
            let spec = contract["providers"][name.as_str().unwrap()].clone();
            let sources = serde_json::from_value(spec["media_sources"].clone()).unwrap();
            Arc::new(MockProvider {
                spec,
                sources,
                log: Arc::clone(log),
            }) as Arc<dyn EnrichmentProvider>
        })
        .collect()
}

fn service(contract: &Value, case: &Value, log: &Log, warnings: &Log) -> EnrichmentService {
    let sink = Arc::clone(warnings);
    EnrichmentService::new(providers(contract, &case["providers"], log)).with_warnings(Arc::new(
        move |message: &str| {
            let head = message.split(" error=").next().unwrap_or_default();
            sink.lock().unwrap().push(Value::String(head.to_owned()));
        },
    ))
}

fn sorted_calls(log: &Log) -> Value {
    let mut calls = log.lock().unwrap().clone();
    calls.sort_by(|a, b| a["provider_id"].as_str().cmp(&b["provider_id"].as_str()));
    Value::Array(calls)
}

fn sorted_warnings(warnings: &Log) -> Value {
    let mut items = warnings.lock().unwrap().clone();
    items.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    Value::Array(items)
}

fn media(value: &Value) -> MediaInfo {
    MediaInfo::from_dict(value.as_object().unwrap()).unwrap()
}

#[tokio::test]
async fn finalize_cases() {
    let contract = load();
    for case in contract["finalize"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let log: Log = Arc::default();
        let warnings: Log = Arc::default();
        let enrichment = case
            .get("providers")
            .filter(|p| p.as_array().is_some_and(|a| !a.is_empty()))
            .map(|_| service(&contract, case, &log, &warnings));
        let runtime = Runtime {
            policy: (!case["policy"].is_null()).then(|| Policy::parse(&case["policy"]).unwrap()),
            legacy: case
                .get("legacy_config")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!({"movie": {}, "tv": {}})),
        };
        let execution = ClassificationExecution::new(Arc::new(runtime), enrichment);
        let original = media(&case["media"]);
        let before = original.to_dict();
        if case["call"] == "build_facts" {
            let facts = execution.build_facts(&original, None).await;
            assert_eq!(
                facts.as_ref().map_or(Value::Null, Facts::to_value),
                case["facts"],
                "{name}"
            );
        } else {
            let options = FinalizeOptions {
                extensions: serde_json::from_value(case["extensions"].clone()).unwrap(),
                effective_override: case
                    .get("effective_override")
                    .filter(|v| !v.is_null())
                    .map(|v| serde_json::from_value::<Selection>(v.clone()).unwrap()),
                offline: case.get("allow_enrichment") == Some(&Value::Bool(false)),
            };
            let finalized = execution.finalize(&original, options).await;
            assert_eq!(
                classification_snapshot(&finalized),
                case["result"],
                "{name}"
            );
            assert_eq!(case["isolated"], Value::Bool(true), "{name}");
        }
        assert_eq!(original.to_dict(), before, "{name}");
        assert_eq!(case["original_unchanged"], Value::Bool(true), "{name}");
        assert_eq!(sorted_calls(&log), case["provider_calls"], "{name}");
        assert_eq!(sorted_warnings(&warnings), case["warnings"], "{name}");
    }
}

#[tokio::test]
async fn enrich_cases() {
    let contract = load();
    for case in contract["enrich"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let log: Log = Arc::default();
        let warnings: Log = Arc::default();
        let mut enrichment = service(&contract, case, &log, &warnings).with_limits(
            case.get("timeout").and_then(Value::as_f64).unwrap_or(3.0),
            case.get("max_concurrency")
                .and_then(Value::as_u64)
                .map_or(3, |n| usize::try_from(n).unwrap()),
        );
        if case["cache"] == Value::Bool(true) {
            enrichment = enrichment.with_cache(Arc::new(TtlEnrichmentCache::default()));
        }
        let policy =
            Policy::parse(case.get("policy").unwrap_or(&contract["enrich_policy"])).unwrap();
        let facts = Facts::parse(case.get("facts").unwrap_or(&contract["enrich_facts"])).unwrap();
        let media = media(case.get("media").unwrap_or(&contract["enrich_media"]));
        let mut results = Vec::new();
        for _ in 0..case.get("repeat").and_then(Value::as_u64).unwrap_or(1) {
            results.push(
                enrichment
                    .enrich(&policy, &facts, media.fields())
                    .await
                    .to_value(),
            );
        }
        assert_eq!(Value::Array(results), case["results"], "{name}");
        assert_eq!(sorted_calls(&log), case["provider_calls"], "{name}");
        assert_eq!(sorted_warnings(&warnings), case["warnings"], "{name}");
        assert_eq!(
            json!(enrichment.cache_keys(&policy, &facts, media.fields())),
            case["cache_keys"],
            "{name}"
        );
    }
}
