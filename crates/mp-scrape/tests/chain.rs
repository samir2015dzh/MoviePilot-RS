//! 对照 `contracts/scraping/chain.json` 端到端回放刮削链。
//!
//! 每个场景在临时目录按契约建好文件树，用本地 mock 代理（自签证书终止 TLS，复用 mp-recognize 的测试 mock，
//! 额外应答图片并记录 `Referer`）应答 TMDB、Fanart 与图床，按导出脚本的基线设置装配识别链、刮削数据源与
//! 本地存储（不经文件系统代理），依次执行 `scrape_metadata` 或元数据刮削事件。
//!
//! 比较：每次调用的结果（消息中的根目录替换为 `<root>`）、发出的请求、模块异常、插件事件、共享命中、豆瓣重试
//! 等待、TMDB 识别缓存，以及场景结束时的目录树 `final_tree`（路径、类型、大小、SHA-256，NFO 全文，PNG 的模式、
//! 尺寸与像素摘要）。
//!
//! - 请求按无序多重集合比较：目录列举顺序与文件系统有关（Python 与 Rust 都按列举顺序刮削子项）。库默认的
//!   `Accept: */*` 与 Fanart 请求的库默认 `User-Agent`（`python-urllib3/<版本>`）不比较。
//! - WebP 转出的 PNG 压缩字节与 Pillow 不同（有意差异），这类文件只比较 PNG 的模式、尺寸与像素摘要；
//!   原样保存的图片仍比较大小与 SHA-256。

#[path = "../../mp-recognize/tests/support/mod.rs"]
mod support;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mp_fsworker::{FsProxy, FsProxySettings};
use mp_media::cache::TlruCache;
use mp_media::douban::api::{DoubanApi, DoubanCache, DoubanConfig};
use mp_media::douban::{DoubanModule, SourceSettings};
use mp_media::fanart::{FanartClient, FanartConfig};
use mp_media::tmdb::client::{ResponseCache, TmdbClient, TmdbConfig};
use mp_media::{TmdbApi, ZhconvConverter};
use mp_meta::{MetaInfo, ParseOptions, ParseOptionsInput, parse_metainfo, parse_metainfo_path};
use mp_recognize::hooks::{BoxFuture, SHARE_COUNT_KEY};
use mp_recognize::{
    ChainEvent, ChainSettings, DoubanRecognizer, MediaInfo, ModuleFailure, ProjectionContext,
    RecognitionChain, RecognitionHooks, ShareClient, ShareConfig, ShareHitCounter, TmdbCache,
    TmdbCacheConfig, TmdbRecognizer,
};
use mp_runtime::progress::ProgressStore;
use mp_scrape::{
    HttpImageFetcher, LocalScrapeStorage, MetadataModules, MetadataScrapeEvent, ScrapeDeps,
    ScrapeRequest, ScrapeSettings, ScrapingChain, ScrapingConfig, TmdbApiSource, TmdbScraper,
};
use mp_storage::{FileItem, LocalSettings, LocalStorage, TransferStops};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use support::MockProxy;

fn contract() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/scraping/chain.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("契约是 JSON")
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// 识别链的插件事件、模块异常与共享命中记录器（刮削场景不注册插件事件）。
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

/// 基线设置与场景覆盖 → 部署配置（配置目录放在临时目录）。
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
    scraping: ScrapingChain,
    local: Arc<LocalStorage>,
    recorder: Arc<Recorder>,
    sleeps: Arc<Mutex<Vec<u64>>>,
    parse_options: Arc<ParseOptions>,
    cache: Arc<TmdbCache>,
    root: PathBuf,
}

fn local_storage() -> LocalStorage {
    let settings: mp_fsworker::SettingsProvider = Arc::new(|| FsProxySettings {
        enabled: false,
        ..FsProxySettings::default()
    });
    let fs = FsProxy::new(PathBuf::from("/nonexistent"), Vec::new(), settings);
    LocalStorage::new(
        Arc::new(fs),
        Arc::new(LocalSettings::default),
        ProgressStore::new(),
        TransferStops::new(),
    )
}

