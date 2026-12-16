//! 对照 `contracts/classification/chain.json` 回放注入分类执行服务后的识别链。
//!
//! 每个场景用本地 mock 代理（自签证书终止 TLS，复用 mp-recognize 的测试 mock）应答 TMDB，按导出脚本的
//! 基线设置装配识别链，并通过 `with_finalizer` 注入真实的分类执行服务（TMDB 补充 provider + 进程内缓存）。
//! 比较：发出的请求（库默认的 `Accept` 不比较）、每次调用的结果（识别结果 `to_dict()` 与元数据关键字段、事实补充结果或收口后的媒体）、
//! 模块异常、插件事件、共享命中、豆瓣重试等待、场景结束时的 TMDB 识别缓存条目与补充告警（只比较
//! ` error=` 之前的部分）。

#[path = "../../mp-recognize/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mp_classify::enrichment::{EnrichmentService, TmdbEnrichmentProvider, TtlEnrichmentCache};
use mp_classify::execution::{ClassificationExecution, FinalizeOptions, PolicySource};
use mp_classify::model::{Facts, Policy};
use mp_media::douban::api::{DoubanApi, DoubanCache, DoubanConfig};
use mp_media::douban::{DoubanModule, SourceSettings};
use mp_media::tmdb::client::{ResponseCache, TmdbClient, TmdbConfig};
use mp_media::{TmdbApi, ZhconvConverter};
use mp_meta::{
    MediaType, MetaInfo, ParseOptions, ParseOptionsInput, parse_metainfo, parse_metainfo_path,
};
use mp_recognize::hooks::{BoxFuture, SHARE_COUNT_KEY};
use mp_recognize::{
    ChainEvent, ChainFlavor, ChainSettings, DoubanRecognizer, MediaInfo, MetaRequest,
    ModuleFailure, ProjectionContext, RecognitionChain, RecognitionHooks, RecognizeRequest,
    ShareClient, ShareConfig, ShareHitCounter, TmdbCache, TmdbCacheConfig, TmdbRecognizer,
};
use serde_json::{Map, Value, json};
use support::MockProxy;

fn contract() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/classification/chain.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("契约是 JSON")
}

/// 导出脚本中 `_ClassificationRuntime` 的替身：策略由 `classification_policy` 调用设置。
#[derive(Default)]
struct PolicyHolder {
    policy: Mutex<Option<Policy>>,
}

impl PolicySource for PolicyHolder {
    fn active_policy(&self) -> Option<Policy> {
        self.policy.lock().unwrap().clone()
    }

    fn legacy_config(&self) -> Value {
        json!({"movie": {}, "tv": {}})
    }
}

/// 插件事件、模块异常与共享命中的记录器（分类场景不注册插件事件）。
#[derive(Default)]
struct Recorder {
    call: AtomicUsize,
    events: Mutex<Vec<Value>>,
    module_errors: Mutex<Vec<Value>>,
    share_hits: Mutex<Vec<Value>>,
}

impl RecognitionHooks for Recorder {
    fn check(&self, _event: ChainEvent) -> bool {
        false
    }

    fn send(
        &self,
        event: ChainEvent,
        data: Map<String, Value>,
    ) -> BoxFuture<'_, Option<Map<String, Value>>> {
        self.events.lock().unwrap().push(json!({
            "call": self.call.load(Ordering::SeqCst),
            "event": event.as_str(),
            "data": Value::Object(data),
        }));
        Box::pin(async { None })
    }

    fn module_error(&self, failure: &ModuleFailure) {
        self.module_errors.lock().unwrap().push(json!({
            "call": self.call.load(Ordering::SeqCst),
            "module": failure.module,
            "method": failure.method,
            "error": failure.error.class,
            "message": failure.error.message,
        }));
    }
}

impl ShareHitCounter for Recorder {
    fn increment(&self) -> BoxFuture<'_, Result<i64, String>> {
        let mut hits = self.share_hits.lock().unwrap();
        hits.push(
            json!({"call": self.call.load(Ordering::SeqCst), "key": SHARE_COUNT_KEY, "step": 1}),
        );
        let count = i64::try_from(hits.len()).unwrap();
        Box::pin(async move { Ok(count) })
    }
}

