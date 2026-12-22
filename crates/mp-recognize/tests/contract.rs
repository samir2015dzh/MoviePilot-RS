//! 对照 `contracts/recognition/scenarios.json` 逐场景回放识别链。
//!
//! 每个场景用本地 mock 代理（自签证书终止 TLS）应答 TMDB、豆瓣与共享识别服务，按场景设置装配识别链，
//! 依次执行调用，比较：发出的请求（CONNECT 目标、方法、路径、查询、相关请求头、请求体、命中的路由与响应）、
//! 每次调用的结果（`MediaInfo.to_dict()` 与调用后元数据的关键字段，或穿出的异常）、被隔离的模块异常、
//! 插件事件、共享命中计数、豆瓣重试等待与场景结束时的 TMDB 识别缓存条目。
//!
//! `contracts/search_api/supplement.json` 格式相同，回放搜索前的详情补全（工单 #74）。

mod support;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

fn contract(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("契约是 JSON")
}

/// 插件事件、模块异常与共享命中的记录器（同导出脚本中的替身）。
#[derive(Default)]
struct Recorder {
    call: AtomicUsize,
    script: Map<String, Value>,
    cursor: Mutex<HashMap<String, usize>>,
    events: Mutex<Vec<Value>>,
    module_errors: Mutex<Vec<Value>>,
    share_hits: Mutex<Vec<Value>>,
}

impl Recorder {
    fn call(&self) -> usize {
        self.call.load(Ordering::SeqCst)
    }
}

impl RecognitionHooks for Recorder {
    fn check(&self, event: ChainEvent) -> bool {
        self.script.contains_key(event.as_str())
    }

    fn send(
        &self,
        event: ChainEvent,
        data: Map<String, Value>,
    ) -> BoxFuture<'_, Option<Map<String, Value>>> {
        let key = event.as_str();
        self.events.lock().unwrap().push(json!({
            "call": self.call(),
            "event": key,
            "data": Value::Object(data.clone()),
        }));
        let responses = self
            .script
            .get(key)
            .and_then(Value::as_array)
            .filter(|responses| !responses.is_empty())
            .cloned()
            .unwrap_or_else(|| vec![Value::Null]);
        let response = {
            let mut cursor = self.cursor.lock().unwrap();
            let entry = cursor.entry(key.to_owned()).or_insert(0);
            let position = (*entry).min(responses.len() - 1);
            *entry += 1;
            responses[position].clone()
        };
        Box::pin(async move {
            let Value::Object(response) = response else {
                return None;
            };
            let mut merged = data;
            for (key, value) in response {
                merged.insert(key, value);
            }
            Some(merged)
        })
    }

    fn module_error(&self, failure: &ModuleFailure) {
        self.module_errors.lock().unwrap().push(json!({
            "call": self.call(),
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
        hits.push(json!({"call": self.call(), "key": SHARE_COUNT_KEY, "step": 1}));
        let count = i64::try_from(hits.len()).unwrap();
        Box::pin(async move { Ok(count) })
    }
}

/// 场景设置 → 部署配置（基线 + 覆盖；配置目录放在临时目录）。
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

struct Harness {
    proxy: MockProxy,
    meta: Value,
    root: PathBuf,
}

struct Scenario {
    chain: RecognitionChain,
    recorder: Arc<Recorder>,
    sleeps: Arc<Mutex<Vec<u64>>>,
    parse_options: Arc<ParseOptions>,
    cache: Arc<TmdbCache>,
}

fn strings(value: Option<&Value>) -> Option<Vec<String>> {
    value.and_then(Value::as_array).map(|items| {
        items
            .iter()
            .map(|item| item.as_str().unwrap().to_owned())
            .collect()
    })
}

impl Harness {
    fn scenario(&self, scenario: &Value) -> Scenario {
        let meta = &self.meta;
        let constants = &meta["constants"];
        let fake_key = meta["fake_api_key"].as_str().unwrap();
        let mut values = meta["baseline_settings"].as_object().unwrap().clone();
        if let Some(Value::Object(overrides)) = scenario.get("settings") {
            for (key, value) in overrides {
                values.insert(key.clone(), value.clone());
            }
        }
        let name = scenario["name"].as_str().unwrap();
        let settings = load_settings(&self.root.join(name), &values, fake_key, &self.proxy.url());
        let parse_options = ParseOptions::from_input(ParseOptionsInput {
            global_custom_words: strings(scenario.get("custom_words")).unwrap_or_default(),
            ..ParseOptionsInput::default()
        });
        let projection = ProjectionContext::new(&settings, Arc::clone(&parse_options));

        let tmdb_config = TmdbConfig {
            proxy: Some(self.proxy.url()),
            user_agent: constants["normal_user_agent"].as_str().unwrap().to_owned(),
            retry_backoff: Duration::from_millis(20),
            ..TmdbConfig::from_settings(&settings, None)
        };
        let response_cache = Arc::new(ResponseCache::from_settings(&settings));
        let api = TmdbApi::new(
            TmdbClient::new(tmdb_config, response_cache),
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
        let call_ts = meta["call_ts"].as_str().unwrap().to_owned();
        let douban_config = DoubanConfig {
            api_key: fake_key.to_owned(),
            api_key2: meta["fake_api_key2"].as_str().unwrap().to_owned(),
            proxy: Some(self.proxy.url()),
            call_ts: Arc::new(move || call_ts.clone()),
            load_ts: meta["load_ts"].as_str().unwrap().to_owned(),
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
            user_uid: Some(meta["fake_user_uid"].as_str().unwrap().to_owned()),
            ..ShareConfig::from_settings(&settings, "v2.0.0")
        }));
        assert_eq!(
            share.config().proxy.as_deref(),
            Some(self.proxy.url().as_str())
        );

        let recorder = Arc::new(Recorder {
            script: scenario
                .get("plugin")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            ..Recorder::default()
        });
        let chain = RecognitionChain::new(
            Some(tmdb),
            Some(douban),
            share,
            ChainSettings::from_settings(&settings),
            Arc::clone(&parse_options),
        )
        .with_hooks(recorder.clone())
        .with_counter(recorder.clone());
        Scenario {
            chain,
            recorder,
            sleeps,
            parse_options,
            cache,
        }
    }
}

fn build_meta(spec: Option<&Value>, options: &ParseOptions) -> Option<MetaInfo> {
    let spec = spec.filter(|spec| !spec.is_null())?;
    let words = strings(spec.get("custom_words"));
    if let Some(path) = spec.get("path").and_then(Value::as_str) {
        return Some(parse_metainfo_path(path, words.as_deref(), options));
    }
    Some(parse_metainfo(
        spec["title"].as_str().unwrap(),
        spec.get("subtitle").and_then(Value::as_str),
        words.as_deref(),
        options,
    ))
}

fn opt_str(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_owned)
}

