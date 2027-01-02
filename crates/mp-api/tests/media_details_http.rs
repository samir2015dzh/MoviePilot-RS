//! 工单 #89 的 `/tmdb`（11 个）与 `/douban`（5 个）接口契约回放。
//!
//! 契约由 `scripts/export_media_details_contract.py` 在 Python 版上导出：
//! - `contracts/media_details/details.json`：资料接口，走真实识别链，TMDB 与豆瓣由本地 mock 代理按场景应答；比较状态码、
//!   响应体、数量响应头、发出的请求与被隔离的模块异常；
//! - `contracts/media_details/cache.json`：TMDB 识别缓存的查看、删除与清空，另比较每次请求后剩下的键。
//!
//! 另测契约之外的行为：删除与清空立即落盘且不被定时保存、并发识别或配置重建写回，日志与响应不含密钥。
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-recognize/tests/support/chain.rs"]
mod chain_support;
#[path = "../../mp-db/tests/support/mod.rs"]
mod pg;
#[path = "../../mp-recognize/tests/support/mod.rs"]
mod support;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use chain_support::{ChainEnv, ChainParts, ModuleErrors, load_settings};
use http_body_util::BodyExt;
use mp_api::media::ChainCatalog;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_media::douban::DoubanModule;
use mp_media::douban::api::{DoubanApi, DoubanCache, DoubanConfig};
use mp_media::tmdb::client::{ResponseCache, TmdbClient, TmdbConfig};
use mp_media::{TmdbApi, ZhconvConverter};
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::{
    ChainSettings, DoubanRecognizer, ProjectionContext, RecognitionChain, ShareClient, ShareConfig,
    TmdbCache, TmdbCacheConfig, TmdbRecognizer,
};
use mp_scrape::{MetadataModules, ScrapeSettings};
use pg::TestDb;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::MockProxy;
use tower::ServiceExt;
use tracing_subscriber::layer::{Context, SubscriberExt};

const PASSWORD: &str = "Passw0rd!";
const ANONYMOUS: &str = "anonymous";
/// 契约比较的响应头。
const HEADERS: [&str; 6] = [
    "x-page",
    "x-page-size",
    "x-result-count",
    "x-total-count",
    "allow",
    "location",
];

fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../contracts/media_details/{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn list(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mp-api-details-{label}-p{}n{number}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers: Map<String, Value> = HEADERS
        .iter()
        .filter_map(|name| {
            let value = response.headers().get(*name)?.to_str().unwrap();
            Some(((*name).to_owned(), json!(value)))
        })
        .collect();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&bytes)}))
    };
    (status, Value::Object(headers), body)
}

/// 沙箱目录里的部署配置。
fn deployment(sandbox: &TempDir) -> Settings {
    let root = sandbox.0.display();
    let env = Environment::new([
        ("CONFIG_DIR".to_owned(), format!("{root}/config")),
        (
            "MOVIEPILOT_SECRETS_DIR".to_owned(),
            format!("{root}/secrets"),
        ),
        ("HOME".to_owned(), root.to_string()),
        // 安全网：漏注入的依赖按部署配置自行装配时，请求发往本机的空端口而不是外网。
        ("PROXY_HOST".to_owned(), "http://127.0.0.1:9".to_owned()),
    ]);
    let public = (
        "FRONTEND_PATH".to_owned(),
        PyValue::str(format!("{root}/public")),
    );
    Settings::load_with(env, vec![public]).unwrap()
}

/// 一次性库上的真实登录环境；每个场景可以另建应用状态，令牌通用。
struct Harness {
    _db: TestDb,
    sandbox: TempDir,
    pool: PgPool,
    service: Arc<AuthService>,
    settings: Arc<RwLock<Settings>>,
    tokens: Map<String, Value>,
}

