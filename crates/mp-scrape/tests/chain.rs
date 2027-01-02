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
#[path = "common/tree.rs"]
mod tree;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
use mp_scrape::control::STOPPED_MESSAGE;
use mp_scrape::{
    HttpImageFetcher, ImageFetcher, LocalScrapeStorage, MetadataModules, MetadataScrapeEvent,
    ScrapeControl, ScrapeDeps, ScrapeRequest, ScrapeScope, ScrapeSettings, ScrapingChain,
    ScrapingConfig, TmdbApiSource, TmdbScraper,
};
use mp_storage::{FileItem, LocalSettings, LocalStorage, TransferStops};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use support::MockProxy;

fn contract() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/scraping/chain.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("契约是 JSON")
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
    deps: ScrapeDeps,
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
    let deps = ScrapeDeps {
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
    };
    Scenario {
        scraping: ScrapingChain::new(deps.clone(), policies),
        deps,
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
                scope: None,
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

/// 借用契约场景的目录树、外部应答与媒体信息，检查 Python 没有的行为。
struct Manual {
    scenario: Value,
    context: Scenario,
    dir: PathBuf,
    proxy: MockProxy,
}

impl Manual {
    async fn new(label: &str, scenario: &str) -> Self {
        let document = contract();
        let proxy = MockProxy::start(document["materials"].as_object().unwrap().clone()).await;
        proxy.set_images(tree::images(&document));
        let scenario = document["scenarios"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["name"] == scenario)
            .unwrap()
            .clone();
        let dir = std::env::temp_dir().join(format!("mp-scrape-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let context = build_scenario(&document, &scenario, &proxy, &dir);
        tree::build_tree(&context.root, scenario["tree"].as_object().unwrap());
        proxy.configure(scenario["routes"].as_array().unwrap(), None);
        Self {
            scenario,
            context,
            dir,
            proxy,
        }
    }

    async fn request(&self, path: &str) -> ScrapeRequest {
        let media = self.scenario["calls"][0]["media"].as_object().unwrap();
        let item = self.context.item(Some(&json!({"path": path}))).await;
        ScrapeRequest {
            mediainfo: Some(MediaInfo::from_dict(media).unwrap()),
            overwrite: true,
            ..ScrapeRequest::new(item.unwrap())
        }
    }

    fn scope(&self, trees: &[&str], directories: &[&str]) -> ScrapeScope {
        let real = |paths: &[&str]| {
            let paths = paths.iter().map(|path| self.context.abs(path));
            paths.map(mp_storage::pathutil::realpath).collect()
        };
        ScrapeScope {
            trees: real(trees),
            directories: real(directories),
        }
    }

    fn temp_files(&self) -> usize {
        std::fs::read_dir(self.dir.join("tmp")).unwrap().count()
    }
}

impl Drop for Manual {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const SHOW: &str = "tv/Breaking Bad (2008)";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_file_does_not_stop_the_others() {
    let manual = Manual::new("failure", "tv_root_full").await;
    let show = manual.context.abs(SHOW);
    // 目标位置是目录，改名写不进去。
    let blocked = show.join("Season 1/Breaking.Bad.S01E01.nfo");
    std::fs::create_dir_all(blocked.join("x")).unwrap();
    let request = manual.request(SHOW).await;
    let outcome = manual.context.scraping.scrape_metadata(request).await;
    let outcome = outcome.unwrap();
    assert!(!outcome.success);
    let message = format!("文件保存失败：{}", blocked.display());
    assert_eq!(outcome.failures, std::slice::from_ref(&message));
    assert_eq!(outcome.message, message);
    assert_eq!((outcome.failed_images, outcome.skipped_directories), (0, 0));
    for path in [
        "Season 1/Breaking.Bad.S01E02.nfo",
        "Season 1/season.nfo",
        "season01-poster.jpg",
        "tvshow.nfo",
        "poster.jpg",
    ] {
        assert!(show.join(path).is_file(), "{path}");
    }
    assert_eq!(manual.temp_files(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn links_out_of_scope_are_not_followed() {
    let manual = Manual::new("scope", "tv_root_full").await;
    let show = manual.context.abs(SHOW);
    let outside = manual.dir.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("Breaking.Bad.S01E01.mkv"), "video").unwrap();
    std::fs::write(outside.join("private.txt"), "private").unwrap();
    std::os::unix::fs::symlink(&outside, show.join("Season 2")).unwrap();
    // 已有的 NFO 是指向范围外的链接：替换链接本身。
    std::os::unix::fs::symlink(outside.join("private.txt"), show.join("tvshow.nfo")).unwrap();
    let request = ScrapeRequest {
        scope: Some(manual.scope(&[SHOW], &[])),
        ..manual.request(SHOW).await
    };
    let outcome = manual.context.scraping.scrape_metadata(request).await;
    let outcome = outcome.unwrap();
    assert!(outcome.success, "{outcome:?}");
    assert_eq!(outcome.skipped_directories, 1);
    let mut left: Vec<_> = std::fs::read_dir(&outside)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["Breaking.Bad.S01E01.mkv", "private.txt"]);
    let private = std::fs::read_to_string(outside.join("private.txt")).unwrap();
    assert_eq!(private, "private");
    let nfo = show.join("tvshow.nfo");
    assert!(!nfo.symlink_metadata().unwrap().file_type().is_symlink());
    assert!(show.join("Season 1/season.nfo").is_file());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn season_images_need_the_show_directory_in_scope() {
    let season = format!("{SHOW}/Season 1");
    for allowed in [false, true] {
        let manual = Manual::new(&format!("season{allowed}"), "tv_root_full").await;
        let directories: &[&str] = if allowed { &[SHOW] } else { &[] };
        let request = ScrapeRequest {
            scope: Some(manual.scope(&[&season], directories)),
            recursive: false,
            ..manual.request(&season).await
        };
        let outcome = manual.context.scraping.scrape_metadata(request).await;
        assert!(outcome.unwrap().success);
        let show = manual.context.abs(SHOW);
        assert_eq!(show.join("season01-poster.jpg").is_file(), allowed);
        assert!(show.join("Season 1/season.nfo").is_file());
        assert!(show.join("Season 1/poster.jpg").is_file());
    }
}

/// 同一目录的手动刮削（两个刮削链）与事件一起执行，结果与只执行一次相同。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_scrapes_of_one_directory_agree() {
    let manual = Manual::new("concurrent", "tv_root_full").await;
    let control = ScrapeControl::default();
    let policies = || ScrapingConfig::from_value(None).unwrap();
    let chain = || {
        ScrapingChain::new(manual.context.deps.clone(), policies()).with_control(control.clone())
    };
    let (first, second, events) = (chain(), chain(), chain());
    let season = format!("{SHOW}/Season 1");
    let request = manual.request(SHOW).await;
    let event = MetadataScrapeEvent {
        fileitem: Some(request.fileitem.clone()),
        mediainfo: request.mediainfo.clone(),
        overwrite: true,
        ..MetadataScrapeEvent::default()
    };
    let (show, season, event) = tokio::join!(
        first.scrape_metadata(request),
        second.scrape_metadata(manual.request(&season).await),
        events.scrape_metadata_event(event),
    );
    event.unwrap();
    for outcome in [show, season] {
        let outcome = outcome.unwrap();
        assert!(outcome.success && outcome.failed_images == 0, "{outcome:?}");
    }
    let paths = |tree: &[Value]| -> Vec<Value> {
        let files = tree.iter().filter(|entry| entry.get("png").is_none());
        files.cloned().collect()
    };
    assert_eq!(
        paths(&tree::tree(&manual.context.root)),
        paths(manual.scenario["final_tree"].as_array().unwrap())
    );
    assert_eq!(manual.temp_files(), 0);
}

/// 写了一半就不再返回的下载。
struct StuckFetcher(Arc<tokio::sync::Notify>);

impl ImageFetcher for StuckFetcher {
    fn download<'a>(
        &'a self,
        _url: &'a str,
        dest: &'a Path,
    ) -> mp_scrape::storage::BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            std::fs::write(dest, "partial").unwrap();
            self.0.notify_one();
            std::future::pending().await
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_interrupts_a_running_scrape() {
    let manual = Manual::new("stop", "movie_file_full").await;
    let started = Arc::new(tokio::sync::Notify::new());
    let control = ScrapeControl::default();
    let deps = ScrapeDeps {
        fetcher: Arc::new(StuckFetcher(Arc::clone(&started))),
        ..manual.context.deps.clone()
    };
    let chain = ScrapingChain::new(deps, ScrapingConfig::from_value(None).unwrap())
        .with_control(control.clone());
    let path = manual.scenario["calls"][0]["fileitem"]["path"].as_str();
    let request = manual.request(path.unwrap()).await;
    let running = chain.scrape_metadata(request.clone());
    let stop = async {
        started.notified().await;
        assert_eq!(manual.temp_files(), 1);
        control.stop();
    };
    let (outcome, ()) = tokio::join!(running, stop);
    let outcome = outcome.unwrap();
    assert!(!outcome.success);
    assert_eq!(outcome.message, STOPPED_MESSAGE);
    assert_eq!(manual.temp_files(), 0);
    assert!(manual.proxy.take().0.is_empty());
    // 停机后的刮削不再执行。
    let nfo = manual.context.abs(path.unwrap()).with_extension("nfo");
    std::fs::remove_file(&nfo).unwrap();
    let outcome = chain.scrape_metadata(request).await.unwrap();
    assert_eq!(outcome.message, STOPPED_MESSAGE);
    assert!(!nfo.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_chain_scenarios() {
    let document = contract();
    let proxy = MockProxy::start(document["materials"].as_object().unwrap().clone()).await;
    let images = tree::images(&document);
    let material_hashes: HashSet<String> = images
        .values()
        .map(|bytes| tree::hex(&Sha256::digest(bytes)))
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
        tree::build_tree(&context.root, scenario["tree"].as_object().unwrap());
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
        let mut tree = tree::tree(&context.root);
        tree::normalize_tree(expected_tree, &mut tree, &material_hashes);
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

/// 按图片偏好刮削，返回 `path` 下的图片（相对路径）。
async fn scrape_with_artwork(
    label: &str,
    scenario: &str,
    path: &str,
    artwork: Value,
) -> Vec<String> {
    let manual = Manual::new(label, scenario).await;
    let artwork = mp_scrape::ArtworkPreferences::parse(&artwork).unwrap();
    let base = Arc::clone(&manual.context.deps.settings);
    let deps = ScrapeDeps {
        settings: Arc::new(move || ScrapeSettings {
            artwork: artwork.clone(),
            ..base()
        }),
        ..manual.context.deps.clone()
    };
    let chain = ScrapingChain::new(deps, ScrapingConfig::from_value(None).unwrap());
    let outcome = chain.scrape_metadata(manual.request(path).await).await;
    assert!(outcome.unwrap().success);
    tree::tree(&manual.context.root)
        .iter()
        .filter_map(|entry| entry["path"].as_str())
        .filter(|path| {
            Path::new(path)
                .extension()
                .is_some_and(|ext| ext == "jpg" || ext == "png")
        })
        .map(|found| found.replace(&format!("{path}/"), ""))
        .collect()
}

/// 指定了文件名的类型只写这些名字，不再写别名；没指定的照旧。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn artwork_names_replace_the_defaults() {
    let artwork = json!({
        "names": {
            "movie_poster": ["folder", "video-poster"],
            "movie_backdrop": ["fanart"],
        },
    });
    let scenario = "movie_dir_recursive_with_fanart";
    let path = "movies/Fight Club (1999)";
    let images = scrape_with_artwork("names", scenario, path, artwork).await;
    assert_eq!(
        images,
        [
            "Fight.Club.1999.1080p-poster.jpg",
            "banner.jpg",
            "clearart.png",
            "disc.png",
            "fanart.jpg",
            "folder.jpg",
            "landscape.jpg",
            "logo.png",
            "thumb.jpg",
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn season_images_follow_the_chosen_places() {
    let path = "Season 1/poster.jpg".to_owned();
    for (place, in_season, in_root) in [("season", true, false), ("root", false, true)] {
        let artwork = json!({"season_locations": {"season_poster": [place]}});
        let images = scrape_with_artwork(place, "tv_root_full", SHOW, artwork).await;
        assert_eq!(images.contains(&path), in_season, "{images:?}");
        let root = "season01-poster.jpg".to_owned();
        assert_eq!(images.contains(&root), in_root, "{images:?}");
    }
}