/// 基线设置 → 部署配置（配置目录放在临时目录）。
fn load_settings(
    config_dir: &Path,
    values: &Map<String, Value>,
    fake_key: &str,
    proxy: &str,
) -> mp_config::Settings {
    let mut vars = vec![
        ("CONFIG_DIR".to_owned(), config_dir.display().to_string()),
        ("TMDB_API_KEY".to_owned(), fake_key.to_owned()),
        ("PROXY_HOST".to_owned(), proxy.to_owned()),
    ];
    for (key, value) in values {
        let text = match value {
            Value::String(text) if text.is_empty() => continue,
            Value::String(text) => text.clone(),
            Value::Bool(flag) => if *flag { "true" } else { "false" }.to_owned(),
            other => other.to_string(),
        };
        vars.push((key.clone(), text));
    }
    mp_config::Settings::load_with(mp_config::Environment::new(vars), Vec::new())
        .expect("配置可以加载")
}

struct Scenario {
    chain: RecognitionChain,
    execution: ClassificationExecution,
    policy: Arc<PolicyHolder>,
    recorder: Arc<Recorder>,
    sleeps: Arc<Mutex<Vec<u64>>>,
    warnings: Arc<Mutex<Vec<Value>>>,
    parse_options: Arc<ParseOptions>,
    cache: Arc<TmdbCache>,
}

fn build_scenario(document: &Value, proxy: &MockProxy, config_dir: &Path) -> Scenario {
    let constants = &document["constants"];
    let fake_key = document["fake_api_key"].as_str().unwrap();
    let values = document["baseline_settings"].as_object().unwrap();
    let settings = load_settings(config_dir, values, fake_key, &proxy.url());
    let parse_options = ParseOptions::from_input(ParseOptionsInput::default());
    let projection = ProjectionContext::new(&settings, Arc::clone(&parse_options));

    let tmdb_config = TmdbConfig {
        proxy: Some(proxy.url()),
        user_agent: constants["normal_user_agent"].as_str().unwrap().to_owned(),
        retry_backoff: Duration::from_millis(20),
        ..TmdbConfig::from_settings(&settings, None)
    };
    let api = TmdbApi::new(
        TmdbClient::new(
            tmdb_config,
            Arc::new(ResponseCache::from_settings(&settings)),
        ),
        Arc::new(ZhconvConverter),
    );
    let cache = Arc::new(TmdbCache::new(TmdbCacheConfig {
        path: None,
        ..TmdbCacheConfig::from_settings(&settings)
    }));
    let tmdb = TmdbRecognizer::new(
        api,
        Arc::clone(&cache),
        settings.recognize_source.clone(),
        projection.clone(),
    );

    let ua_counter = Arc::new(AtomicUsize::new(0));
    let call_ts = document["call_ts"].as_str().unwrap().to_owned();
    let douban_config = DoubanConfig {
        api_key: fake_key.to_owned(),
        api_key2: document["fake_api_key2"].as_str().unwrap().to_owned(),
        proxy: Some(proxy.url()),
        call_ts: Arc::new(move || call_ts.clone()),
        load_ts: document["load_ts"].as_str().unwrap().to_owned(),
        pick_user_agent: Arc::new(move |len| ua_counter.fetch_add(1, Ordering::SeqCst) % len),
        ..DoubanConfig::default()
    };
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let sleep_log = Arc::clone(&sleeps);
    let douban_module = DoubanModule::new(DoubanApi::new(
        douban_config,
        Arc::new(DoubanCache::new(256, Duration::from_hours(24))),
    ))
    .with_converter(Arc::new(ZhconvConverter))
    .with_parse_options(Arc::clone(&parse_options))
    .with_sleeper(Arc::new(move |secs| {
        sleep_log.lock().unwrap().push(secs);
        Box::pin(async {})
    }));
    douban_module.set_sources(SourceSettings::from_settings(&settings));
    let douban = DoubanRecognizer::new(douban_module, projection);

    let share = Arc::new(ShareClient::new(ShareConfig {
        user_agent: constants["user_agent"].as_str().unwrap().to_owned(),
        user_uid: Some(document["fake_user_uid"].as_str().unwrap().to_owned()),
        ..ShareConfig::from_settings(&settings, "v2.0.0")
    }));

    // 与 moviepilot 入口的装配相同：TMDB 模块为其他来源补充分类事实，结果经进程内缓存复用。
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&warnings);
    let provider = TmdbEnrichmentProvider::new(tmdb.api().clone(), tmdb.projection().clone());
    let enrichment = EnrichmentService::new(vec![Arc::new(provider)])
        .with_cache(Arc::new(TtlEnrichmentCache::default()))
        .with_warnings(Arc::new(move |message: &str| {
            let head = message.split(" error=").next().unwrap_or_default();
            sink.lock().unwrap().push(Value::String(head.to_owned()));
        }));
    let policy = Arc::new(PolicyHolder::default());
    let execution = ClassificationExecution::new(policy.clone(), Some(enrichment));

    let recorder = Arc::new(Recorder::default());
    let chain = RecognitionChain::new(
        Some(tmdb),
        Some(douban),
        share,
        ChainSettings::from_settings(&settings),
        Arc::clone(&parse_options),
    )
    .with_hooks(recorder.clone())
    .with_counter(recorder.clone())
    .with_finalizer(Arc::new(execution.clone()));
    Scenario {
        chain,
        execution,
        policy,
        recorder,
        sleeps,
        warnings,
        parse_options,
        cache,
    }
}