impl Harness {
    async fn new(label: &str) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new(label);
        for dir in ["config", "secrets", "public"] {
            std::fs::create_dir_all(sandbox.0.join(dir)).unwrap();
        }
        let settings = Arc::new(RwLock::new(deployment(&sandbox)));
        let service = Arc::new(AuthService::new(pool.clone(), Arc::clone(&settings)));
        let mut harness = Self {
            _db: db,
            sandbox,
            pool,
            service,
            settings,
            tokens: Map::new(),
        };
        harness.sign_in().await;
        harness
    }

    /// 初始化管理员，建一个普通用户并登录。
    async fn sign_in(&mut self) {
        let app = self.app(|_| ());
        let body = json!({
            "username": "admin", "password": PASSWORD, "confirm_password": PASSWORD,
            "api_key": "test-api-key-0123456789",
        });
        let request = Request::post("/api/v1/login/initialization")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        assert_eq!(send(&app, request).await.0, StatusCode::OK);
        for name in ["user"] {
            sqlx::query(
                "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                 is_superuser, is_otp, permissions, settings, notification_identity) \
                 SELECT $1, 'local', NULL, hashed_password, true, false, false, '{\"search\": true, \"subscribe\": true}'::json, \
                 NULL, $1 FROM \"user\" WHERE name = 'admin'",
            )
            .bind(name)
            .execute(&self.pool)
            .await
            .unwrap();
        }
        for name in ["admin", "user"] {
            let request = Request::post("/api/v1/login/access-token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("username={name}&password={PASSWORD}")))
                .unwrap();
            let (status, _, body) = send(&app, request).await;
            assert_eq!(status, StatusCode::OK, "{name}：{body}");
            let token = format!("Bearer {}", body["access_token"].as_str().unwrap());
            self.tokens.insert(name.to_owned(), json!(token));
        }
    }

    fn app(&self, configure: impl FnOnce(&AppState)) -> Router {
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&self.service));
        configure(&state);
        mp_api::router(state)
    }

    async fn exchange(&self, app: &Router, request: &Value) -> Value {
        let path = request["path"].as_str().unwrap();
        let path = path.bytes().fold(String::new(), |mut out, byte| {
            // 契约里的路径可能有未编码的空格与中文，httpx 会编码。
            if byte == b' ' || !byte.is_ascii() {
                let _ = write!(out, "%{byte:02X}");
            } else {
                out.push(char::from(byte));
            }
            out
        });
        let mut uri = format!("/api/v1{path}");
        if !list(&request["query"]).is_empty() {
            let mut out = form_urlencoded::Serializer::new(String::new());
            for pair in list(&request["query"]) {
                out.append_pair(pair[0].as_str().unwrap(), pair[1].as_str().unwrap());
            }
            uri = format!("{uri}?{}", out.finish());
        }
        let mut builder = Request::builder()
            .method(request["method"].as_str().unwrap())
            .header("host", "testserver")
            .uri(uri);
        let user = request["user"].as_str().unwrap();
        if user != ANONYMOUS {
            builder = builder.header("authorization", self.tokens[user].as_str().unwrap());
        }
        let (status, headers, body) = send(app, builder.body(Body::empty()).unwrap()).await;
        json!({"status": status.as_u16(), "headers": headers, "json": body})
    }

    /// 以管理员身份请求。
    async fn admin(&self, app: &Router, method: &str, path: &str) -> Value {
        let request = json!({"method": method, "path": path, "query": [], "user": "admin"});
        let response = self.exchange(app, &request).await;
        assert_eq!(
            response["status"],
            json!(200),
            "{method} {path}：{response}"
        );
        response["json"].clone()
    }

    /// 只挂识别链的应用。
    fn chain_app(&self, chain: &Arc<RecognitionChain>, settings: &Settings) -> Router {
        self.app(|state| state.set_media_catalog(catalog(chain, settings)))
    }

    fn chain_dir(&self, name: &str) -> PathBuf {
        self.sandbox.0.join("chain").join(name)
    }
}

fn catalog(chain: &Arc<RecognitionChain>, settings: &Settings) -> Arc<ChainCatalog> {
    let images = MetadataModules {
        fanart: None,
        tmdb: None,
        douban: None,
        douban_enabled: true,
    };
    Arc::new(ChainCatalog::new(
        Arc::clone(chain),
        images,
        ScrapeSettings::from_settings(settings),
    ))
}