fn media_type(value: Option<&Value>) -> Option<MediaType> {
    value
        .and_then(Value::as_str)
        .map(|text| MediaType::from_zh(text).unwrap_or_else(|| panic!("未知类型 {text}")))
}

fn opt_string(value: Option<&String>) -> Value {
    value.map_or(Value::Null, |text| Value::String(text.clone()))
}

fn opt_int(value: Option<i64>) -> Value {
    value.map_or(Value::Null, Value::from)
}

/// 调用后元数据的关键字段（同导出脚本的 `meta_state`）。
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

async fn run_call(scenario: &Scenario, call: &Value) -> Value {
    let chain = &scenario.chain;
    let options = &scenario.parse_options;
    let media_source = opt_str(call.get("media_source"));
    let media_id = opt_str(call.get("media_id"));
    let episode_group = opt_str(call.get("episode_group"));
    let mtype = media_type(call.get("mtype"));
    let outcome = match call["target"].as_str().unwrap() {
        "recognize_media" => {
            let mut meta = build_meta(call.get("meta"), options);
            let share_meta = build_meta(call.get("share_meta"), options);
            let flavor = if call.get("chain").and_then(Value::as_str) == Some("media") {
                ChainFlavor::Media
            } else {
                ChainFlavor::Base
            };
            let result = chain
                .recognize_media(
                    meta.as_mut(),
                    RecognizeRequest {
                        mtype,
                        media_source: media_source.as_deref(),
                        media_id: media_id.as_deref(),
                        episode_group: episode_group.as_deref(),
                        cache: call.get("cache").and_then(Value::as_bool).unwrap_or(true),
                        share_meta: share_meta.as_ref(),
                        flavor,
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
                episode_group: episode_group.as_deref(),
            };
            let result = chain.recognize_by_meta(&mut meta, request).await;
            result.map(|media| (media, Some(meta)))
        }
        "recognize_by_path" => {
            let request = MetaRequest {
                media_source: media_source.as_deref(),
                episode_group: episode_group.as_deref(),
                ..MetaRequest::default()
            };
            let result = chain
                .recognize_by_path(call["path"].as_str().unwrap(), request)
                .await;
            result.map(|(meta, media)| (media, Some(meta)))
        }
        "supplement" => {
            let media = if call["media"].is_object() {
                MediaInfo::from_dict(call["media"].as_object().unwrap()).unwrap()
            } else {
                let request = RecognizeRequest {
                    mtype,
                    media_source: media_source.as_deref(),
                    media_id: media_id.as_deref(),
                    episode_group: episode_group.as_deref(),
                    flavor: ChainFlavor::Media,
                    ..RecognizeRequest::default()
                };
                chain.recognize_media(None, request).await.unwrap().unwrap()
            };
            Ok((Some(chain.supplement_media_info(media).await), None))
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

/// 期望请求的规范化：httpx 默认 UA（Rust 不发 UA）视为没有 UA。
fn normalize_expected(entry: &Value) -> Value {
    let mut entry = entry.clone();
    if let Some(headers) = entry.get_mut("headers").and_then(Value::as_object_mut)
        && headers.get("user-agent").and_then(Value::as_str) == Some("<httpx-default>")
    {
        headers.shift_remove("user-agent");
    }
    entry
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

/// 逐项比较，记录第一处差异的路径。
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
                    "{path}: 长度 {} != {}\n  期望 {}\n  实际 {}",
                    a.len(),
                    b.len(),
                    serde_json::to_string(expected).unwrap(),
                    serde_json::to_string(actual).unwrap()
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
        _ => out.push(format!(
            "{path}: 期望 {} 实际 {}",
            serde_json::to_string(expected).unwrap(),
            serde_json::to_string(actual).unwrap()
        )),
    }
}

/// 比较模块异常、插件事件、共享命中、重试等待与识别缓存。
fn compare_records(scenario: &Value, context: &Scenario, problems: &mut Vec<String>) {
    let recorder = &context.recorder;
    let records = [
        (
            "module_errors",
            recorder.module_errors.lock().unwrap().clone(),
        ),
        ("events", recorder.events.lock().unwrap().clone()),
        ("share_hits", recorder.share_hits.lock().unwrap().clone()),
        (
            "sleeps",
            context
                .sleeps
                .lock()
                .unwrap()
                .iter()
                .map(|s| Value::from(*s))
                .collect(),
        ),
    ];
    for (key, actual) in records {
        diff(key, &scenario[key], &Value::Array(actual), problems);
    }
    diff(
        "cache",
        &scenario["cache"],
        &cache_state(&context.cache),
        problems,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_recognition_scenarios() {
    replay("recognition/scenarios.json").await;
}

/// 搜索前的影视详情补全：来源选择、查询条件、请求、失败隔离与合并结果。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_supplement_scenarios() {
    replay("search_api/supplement.json").await;
}

async fn replay(name: &str) {
    let document = contract(name);
    let meta = document["meta"].clone();
    let materials = document["materials"].as_object().unwrap().clone();
    let root = std::env::temp_dir().join(format!(
        "mp-recognize-contract-p{}-{}",
        std::process::id(),
        name.replace('/', "-")
    ));
    let harness = Harness {
        proxy: MockProxy::start(materials).await,
        meta: meta.clone(),
        root: root.clone(),
    };
    let scenarios = document["scenarios"].as_array().unwrap();
    let only = std::env::var("RECOGNITION_SCENARIO").ok();
    let mut failures = Vec::new();
    let mut calls = 0;
    let mut requests = 0;
    for scenario in scenarios {
        let name = scenario["name"].as_str().unwrap();
        if only.as_deref().is_some_and(|only| only != name) {
            continue;
        }
        let context = harness.scenario(scenario);
        harness.proxy.configure(
            scenario["routes"].as_array().unwrap(),
            scenario.get("drop_hosts"),
        );
        let mut results = Vec::new();
        for (index, call) in scenario["calls"].as_array().unwrap().iter().enumerate() {
            context.recorder.call.store(index, Ordering::SeqCst);
            results.push(run_call(&context, call).await);
        }
        calls += results.len();
        let (log, unmatched) = harness.proxy.take();
        requests += log.len();
        let mut problems = Vec::new();
        if !unmatched.is_empty() {
            problems.push(format!("未匹配的请求：{unmatched:?}"));
        }
        let expected_requests: Vec<Value> = scenario["requests"]
            .as_array()
            .unwrap()
            .iter()
            .map(normalize_expected)
            .collect();
        diff(
            "requests",
            &Value::Array(expected_requests),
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
    if only.is_none() {
        assert_eq!(scenarios.len() as u64, meta["count"].as_u64().unwrap());
        assert_eq!(calls as u64, meta["calls"].as_u64().unwrap());
        assert_eq!(requests as u64, meta["requests"].as_u64().unwrap());
    }
}

/// 契约常量与 Rust 实现一致（识别缓存、共享识别的上报去重与退避）。
#[test]
fn constants_match() {
    let document = contract("recognition/scenarios.json");
    let constants = &document["meta"]["constants"];
    let root = std::env::temp_dir().join(format!("mp-recognize-constants-{}", std::process::id()));
    let settings = load_settings(&root, &Map::new(), "0", "http://127.0.0.1:9");
    let config = TmdbCacheConfig::from_settings(&settings);
    assert_eq!(json!(config.ttl.as_secs()), constants["tmdb_cache_ttl"]);
    assert_eq!(json!(config.maxsize), constants["tmdb_cache_maxsize"]);
    assert_eq!(
        json!(config.empty_ttl.as_secs()),
        constants["empty_result_cache_ttl"]
    );
    assert_eq!(json!(config.locale), constants["tmdb_locale"]);
    assert_eq!(
        json!(settings.tmdb_image_domain),
        constants["tmdb_image_domain"]
    );
    assert_eq!(
        json!(mp_recognize::share::REPORT_CACHE_MAXSIZE),
        constants["report_cache_maxsize"]
    );
    assert_eq!(
        json!(mp_recognize::share::REPORT_CACHE_TTL.as_secs_f64()),
        constants["report_cache_ttl"]
    );
    assert_eq!(
        json!([
            mp_recognize::share::MIN_BACKOFF,
            mp_recognize::share::DEFAULT_BACKOFF,
            mp_recognize::share::MAX_BACKOFF
        ]),
        constants["report_backoff"]
    );
    assert_eq!(
        json!(mp_recognize::share::BACKOFF_STATUSES),
        constants["report_backoff_statuses"]
    );
    assert_eq!(
        json!(mp_recognize::share::SHARE_PATH),
        constants["share_path"]
    );
    assert_eq!(
        json!(mp_recognize::share::USER_UID_HEADER),
        constants["user_uid_header"]
    );
    let defaults = &constants["defaults"];
    assert_eq!(
        json!(settings.media_recognize_share),
        defaults["MEDIA_RECOGNIZE_SHARE"]
    );
    assert_eq!(json!(settings.mp_server_host), defaults["MP_SERVER_HOST"]);
    assert_eq!(
        json!(settings.recognize_source),
        defaults["RECOGNIZE_SOURCE"]
    );
    assert_eq!(json!(settings.search_source), defaults["SEARCH_SOURCE"]);
    assert_eq!(
        json!(settings.recognize_plugin_first),
        defaults["RECOGNIZE_PLUGIN_FIRST"]
    );
    assert_eq!(
        json!(settings.media_recognize_share_api),
        defaults["MEDIA_RECOGNIZE_SHARE_API"]
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// 最小接线：从部署配置装配识别链（不发请求）。
#[test]
fn chain_from_settings() {
    let root = std::env::temp_dir().join(format!("mp-recognize-wiring-{}", std::process::id()));
    let mut values = Map::new();
    values.insert(
        "MEDIA_RECOGNIZE_SHARE_API".into(),
        json!("https://share.example/api/"),
    );
    values.insert("RECOGNIZE_PLUGIN_FIRST".into(), json!(true));
    let settings = load_settings(&root, &values, "0", "http://127.0.0.1:9");
    let chain =
        RecognitionChain::from_settings(&settings, "v2.0.0", ParseOptions::default_shared());
    assert!(chain.tmdb().is_some());
    assert!(chain.douban().is_some());
    let share = chain.share();
    assert_eq!(
        share.share_url().as_deref(),
        Some("https://share.example/api")
    );
    assert!(share.config().enabled);
    assert_eq!(share.config().proxy.as_deref(), Some("http://127.0.0.1:9"));
    let cache_path = settings.cache_path().join("recognize").join("tmdb.json");
    assert_eq!(
        TmdbCacheConfig::from_settings(&settings).path.as_deref(),
        Some(cache_path.as_path())
    );
    drop(chain);
    let _ = std::fs::remove_dir_all(&root);
}