#[allow(clippy::too_many_lines)] // 按导出脚本的装配顺序逐项展开，便于对照
fn build_scenario(document: &Value, scenario: &Value, proxy: &MockProxy, dir: &Path) -> Scenario {
    let constants = &document["constants"];
    let fake_key = document["fake_api_key"].as_str().unwrap();
    let mut values = document["baseline_settings"].as_object().unwrap().clone();
    if let Some(overrides) = scenario.get("settings").and_then(Value::as_object) {
        for (key, value) in overrides {
            values.insert(key.clone(), value.clone());
        }
    }
    let settings = Arc::new(load_settings(
        &dir.join("config"),
        &values,
        fake_key,
        &proxy.url(),
    ));
    let parse_options = ParseOptions::from_input(ParseOptionsInput::default());
    let projection = ProjectionContext::new(&settings, Arc::clone(&parse_options));

    // TMDB 响应缓存全进程共享（识别与刮削的客户端共用，同 Python）。
    let response_cache = Arc::new(ResponseCache::from_settings(&settings));
    let tmdb_api = {
        let settings = Arc::clone(&settings);
        let response_cache = Arc::clone(&response_cache);
        let proxy = proxy.url();
        let user_agent = constants["normal_user_agent"].as_str().unwrap().to_owned();
        move |language: Option<&str>| {
            TmdbApi::new(
                TmdbClient::new(
                    TmdbConfig {
                        proxy: Some(proxy.clone()),
                        user_agent: user_agent.clone(),
                        retry_backoff: Duration::from_millis(20),
                        ..TmdbConfig::from_settings(&settings, language)
                    },
                    Arc::clone(&response_cache),
                ),
                Arc::new(ZhconvConverter),
            )
        }
    };
    let cache = Arc::new(TmdbCache::new(TmdbCacheConfig {
        path: None,
        ..TmdbCacheConfig::from_settings(&settings)
    }));
    let tmdb = TmdbRecognizer::new(
        tmdb_api(None),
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
    let recorder = Arc::new(Recorder::default());
    let chain = RecognitionChain::new(
        Some(tmdb),
        Some(douban),
        share,
        ChainSettings::from_settings(&settings),
        Arc::clone(&parse_options),
    )
    .with_hooks(recorder.clone())
    .with_counter(recorder.clone());
    let local = Arc::new(local_storage());
    let modules = MetadataModules {
        // Fanart 响应缓存随场景新建（Python 每个场景新建模块实例）。
        fanart: Some(Arc::new(FanartClient::new(
            FanartConfig::from_settings(&settings),
            Arc::new(TlruCache::new(256)),
            Duration::from_hours(1),
        ))),
        tmdb: Some(TmdbScraper::new(Arc::new(TmdbApiSource::new(tmdb_api)))),
        douban: None,
        douban_enabled: true,
    };
    let scrape_settings = ScrapeSettings::from_settings(&settings);
    let temp_dir = dir.join("tmp");
    std::fs::create_dir_all(&temp_dir).unwrap();
    let root = dir.join("root");
    std::fs::create_dir_all(&root).unwrap();
    let policies = ScrapingConfig::from_value(scenario.get("switchs")).expect("刮削开关");
    let scraping = ScrapingChain::new(
        ScrapeDeps {
            storage: Arc::new(LocalScrapeStorage::new(Arc::clone(&local))),
            modules,
            fetcher: Arc::new(HttpImageFetcher {
                proxy: Some(proxy.url()),
                user_agent: constants["normal_user_agent"].as_str().unwrap().to_owned(),
            }),
            recognizer: Arc::new(chain),
            settings: Arc::new(move || scrape_settings.clone()),
            parse_options: Arc::clone(&parse_options),
            temp_dir,
        },
        policies,
    );
    Scenario {
        scraping,
        local,
        recorder,
        sleeps,
        parse_options,
        cache,
        root,
    }
}

impl Scenario {
    fn abs(&self, rel: &str) -> PathBuf {
        if rel.is_empty() {
            self.root.clone()
        } else {
            self.root.join(rel)
        }
    }

    /// `<root>` 替换（同导出脚本的 `_rel`）。
    fn rel(&self, text: &str) -> String {
        text.replace(&self.root.display().to_string(), "<root>")
    }

    /// 导出脚本的 `_item`：本地存在时取存储查询结果，否则按描述构造。
    async fn item(&self, spec: Option<&Value>) -> Option<FileItem> {
        let spec = spec.filter(|spec| !spec.is_null())?;
        let path = self.abs(spec["path"].as_str().unwrap());
        let mut item = match self.local.get_item(&path).await {
            Ok(Some(item)) => item,
            _ => FileItem {
                storage: Some("local".to_owned()),
                path: Some(path.clone().into_os_string()),
                kind: Some(
                    spec.get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("file")
                        .to_owned(),
                ),
                name: path.file_name().map(ToOwned::to_owned),
                ..FileItem::default()
            },
        };
        if let Some(storage) = spec.get("storage").and_then(Value::as_str) {
            item.storage = Some(storage.to_owned());
        }
        Some(item)
    }

    fn meta(&self, spec: Option<&Value>) -> Option<MetaInfo> {
        let spec = spec.filter(|spec| !spec.is_null())?;
        if let Some(path) = spec.get("path").and_then(Value::as_str) {
            let path = self.abs(path).display().to_string();
            return Some(parse_metainfo_path(&path, None, &self.parse_options));
        }
        Some(parse_metainfo(
            spec["title"].as_str().unwrap(),
            None,
            None,
            &self.parse_options,
        ))
    }

    fn build_tree(&self, tree: &Map<String, Value>) {
        for (rel, content) in tree {
            let path = self.root.join(rel);
            match content {
                Value::Null => std::fs::create_dir_all(&path).unwrap(),
                Value::String(text) => {
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(&path, text).unwrap();
                }
                other => {
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    let bytes = STANDARD.decode(other["base64"].as_str().unwrap()).unwrap();
                    std::fs::write(&path, bytes).unwrap();
                }
            }
        }
    }

    /// 场景结束时的目录树（同导出脚本的 `_tree`）。
    fn tree(&self) -> Vec<Value> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                out.push(path.clone());
                if path.is_dir() {
                    walk(&path, out);
                }
            }
        }
        let mut paths = Vec::new();
        walk(&self.root, &mut paths);
        let mut entries: Vec<(String, PathBuf)> = paths
            .into_iter()
            .map(|path| {
                let rel = path
                    .strip_prefix(&self.root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                (rel, path)
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
            .into_iter()
            .map(|(rel, path)| {
                if path.is_dir() {
                    return json!({"path": rel, "type": "dir"});
                }
                let content = std::fs::read(&path).unwrap();
                let mut entry = json!({
                    "path": rel,
                    "type": "file",
                    "size": content.len(),
                    "sha256": hex(&Sha256::digest(&content)),
                });
                match path.extension().and_then(|e| e.to_str()) {
                    Some("nfo") => {
                        entry["text"] = Value::String(String::from_utf8(content).unwrap());
                    }
                    Some("png") => entry["png"] = png_info(&content),
                    _ => {}
                }
                entry
            })
            .collect()
    }
}

/// PNG 的模式、尺寸与像素摘要（Pillow `tobytes()` 的 SHA-256）；不是 PNG 时为 `null`。
fn png_info(content: &[u8]) -> Value {
    let decoder = png::Decoder::new(std::io::Cursor::new(content));
    let Ok(mut reader) = decoder.read_info() else {
        return Value::Null;
    };
    let mut buf = vec![0; reader.output_buffer_size().unwrap_or(0)];
    let Ok(frame) = reader.next_frame(&mut buf) else {
        return Value::Null;
    };
    let mode = match (frame.color_type, frame.bit_depth) {
        (png::ColorType::Rgb, png::BitDepth::Eight) => "RGB",
        (png::ColorType::Rgba, png::BitDepth::Eight) => "RGBA",
        other => panic!("测试未覆盖的 PNG 类型 {other:?}"),
    };
    json!({
        "mode": mode,
        "size": [frame.width, frame.height],
        "pixels_sha256": hex(&Sha256::digest(&buf[..frame.buffer_size()])),
    })
}

async fn run_call(scenario: &Scenario, call: &Value) -> Value {
    let media = call
        .get("media")
        .filter(|m| !m.is_null())
        .map(|m| MediaInfo::from_dict(m.as_object().unwrap()).unwrap());
    let flag = |key: &str, default: bool| call.get(key).and_then(Value::as_bool).unwrap_or(default);
    match call["target"].as_str().unwrap() {
        "scrape" => {
            let request = ScrapeRequest {
                fileitem: scenario.item(call.get("fileitem")).await.unwrap(),
                meta: scenario.meta(call.get("meta")),
                mediainfo: media,
                init_folder: flag("init_folder", true),
                parent: scenario.item(call.get("parent")).await,
                overwrite: flag("overwrite", false),
                recursive: flag("recursive", true),
            };
            match scenario.scraping.scrape_metadata(request).await {
                Ok(outcome) => json!({"value": {
                    "success": outcome.success,
                    "message": scenario.rel(&outcome.message),
                }}),
                Err(err) => json!({"raises": err.class, "message": scenario.rel(&err.message)}),
            }
        }
        "event" => {
            let event = MetadataScrapeEvent {
                fileitem: scenario.item(call.get("fileitem")).await,
                file_list: call
                    .get("file_list")
                    .and_then(Value::as_array)
                    .map(|list| {
                        list.iter()
                            .map(|rel| scenario.abs(rel.as_str().unwrap()).display().to_string())
                            .collect()
                    })
                    .unwrap_or_default(),
                meta: scenario.meta(call.get("meta")),
                mediainfo: media,
                overwrite: flag("overwrite", false),
            };
            match scenario.scraping.scrape_metadata_event(event).await {
                Ok(()) => json!({"value": null}),
                Err(err) => json!({"raises": err.class, "message": scenario.rel(&err.message)}),
            }
        }
        other => panic!("未知调用 {other}"),
    }
}

/// 请求记录的比较形式：去掉库默认的 `Accept: */*` 与 `User-Agent: python-*`（Python 的 Fanart 请求不设置
/// User-Agent，由 HTTP 库补上默认值；mp-http 不设置默认值，同 Fanart 契约），按序列化文本排序。
fn normalize_requests(requests: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = requests
        .iter()
        .cloned()
        .map(|mut entry| {
            if let Some(headers) = entry.get_mut("headers").and_then(Value::as_object_mut)
                && headers.get("accept").and_then(Value::as_str) == Some("*/*")
            {
                headers.shift_remove("accept");
            }
            if let Some(headers) = entry.get_mut("headers").and_then(Value::as_object_mut)
                && headers
                    .get("user-agent")
                    .and_then(Value::as_str)
                    .is_some_and(|ua| ua.starts_with("python-"))
            {
                headers.shift_remove("user-agent");
            }
            entry
        })
        .collect();
    out.sort_by_cached_key(Value::to_string);
    out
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

/// WebP 转出的 PNG：压缩字节不比较，只比较 PNG 信息。
fn normalize_tree(expected: &[Value], actual: &mut [Value], materials: &HashSet<String>) {
    for (want, got) in expected.iter().zip(actual.iter_mut()) {
        let converted = want.get("png").is_some_and(|png| !png.is_null())
            && !materials.contains(want["sha256"].as_str().unwrap_or_default());
        if converted && want["path"] == got["path"] {
            got["size"] = want["size"].clone();
            got["sha256"] = want["sha256"].clone();
        }
    }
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

/// 识别链的模块异常、插件事件、共享命中、豆瓣重试等待与 TMDB 识别缓存。
fn compare_records(scenario: &Value, context: &Scenario, problems: &mut Vec<String>) {
    let recorder = &context.recorder;
    let sleeps: Vec<Value> = context
        .sleeps
        .lock()
        .unwrap()
        .iter()
        .map(|s| Value::from(*s))
        .collect();
    for (key, actual) in [
        (
            "module_errors",
            recorder.module_errors.lock().unwrap().clone(),
        ),
        ("events", recorder.events.lock().unwrap().clone()),
        ("share_hits", recorder.share_hits.lock().unwrap().clone()),
        ("sleeps", sleeps),
    ] {
        diff(key, &scenario[key], &Value::Array(actual), problems);
    }
    diff(
        "cache",
        &scenario["cache"],
        &cache_state(&context.cache),
        problems,
    );
}

fn base_dir() -> PathBuf {
    std::env::temp_dir().join(format!("mp-scrape-chain-{}", std::process::id()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_chain_scenarios() {
    let document = contract();
    let proxy = MockProxy::start(document["materials"].as_object().unwrap().clone()).await;
    let images: HashMap<String, Vec<u8>> = document["images"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, data)| {
            (
                name.clone(),
                STANDARD.decode(data.as_str().unwrap()).unwrap(),
            )
        })
        .collect();
    let material_hashes: HashSet<String> = images
        .values()
        .map(|bytes| hex(&Sha256::digest(bytes)))
        .collect();
    proxy.set_images(images);
    proxy.record_extra_headers(&["referer"]);
    let base = base_dir();
    let scenarios = document["scenarios"].as_array().unwrap();
    let mut failures = Vec::new();
    let (mut calls, mut requests) = (0, 0);
    for scenario in scenarios {
        let name = scenario["name"].as_str().unwrap();
        let context = build_scenario(&document, scenario, &proxy, &base.join(name));
        context.build_tree(scenario["tree"].as_object().unwrap());
        proxy.configure(scenario["routes"].as_array().unwrap(), None);
        let mut results = Vec::new();
        for (index, call) in scenario["calls"].as_array().unwrap().iter().enumerate() {
            context.recorder.call.store(index, Ordering::SeqCst);
            results.push(run_call(&context, call).await);
        }
        calls += results.len();
        let (log, unmatched) = proxy.take();
        requests += log.len();
        let mut problems = Vec::new();
        if !unmatched.is_empty() {
            problems.push(format!("未匹配的请求：{unmatched:?}"));
        }
        diff(
            "requests",
            &Value::from(normalize_requests(scenario["requests"].as_array().unwrap())),
            &Value::from(normalize_requests(&log)),
            &mut problems,
        );
        diff(
            "results",
            &scenario["results"],
            &Value::Array(results),
            &mut problems,
        );
        compare_records(scenario, &context, &mut problems);
        let expected_tree = scenario["final_tree"].as_array().unwrap();
        let mut tree = context.tree();
        normalize_tree(expected_tree, &mut tree, &material_hashes);
        diff(
            "final_tree",
            &Value::from(expected_tree.clone()),
            &Value::from(tree),
            &mut problems,
        );
        if !problems.is_empty() {
            failures.push(format!("场景 {name}：\n{}", problems.join("\n")));
        }
    }
    let _ = std::fs::remove_dir_all(&base);
    assert!(
        failures.is_empty(),
        "{} 个场景不一致：\n{}",
        failures.len(),
        failures.join("\n\n")
    );
    let meta = &document["meta"];
    assert_eq!(scenarios.len() as u64, meta["scenarios"].as_u64().unwrap());
    assert_eq!(calls as u64, meta["calls"].as_u64().unwrap());
    assert_eq!(requests as u64, meta["requests"].as_u64().unwrap());
}