fn build_meta(spec: Option<&Value>, options: &ParseOptions) -> Option<MetaInfo> {
    let spec = spec.filter(|spec| !spec.is_null())?;
    if let Some(path) = spec.get("path").and_then(Value::as_str) {
        return Some(parse_metainfo_path(path, None, options));
    }
    Some(parse_metainfo(
        spec["title"].as_str().unwrap(),
        None,
        None,
        options,
    ))
}

fn opt_str(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_owned)
}

fn opt_string(value: Option<&String>) -> Value {
    value.map_or(Value::Null, |text| Value::String(text.clone()))
}

fn opt_int(value: Option<i64>) -> Value {
    value.map_or(Value::Null, Value::from)
}

/// 调用后元数据的关键字段（同识别导出脚本的 `meta_state`）。
fn meta_state(meta: Option<&MetaInfo>) -> Value {
    let Some(meta) = meta else {
        return Value::Null;
    };
    json!({
        "title": meta.title,
        "org_string": opt_string(meta.org_string.as_ref()),
        "subtitle": opt_string(meta.subtitle.as_ref()),
        "type": meta.media_type.as_str(),
        "cn_name": opt_string(meta.cn_name.as_ref()),
        "en_name": opt_string(meta.en_name.as_ref()),
        "original_name": opt_string(meta.original_name.as_ref()),
        "year": opt_string(meta.year.as_ref()),
        "total_season": meta.total_season,
        "begin_season": opt_int(meta.begin_season),
        "end_season": opt_int(meta.end_season),
        "total_episode": meta.total_episode,
        "begin_episode": opt_int(meta.begin_episode),
        "end_episode": opt_int(meta.end_episode),
        "media_source": meta.media_source.map_or(Value::Null, |source| Value::from(source.as_str())),
        "media_id": opt_string(meta.media_id.as_ref()),
        "episode_group": opt_string(meta.episode_group.as_ref()),
        "apply_words": meta.apply_words,
        "name": meta.name(),
    })
}

fn media_dict(media: Option<&MediaInfo>) -> Value {
    media.map_or(Value::Null, |media| Value::Object(media.to_dict()))
}

fn media_from(value: &Value) -> MediaInfo {
    MediaInfo::from_dict(value.as_object().unwrap()).unwrap()
}