/// 第一处差异的路径与两侧的值；对象不比较键顺序，整数与浮点数视为不同。
fn difference(path: &str, expected: &Value, actual: &Value) -> Option<String> {
    let same = match (expected, actual) {
        (Value::Object(a), Value::Object(b)) => {
            if let Some((key, value)) = a.iter().find(|(key, _)| !b.contains_key(*key)) {
                return Some(format!("{path}.{key}：缺少，期望 {value}"));
            }
            if let Some((key, value)) = b.iter().find(|(key, _)| !a.contains_key(*key)) {
                return Some(format!("{path}.{key}：多出 {value}"));
            }
            return a
                .iter()
                .find_map(|(key, value)| difference(&format!("{path}.{key}"), value, &b[key]));
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            return a
                .iter()
                .zip(b)
                .enumerate()
                .find_map(|(index, (a, b))| difference(&format!("{path}[{index}]"), a, b));
        }
        (Value::Number(a), Value::Number(b)) => {
            a.is_f64() == b.is_f64() && a.as_f64() == b.as_f64()
        }
        _ => expected == actual,
    };
    let brief = |value: &Value| value.to_string().chars().take(1200).collect::<String>();
    (!same).then(|| {
        format!(
            "{path}：期望 {}\n    实际 {}",
            brief(expected),
            brief(actual)
        )
    })
}

/// 收集不一致的项。
#[derive(Default)]
struct Failures(Vec<String>);

impl Failures {
    fn compare(&mut self, label: &str, field: &str, expected: &Value, actual: &Value) {
        if let Some(found) = difference(field, expected, actual) {
            self.0.push(format!("{label}\n  {found}"));
        }
    }

    fn finish(self) {
        assert!(
            self.0.is_empty(),
            "{} 处与 Python 契约不一致：\n{}",
            self.0.len(),
            self.0.join("\n")
        );
    }
}

fn label(name: &str, index: usize, request: &Value) -> String {
    format!(
        "{name}#{index} {} {} {} {}",
        request["method"], request["path"], request["user"], request["query"]
    )
}

fn materials(contract: &Value) -> Map<String, Value> {
    let groups = contract["materials"].as_object().unwrap();
    groups
        .iter()
        .flat_map(|(group, items)| {
            items
                .as_object()
                .unwrap()
                .iter()
                .map(move |(name, body)| (format!("{group}/{name}"), body.clone()))
        })
        .collect()
}

/// 按契约环境装配识别链。
fn build_chain(environment: &Value, proxy: &MockProxy, dir: &Path) -> (ChainParts, Settings) {
    let fake_key = environment["fake_key"].as_str().unwrap();
    let values = environment["baseline"].as_object().unwrap();
    let settings = load_settings(dir, values, fake_key, &proxy.url());
    let parts = ChainEnv {
        proxy,
        fake_key,
        fake_key2: environment["fake_key2"].as_str().unwrap(),
        load_ts: environment["load_ts"].as_str().unwrap(),
        call_ts: environment["call_ts"].as_str().unwrap(),
        user_agent: "test",
        user_uid: "test",
    }
    .build(&settings, &ParseOptions::default_shared());
    (parts, settings)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detail_endpoints_match_python_contract() {
    let contract = contract("details");
    let harness = Harness::new("media_details").await;
    let proxy = MockProxy::start(materials(&contract)).await;
    let mut failures = Failures::default();
    let mut exchanges = 0;
    for scenario in list(&contract["scenarios"]) {
        if scenario.get("silent").is_some() {
            // 见 `timeouts_match_python_contract`。
            exchanges += list(&scenario["exchanges"]).len();
            continue;
        }
        let name = scenario["name"].as_str().unwrap();
        let (parts, settings) =
            build_chain(&contract["environment"], &proxy, &harness.chain_dir(name));
        let errors = Arc::new(ModuleErrors::default());
        let chain = Arc::new(parts.chain.with_hooks(errors.clone()));
        let app = harness.chain_app(&chain, &settings);
        proxy.configure(list(&scenario["routes"]), scenario.get("drop_hosts"));
        let deviation = scenario.get("deviation").map(|found| list(&found["paths"]));
        let mut seen = 0;
        for (index, expected) in list(&scenario["exchanges"]).iter().enumerate() {
            exchanges += 1;
            let request = &expected["request"];
            let label = label(name, index, request);
            let response = harness.exchange(&app, request).await;
            let mut wanted = expected["response"].clone();
            let path = request["path"].as_str().unwrap();
            let typed = ["/similar/", "/recommend/", "/credits/"]
                .iter()
                .any(|part| path.contains(part));
            let valid = ["/movie", "/tv", "/电影", "/电视剧"]
                .iter()
                .any(|kind| path.ends_with(kind));
            if wanted["status"] == 500 && typed && !valid {
                // 有意差异：无效的媒体类型说明原因，不再报内部错误。
                wanted["status"] = json!(400);
                wanted["json"]["message"] = json!("不支持的媒体类型");
            }
            failures.compare(&label, "response", &wanted, &response);
            let (log, unmatched) = proxy.take();
            let mut requests = support::briefs(&log[seen..]);
            seen = log.len();
            if let Some(paths) = deviation {
                // 有意差异：编号只能落在一个路径段里，请求不同，结果相同。
                let sent: Vec<&str> = requests
                    .iter()
                    .map(|r| r["path"].as_str().unwrap())
                    .collect();
                let wanted: Vec<String> = list(&paths[index])
                    .iter()
                    .map(|path| {
                        let path = path.as_str().unwrap();
                        let version = if path.contains("episode_group") {
                            "/3"
                        } else {
                            "/api/v2"
                        };
                        format!("{version}{path}")
                    })
                    .collect();
                failures.compare(&label, "paths", &json!(wanted), &json!(sent));
            } else {
                failures.compare(&label, "unmatched", &json!([]), &json!(unmatched));
                support::sort_briefs(&mut requests);
                let mut wanted = list(&expected["requests"]).to_vec();
                support::sort_briefs(&mut wanted);
                failures.compare(&label, "requests", &json!(wanted), &json!(requests));
            }
            let errors = json!(errors.take());
            failures.compare(&label, "module_errors", &expected["module_errors"], &errors);
        }
    }
    failures.finish();
    assert_eq!(json!(exchanges), contract["meta"]["exchanges"]);
}

/// TMDB 与豆瓣都经 `proxy` 请求的识别链，超时可以缩短。
fn proxied_chain(
    settings: &Settings,
    proxy: &str,
    douban_key: &str,
    timeout: Duration,
) -> RecognitionChain {
    let options = ParseOptions::default_shared();
    let projection = ProjectionContext::new(settings, Arc::clone(&options));
    let config = TmdbConfig {
        proxy: Some(proxy.to_owned()),
        timeout,
        retry_backoff: Duration::from_millis(5),
        ..TmdbConfig::from_settings(settings, None)
    };
    let client = TmdbClient::new(config, Arc::new(ResponseCache::from_settings(settings)));
    let tmdb = TmdbRecognizer::new(
        TmdbApi::new(client, Arc::new(ZhconvConverter)),
        Arc::new(TmdbCache::new(TmdbCacheConfig {
            path: None,
            ..TmdbCacheConfig::from_settings(settings)
        })),
        settings.recognize_source.clone(),
        projection.clone(),
    );
    let config = DoubanConfig {
        api_key: douban_key.to_owned(),
        api_key2: douban_key.to_owned(),
        proxy: Some(proxy.to_owned()),
        timeout,
        ..DoubanConfig::default()
    };
    let cache = Arc::new(DoubanCache::new(256, Duration::from_hours(24)));
    let douban = DoubanModule::new(DoubanApi::new(config, cache))
        .with_sleeper(Arc::new(|_| Box::pin(async {})));
    RecognitionChain::new(
        Some(tmdb),
        Some(DoubanRecognizer::new(douban, projection)),
        Arc::new(ShareClient::new(ShareConfig::from_settings(
            settings, "v2.0.0",
        ))),
        ChainSettings::from_settings(settings),
        options,
    )
}

/// 接受连接但从不应答的代理。
struct Silent {
    url: String,
    connections: Arc<Mutex<Vec<tokio::net::TcpStream>>>,
}

impl Silent {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(Mutex::new(Vec::new()));
        let accepted = Arc::clone(&connections);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepted.lock().unwrap().push(stream);
            }
        });
        Self { url, connections }
    }

    fn take(&self) -> usize {
        std::mem::take(&mut *self.connections.lock().unwrap()).len()
    }
}