async fn run_call(scenario: &Scenario, call: &Value) -> Value {
    let chain = &scenario.chain;
    let options = &scenario.parse_options;
    let media_source = opt_str(call.get("media_source"));
    let media_id = opt_str(call.get("media_id"));
    let mtype = call
        .get("mtype")
        .and_then(Value::as_str)
        .map(|text| MediaType::from_zh(text).unwrap_or_else(|| panic!("未知类型 {text}")));
    let outcome = match call["target"].as_str().unwrap() {
        "classification_policy" => {
            let policy =
                (!call["policy"].is_null()).then(|| Policy::parse(&call["policy"]).unwrap());
            *scenario.policy.policy.lock().unwrap() = policy;
            return json!({"value": null});
        }
        "enrich" => {
            let policy = Policy::parse(&call["policy"]).unwrap();
            let facts = Facts::parse(&call["facts"]).unwrap();
            let media = media_from(&call["media"]);
            let enrichment = scenario.execution.enrichment().unwrap();
            let result = enrichment.enrich(&policy, &facts, media.fields()).await;
            return json!({"value": {"facts": result.to_value()}});
        }
        "finalize" => {
            let media = media_from(&call["media"]);
            let result = scenario
                .execution
                .finalize(&media, FinalizeOptions::default())
                .await;
            return json!({"value": {"media": Value::Object(result.to_dict())}});
        }
        "recognize_media" => {
            let mut meta = build_meta(call.get("meta"), options);
            let result = chain
                .recognize_media(
                    meta.as_mut(),
                    RecognizeRequest {
                        mtype,
                        media_source: media_source.as_deref(),
                        media_id: media_id.as_deref(),
                        episode_group: None,
                        cache: true,
                        share_meta: None,
                        flavor: ChainFlavor::Base,
                    },
                )
                .await;
            result.map(|media| (media, meta))
        }
        "recognize_by_meta" => {
            let mut meta = build_meta(call.get("meta"), options).unwrap();
            let request = MetaRequest {
                mtype,
                media_source: media_source.as_deref(),
                media_id: media_id.as_deref(),
                episode_group: None,
            };
            let result = chain.recognize_by_meta(&mut meta, request).await;
            result.map(|media| (media, Some(meta)))
        }
        "recognize_by_path" => {
            let result = chain
                .recognize_by_path(call["path"].as_str().unwrap(), MetaRequest::default())
                .await;
            result.map(|(meta, media)| (media, Some(meta)))
        }
        other => panic!("未知调用 {other}"),
    };
    match outcome {
        Ok((media, meta)) => json!({"value": {
            "media": media_dict(media.as_ref()),
            "meta": meta_state(meta.as_ref()),
        }}),
        Err(err) => json!({"raises": err.class, "message": err.message}),
    }
}

/// Python 的补充 provider 走 TMDB 同步客户端（requests 会话，不发 `Accept`），Rust 复用异步客户端，由
/// reqwest 补上库默认的 `Accept: */*`；与其他契约一样，库默认 `Accept` 不比较。
fn normalize_actual(expected: &Value, mut actual: Vec<Value>) -> Vec<Value> {
    let empty = Vec::new();
    let expected = expected.as_array().unwrap_or(&empty);
    for (entry, want) in actual.iter_mut().zip(expected) {
        let wants_accept = want["headers"].get("accept").is_some();
        if let Some(headers) = entry.get_mut("headers").and_then(Value::as_object_mut)
            && !wants_accept
            && headers.get("accept").and_then(Value::as_str) == Some("*/*")
        {
            headers.shift_remove("accept");
        }
    }
    actual
}

fn cache_state(cache: &TmdbCache) -> Value {
    let mut entries = cache.entries();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Value::Array(
        entries
            .into_iter()
            .map(|(key, value)| json!({"key": key, "value": Value::Object(value)}))
            .collect(),
    )
}