/// 上游接受连接但不应答：超时后的响应与连接次数。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeouts_match_python_contract() {
    let contract = contract("details");
    let harness = Harness::new("media_details_timeout").await;
    let silent = Silent::start().await;
    let mut failures = Failures::default();
    let mut compared = 0;
    for scenario in list(&contract["scenarios"]) {
        if scenario.get("silent").is_none() {
            continue;
        }
        let name = scenario["name"].as_str().unwrap();
        let fake_key = contract["environment"]["fake_key"].as_str().unwrap();
        let settings = load_settings(&harness.chain_dir(name), &Map::new(), fake_key, &silent.url);
        let errors = Arc::new(ModuleErrors::default());
        let chain = proxied_chain(&settings, &silent.url, fake_key, Duration::from_millis(400))
            .with_hooks(errors.clone());
        let app = harness.chain_app(&Arc::new(chain), &settings);
        for (index, expected) in list(&scenario["exchanges"]).iter().enumerate() {
            compared += 1;
            let label = label(name, index, &expected["request"]);
            let response = harness.exchange(&app, &expected["request"]).await;
            failures.compare(&label, "response", &expected["response"], &response);
            // 有意差异：经代理超时时 Python 不重试，Rust 重试一次。
            let connections = scenario
                .get("deviation")
                .map_or(&expected["connections"], |found| &found["connections"]);
            failures.compare(&label, "connections", connections, &json!(silent.take()));
            let errors = json!(errors.take());
            failures.compare(&label, "module_errors", &expected["module_errors"], &errors);
        }
    }
    failures.finish();
    assert!(compared > 0);
}

/// 契约里的一次写入。
fn seed(cache: &TmdbCache, entry: &Value) {
    let source = &entry["meta"];
    let mut meta = MetaInfo::default();
    meta.media_type = MediaType::from_zh(source["type"].as_str().unwrap()).unwrap();
    meta.year = source["year"].as_str().map(str::to_owned);
    meta.begin_season = source["season"].as_i64();
    meta.set_name(source["name"].as_str().unwrap());
    cache.update(&meta, Some(entry["info"].as_object().unwrap()));
}