/// 逐项比较，记录差异路径（浮点与整数按 Python 语义区分）。
fn diff(path: &str, expected: &Value, actual: &Value, out: &mut Vec<String>) {
    match (expected, actual) {
        (Value::Object(a), Value::Object(b)) => {
            let keys_a: Vec<&String> = a.keys().collect();
            let keys_b: Vec<&String> = b.keys().collect();
            if keys_a != keys_b {
                out.push(format!(
                    "{path}: 键不同\n  期望 {keys_a:?}\n  实际 {keys_b:?}"
                ));
            }
            for (key, value) in a {
                if let Some(other) = b.get(key) {
                    diff(&format!("{path}.{key}"), value, other, out);
                }
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                out.push(format!(
                    "{path}: 长度 {} != {}\n  期望 {expected}\n  实际 {actual}",
                    a.len(),
                    b.len()
                ));
                return;
            }
            for (index, (x, y)) in a.iter().zip(b).enumerate() {
                diff(&format!("{path}[{index}]"), x, y, out);
            }
        }
        (Value::Number(a), Value::Number(b))
            if a.as_f64() == b.as_f64() && a.is_f64() == b.is_f64() => {}
        _ if expected == actual => {}
        _ => out.push(format!("{path}: 期望 {expected} 实际 {actual}")),
    }
}

fn compare_records(expected: &Value, context: &Scenario, problems: &mut Vec<String>) {
    let recorder = &context.recorder;
    let sleeps = context
        .sleeps
        .lock()
        .unwrap()
        .iter()
        .map(|s| Value::from(*s))
        .collect();
    let records = [
        (
            "module_errors",
            recorder.module_errors.lock().unwrap().clone(),
        ),
        ("events", recorder.events.lock().unwrap().clone()),
        ("share_hits", recorder.share_hits.lock().unwrap().clone()),
        ("sleeps", sleeps),
        ("warnings", context.warnings.lock().unwrap().clone()),
    ];
    for (key, actual) in records {
        diff(key, &expected[key], &Value::Array(actual), problems);
    }
    diff(
        "cache",
        &expected["cache"],
        &cache_state(&context.cache),
        problems,
    );
}

fn root_dir() -> PathBuf {
    std::env::temp_dir().join(format!("mp-classify-chain-{}", std::process::id()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_chain_scenarios() {
    let document = contract();
    let proxy = MockProxy::start(document["materials"].as_object().unwrap().clone()).await;
    let root = root_dir();
    let scenarios = document["scenarios"].as_array().unwrap();
    let mut failures = Vec::new();
    let mut calls = 0;
    for scenario in scenarios {
        let name = scenario["name"].as_str().unwrap();
        let context = build_scenario(&document, &proxy, &root.join(name));
        proxy.configure(
            scenario["routes"].as_array().unwrap(),
            scenario.get("drop_hosts"),
        );
        let mut results = Vec::new();
        for (index, call) in scenario["calls"].as_array().unwrap().iter().enumerate() {
            context.recorder.call.store(index, Ordering::SeqCst);
            results.push(run_call(&context, call).await);
        }
        calls += results.len();
        let (log, unmatched) = proxy.take();
        let mut problems = Vec::new();
        if !unmatched.is_empty() {
            problems.push(format!("未匹配的请求：{unmatched:?}"));
        }
        let log = normalize_actual(&scenario["requests"], log);
        diff(
            "requests",
            &scenario["requests"],
            &Value::Array(log),
            &mut problems,
        );
        diff(
            "results",
            &scenario["results"],
            &Value::Array(results),
            &mut problems,
        );
        compare_records(scenario, &context, &mut problems);
        if !problems.is_empty() {
            failures.push(format!("场景 {name}：\n{}", problems.join("\n")));
        }
    }
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        failures.is_empty(),
        "{} 个场景不一致：\n{}",
        failures.len(),
        failures.join("\n\n")
    );
    let meta = &document["meta"];
    assert_eq!(scenarios.len() as u64, meta["scenarios"].as_u64().unwrap());
    assert_eq!(calls as u64, meta["calls"].as_u64().unwrap());
}