fn movie(name: &str) -> Value {
    json!({
        "meta": {"name": name, "type": "电影", "year": "1999", "season": null},
        "info": {"id": 550, "media_type": "电影", "title": name, "release_date": "1999-10-15"},
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_endpoints_match_python_contract() {
    let contract = contract("cache");
    let harness = Harness::new("media_details_cache").await;
    let proxy = MockProxy::start(Map::new()).await;
    let mut failures = Failures::default();
    let mut exchanges = 0;
    for scenario in list(&contract["scenarios"]) {
        let name = scenario["name"].as_str().unwrap();
        let (parts, settings) =
            build_chain(&contract["environment"], &proxy, &harness.chain_dir(name));
        for entry in list(&scenario["seeds"]) {
            seed(&parts.cache, entry);
        }
        let share_enabled = scenario.get("share_enabled") == Some(&json!(true));
        harness
            .settings
            .write()
            .unwrap()
            .update_setting("MEDIA_RECOGNIZE_SHARE", &PyValue::Bool(share_enabled));
        sqlx::query("DELETE FROM systemconfig WHERE key = 'MediaRecognizeShareCount'")
            .execute(&harness.pool)
            .await
            .unwrap();
        if let Some(count) = scenario.get("share_count") {
            sqlx::query(
                "INSERT INTO systemconfig (key, value) VALUES ('MediaRecognizeShareCount', $1)",
            )
            .bind(sqlx::types::Json(count))
            .execute(&harness.pool)
            .await
            .unwrap();
        }
        let app = harness.chain_app(&Arc::new(parts.chain), &settings);
        for (index, expected) in list(&scenario["exchanges"]).iter().enumerate() {
            exchanges += 1;
            let label = label(name, index, &expected["request"]);
            let response = harness.exchange(&app, &expected["request"]).await;
            failures.compare(&label, "response", &expected["response"], &response);
            let keys: Vec<String> = parts
                .cache
                .list_items()
                .into_iter()
                .map(|item| item.key)
                .collect();
            failures.compare(&label, "keys", &expected["keys"], &json!(keys));
        }
    }
    failures.finish();
    assert_eq!(json!(exchanges), contract["meta"]["exchanges"]);
    let (log, _) = proxy.take();
    assert!(log.is_empty(), "管理缓存不请求上游：{log:?}");
}

/// 缓存文件里的键。
fn persisted(path: &Path) -> Vec<String> {
    let payload: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    payload["items"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect()
}

fn delete_path(key: &str) -> String {
    let encoded: String = form_urlencoded::byte_serialize(key.as_bytes()).collect();
    format!("/tmdb/cache/{}", encoded.replace('+', "%20"))
}

/// 接口与识别、定时保存共用一个缓存：定时保存和识别写入不停时，删除返回后文件里就没有该条目，之后也不再出现；
/// 配置重建换了缓存后，接口作用于新的缓存，旧识别链的写入与析构不影响文件。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cache_changes_reach_the_file_and_stay() {
    const ROUNDS: usize = 12;
    let harness = Harness::new("media_details_file").await;
    let dir = harness.chain_dir("file");
    let values = |ttl: i64| {
        let days = json!({"META_CACHE_EXPIRE": ttl});
        load_settings(&dir, days.as_object().unwrap(), "0", "http://127.0.0.1:9")
    };
    let settings = values(24);
    let options = ParseOptions::default_shared();
    let path = TmdbCacheConfig::from_settings(&settings).path.unwrap();
    let chain = Arc::new(RecognitionChain::from_settings(
        &settings,
        "v2.0.0",
        Arc::clone(&options),
    ));
    let cache = Arc::clone(chain.tmdb().unwrap().cache());
    let state = AppState::new(Arc::new(Health::default()), "/api/v1");
    state.set_auth(Arc::clone(&harness.service));
    state.set_media_catalog(catalog(&chain, &settings));
    let app = mp_api::router(state.clone());

    let running = Arc::new(AtomicBool::new(true));
    let busy = {
        let (cache, running) = (Arc::clone(&cache), Arc::clone(&running));
        std::thread::spawn(move || {
            let mut number = 0;
            while running.load(Ordering::SeqCst) {
                seed(&cache, &movie(&format!("busy{}", number % 50)));
                cache.save(number % 3 == 0);
                number += 1;
            }
        })
    };
    for round in 0..ROUNDS {
        let name = format!("target/{round}");
        seed(&cache, &movie(&name));
        cache.save(true);
        let key = format!("[电影][zh]{name}-1999-None");
        assert!(persisted(&path).contains(&key));
        let body = harness.admin(&app, "DELETE", &delete_path(&key)).await;
        assert_eq!(body["success"], json!(true), "{body}");
        assert!(!persisted(&path).contains(&key));
    }
    running.store(false, Ordering::SeqCst);
    busy.join().unwrap();
    cache.save(true);
    assert!(!persisted(&path).iter().any(|key| key.contains("target")));

    // 换新的缓存：旧识别链仍被进行中的识别持有。
    let settings = values(48);
    let next = Arc::new(chain.rebuilt(&settings, "v2.0.0", options));
    assert!(!Arc::ptr_eq(next.tmdb().unwrap().cache(), &cache));
    state.replace_media_catalog(catalog(&next, &settings));
    let listed = harness.admin(&app, "GET", "/tmdb/cache").await;
    assert_eq!(listed["data"]["count"], json!(persisted(&path).len()));
    let body = harness.admin(&app, "DELETE", "/tmdb/cache").await;
    assert_eq!(body["success"], json!(true));
    assert!(persisted(&path).is_empty());
    seed(&cache, &movie("late"));
    cache.save(true);
    drop((cache, chain));
    next.tmdb().unwrap().cache().save(true);
    assert!(persisted(&path).is_empty());
    let listed = harness.admin(&app, "GET", "/tmdb/cache").await;
    assert_eq!(listed["data"]["count"], json!(0));
}

/// 收集全部日志文本。
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<String>>);

struct Text<'a>(&'a mut String);

impl tracing::field::Visit for Text<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = writeln!(self.0, "{field}={value:?}");
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        event.record(&mut Text(&mut self.0.lock().unwrap()));
    }
}

/// 资料接口各请求一次。
const DETAIL_PATHS: [&str; 13] = [
    "/tmdb/similar/1/movie",
    "/tmdb/recommend/1/tv",
    "/tmdb/credits/1/movie",
    "/tmdb/collection/1",
    "/tmdb/person/1",
    "/tmdb/person/credits/1",
    "/tmdb/seasons/1",
    "/tmdb/1/1",
    "/douban/1",
    "/douban/credits/1/movie",
    "/douban/recommend/1/tv",
    "/douban/person/1",
    "/douban/person/credits/1",
];

/// 这些请求访问的上游路径。
const UPSTREAM_PATHS: [&str; 14] = [
    "/3/movie/1/similar",
    "/3/tv/1/recommendations",
    "/3/movie/1/credits",
    "/3/collection/1",
    "/3/person/1",
    "/3/person/1/movie_credits",
    "/3/person/1/tv_credits",
    "/3/tv/1",
    "/3/tv/1/season/1",
    "/api/v2/movie/1",
    "/api/v2/tv/1",
    "/api/v2/movie/1/celebrities",
    "/api/v2/tv/1/recommendations",
    "/api/v2/elessar/subject/1",
];

/// 上游故障时的日志与响应不带 TMDB API key、豆瓣应用标识与签名、代理口令。
#[tokio::test]
async fn secrets_stay_out_of_logs_and_responses() {
    const TMDB_KEY: &str = "tmdb-key-must-not-leak";
    const DOUBAN_KEY: &str = "douban-key-must-not-leak";
    const PROXY_PASSWORD: &str = "proxy-password-must-not-leak";
    let harness = Harness::new("media_details_secrets").await;
    let proxy = MockProxy::start(Map::new()).await;
    let answers = [
        json!({"status": 500, "text": "oops", "content_type": "text/plain"}),
        json!({"status": 200, "text": "<html></html>", "content_type": "text/html"}),
        json!({"status": 401, "json": {"status_code": 7, "status_message": "Invalid API key"}}),
        // 断开连接
        Value::Null,
    ];
    let captured = Captured::default();
    // 进程级日志层：否则并行用例的线程先走到日志点时，`tracing` 会把它缓存成关闭，这里就收不到
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
    let guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(captured.clone()));
    let mut responses = String::new();
    for (index, answer) in answers.iter().enumerate() {
        let settings = load_settings(
            &harness.chain_dir(&format!("s{index}")),
            &Map::new(),
            TMDB_KEY,
            &proxy.url(),
        );
        let env = ChainEnv {
            proxy: &proxy,
            fake_key: DOUBAN_KEY,
            fake_key2: DOUBAN_KEY,
            load_ts: "20261209",
            call_ts: "20261210",
            user_agent: "test",
            user_uid: "test",
        };
        let parts = env.build(&settings, &ParseOptions::default_shared());
        let app = harness.chain_app(&Arc::new(parts.chain), &settings);
        let drops = json!({"api.themoviedb.org": 999, "frodo.douban.com": 999});
        proxy.configure(&[], answer.is_null().then_some(&drops));
        if !answer.is_null() {
            let hosts = ["api.themoviedb.org", "frodo.douban.com"];
            let routes: Vec<Value> = UPSTREAM_PATHS
                .iter()
                .map(|path| {
                    let host = hosts[usize::from(path.starts_with("/api"))];
                    json!({"host": host, "path": path, "query": {}, "responses": [answer]})
                })
                .collect();
            proxy.configure(&routes, None);
        }
        for path in DETAIL_PATHS {
            let request = json!({"method": "GET", "path": path, "query": [], "user": "user"});
            let response = harness.exchange(&app, &request).await;
            assert_eq!(response["status"], json!(200), "{path}：{response}");
            let _ = writeln!(responses, "{response}");
        }
        let (log, unmatched) = proxy.take();
        assert!(!log.is_empty());
        assert!(unmatched.is_empty(), "{unmatched:?}");
    }

    // 带口令的代理连不上。
    let address = format!("http://someone:{PROXY_PASSWORD}@127.0.0.1:9");
    let settings = load_settings(&harness.chain_dir("proxy"), &Map::new(), TMDB_KEY, &address);
    let chain = proxied_chain(&settings, &address, DOUBAN_KEY, Duration::from_secs(5));
    let app = harness.chain_app(&Arc::new(chain), &settings);
    for path in DETAIL_PATHS {
        let request = json!({"method": "GET", "path": path, "query": [], "user": "user"});
        let _ = writeln!(responses, "{}", harness.exchange(&app, &request).await);
    }
    drop(guard);

    let logs = captured.0.lock().unwrap().clone();
    assert!(
        logs.contains("TMDB") || logs.contains("themoviedb"),
        "应记录故障：{logs}"
    );
    for (kind, text) in [("日志", &logs), ("响应", &responses)] {
        for secret in [TMDB_KEY, DOUBAN_KEY, PROXY_PASSWORD, "_sig=", "api_key="] {
            assert!(!text.contains(secret), "{kind}含有 {secret}：{text}");
        }
    }
}
