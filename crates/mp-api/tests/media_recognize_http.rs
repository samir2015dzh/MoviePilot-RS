//! 工单 #90 的识别、手动刮削与过滤规则测试接口的契约回放（6 个接口）。
//!
//! 契约由 `scripts/export_media_recognize_contract.py` 在 Python 版上导出（`contracts/media_recognize/`），比较状态码、
//! 响应体、发出的请求与被隔离的模块异常；手动刮削另比较每次请求后的目录树。外部服务由本地 mock 代理按场景应答。
//! 契约里标了 `deviation` 的场景按其中的说明比较。Python 没有的授权、符号链接与停机行为另有测试。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-recognize/tests/support/chain.rs"]
mod chain_support;
#[path = "../../mp-db/tests/support/mod.rs"]
mod pg;
#[path = "../../mp-recognize/tests/support/mod.rs"]
mod support;
#[path = "../../mp-scrape/tests/common/tree.rs"]
mod tree;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use chain_support::{ChainEnv, ModuleErrors, load_settings};
use http_body_util::BodyExt;
use mp_api::media::ChainCatalog;
use mp_api::recognize::ChainRecognizer;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_media::cache::TlruCache;
use mp_media::fanart::{FanartClient, FanartConfig};
use mp_meta::ParseOptions;
use mp_scrape::control::STOPPED_MESSAGE;
use mp_scrape::{MetadataModules, ScrapeSettings, TmdbApiSource, TmdbScraper};
use pg::TestDb;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::MockProxy;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const ANONYMOUS: &str = "anonymous";
const ROOT: &str = "<root>";

fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../contracts/media_recognize/{name}.json"));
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
            "mp-api-recognize-{label}-p{}n{number}",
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

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&bytes)}));
    (status, body)
}

/// 沙箱目录里的部署配置；图片下载走 mock 代理。
fn deployment(sandbox: &TempDir, api_key: &str, proxy: &str) -> Settings {
    let root = sandbox.0.display();
    let env = [
        ("CONFIG_DIR", format!("{root}/config")),
        ("MOVIEPILOT_SECRETS_DIR", format!("{root}/secrets")),
        ("HOME", root.to_string()),
        ("API_TOKEN", api_key.to_owned()),
        ("FS_PROXY_ENABLED", "false".to_owned()),
        ("PROXY_HOST", proxy.to_owned()),
    ];
    let env = Environment::new(env.map(|(name, value)| (name.to_owned(), value)));
    let public = PyValue::str(format!("{root}/public"));
    Settings::load_with(env, vec![("FRONTEND_PATH".to_owned(), public)]).unwrap()
}

/// 一份契约的回放环境：一次性库上的真实登录、mock 代理与媒体目录。
struct Harness {
    contract: Value,
    proxy: MockProxy,
    _db: TestDb,
    sandbox: TempDir,
    pool: PgPool,
    service: Arc<AuthService>,
    tokens: Map<String, Value>,
}

/// 按一个场景装配的应用。
struct App {
    router: Router,
    state: AppState,
    errors: Arc<ModuleErrors>,
}

impl Harness {
    async fn new(name: &str, label: &str) -> Self {
        let contract = contract(name);
        let materials: Map<String, Value> = contract["materials"]
            .as_object()
            .unwrap()
            .iter()
            .flat_map(|(group, items)| {
                let items = items.as_object().unwrap().iter();
                items.map(move |(name, body)| (format!("{group}/{name}"), body.clone()))
            })
            .collect();
        let proxy = MockProxy::start(materials).await;
        if contract.get("images").is_some() {
            proxy.set_images(tree::images(&contract));
        }
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new(label);
        for dir in ["config", "secrets", "public", "root"] {
            std::fs::create_dir_all(sandbox.0.join(dir)).unwrap();
        }
        let api_key = contract["environment"]["api_key"].as_str().unwrap();
        let settings = Arc::new(RwLock::new(deployment(&sandbox, api_key, &proxy.url())));
        let service = Arc::new(AuthService::new(pool.clone(), settings));
        let mut harness = Self {
            contract,
            proxy,
            _db: db,
            sandbox,
            pool,
            service,
            tokens: Map::new(),
        };
        harness.sign_in().await;
        harness
    }

    /// 初始化管理员，按契约的权限建其他用户并登录。
    async fn sign_in(&mut self) {
        let app = mp_api::router(self.state());
        let body = json!({
            "username": "admin", "password": PASSWORD, "confirm_password": PASSWORD,
            "api_key": self.contract["environment"]["api_key"],
        });
        let request = Request::post("/api/v1/login/initialization")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let (status, body) = send(&app, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let principals = self.contract["principals"].as_object().unwrap().clone();
        for (name, principal) in &principals {
            if name != "admin" {
                sqlx::query(
                    "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                     is_superuser, is_otp, permissions, settings, notification_identity) \
                     SELECT $1, 'local', NULL, hashed_password, true, false, false, (CAST($2 AS jsonb) || '{\"search\": true, \"subscribe\": true}')::json, \
                     NULL, $1 FROM \"user\" WHERE name = 'admin'",
                )
                .bind(name)
                .bind(principal["permissions"].to_string())
                .execute(&self.pool)
                .await
                .unwrap();
            }
            let request = Request::post("/api/v1/login/access-token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("username={name}&password={PASSWORD}")))
                .unwrap();
            let (status, body) = send(&app, request).await;
            assert_eq!(status, StatusCode::OK, "{name}：{body}");
            let token = format!("Bearer {}", body["access_token"].as_str().unwrap());
            self.tokens.insert(name.clone(), json!(token));
        }
    }

    fn state(&self) -> AppState {
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&self.service));
        state
    }

    async fn seed(&self, key: &str, value: Option<&Value>) {
        sqlx::query("DELETE FROM systemconfig WHERE key = $1")
            .bind(key)
            .execute(&self.pool)
            .await
            .unwrap();
        if let Some(value) = value {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
                .bind(key)
                .bind(value.to_string())
                .execute(&self.pool)
                .await
                .unwrap();
        }
    }

    fn scenario(&self, name: &str) -> &Value {
        let mut scenarios = list(&self.contract["scenarios"]).iter();
        scenarios.find(|item| item["name"] == name).unwrap()
    }

    /// 按场景设置新建识别链（缓存为空）与应用，并换上场景的应答。
    fn app(&self, scenario: &Value) -> App {
        let environment = &self.contract["environment"];
        let text = |name: &str| environment[name].as_str().unwrap();
        let mut values = environment["baseline"].as_object().unwrap().clone();
        values.insert("FANART_API_KEY".to_owned(), environment["fake_key"].clone());
        let name = scenario["name"].as_str().unwrap();
        let settings = load_settings(
            &self.sandbox.0.join("chain").join(name),
            &values,
            text("fake_key"),
            &self.proxy.url(),
        );
        let parts = ChainEnv {
            proxy: &self.proxy,
            fake_key: text("fake_key"),
            fake_key2: text("fake_key2"),
            load_ts: text("load_ts"),
            call_ts: text("call_ts"),
            user_agent: "test",
            user_uid: "test",
        }
        .build(&settings, &ParseOptions::default_shared());
        let errors = Arc::new(ModuleErrors::default());
        let tmdb = parts.tmdb.clone();
        let images = MetadataModules {
            fanart: Some(Arc::new(FanartClient::new(
                FanartConfig::from_settings(&settings),
                Arc::new(TlruCache::new(256)),
                Duration::from_hours(1),
            ))),
            tmdb: Some(TmdbScraper::new(Arc::new(TmdbApiSource::new(move |_| {
                tmdb.clone()
            })))),
            douban: Some(Arc::new(parts.douban)),
            douban_enabled: true,
        };
        let chain = Arc::new(parts.chain.with_hooks(errors.clone()));
        let catalog = ChainCatalog::new(
            Arc::clone(&chain),
            images,
            ScrapeSettings::from_settings(&settings),
        );
        let state = self.state();
        state.set_recognizer(Arc::new(ChainRecognizer::new(chain)));
        state.set_media_catalog(Arc::new(catalog));
        self.proxy.configure(list(&scenario["routes"]), None);
        App {
            router: mp_api::router(state.clone()),
            state,
            errors,
        }
    }

    fn root(&self) -> PathBuf {
        self.sandbox.0.join("root")
    }

    /// 清空媒体目录并按场景建树。
    fn rebuild(&self, scenario: &Value) {
        std::fs::remove_dir_all(self.root()).unwrap();
        std::fs::create_dir_all(self.root()).unwrap();
        tree::build_tree(&self.root(), scenario["tree"].as_object().unwrap());
    }

    fn request(&self, request: &Value) -> Request<Body> {
        let mut query = form_urlencoded::Serializer::new(String::new());
        for pair in list(&request["query"]) {
            query.append_pair(pair[0].as_str().unwrap(), pair[1].as_str().unwrap());
        }
        let path = request["path"].as_str().unwrap();
        let mut builder = Request::builder()
            .method(request["method"].as_str().unwrap())
            .uri(format!("/api/v1{path}?{}", query.finish()));
        // 有意差异：规则测试只给超级管理员。
        let user = match (
            request["path"].as_str().unwrap(),
            request["user"].as_str().unwrap(),
        ) {
            ("/system/ruletest", "user") => "admin",
            (_, user) => user,
        };
        if user != ANONYMOUS {
            builder = builder.header("authorization", self.tokens[user].as_str().unwrap());
        }
        for (name, value) in request["headers"].as_object().into_iter().flatten() {
            builder = builder.header(name, value.as_str().unwrap());
        }
        let content = match (request.get("raw"), request.get("body")) {
            (Some(raw), _) => raw.as_str().unwrap().to_owned(),
            (None, Some(body)) => body
                .to_string()
                .replace(ROOT, &self.root().display().to_string()),
            (None, None) => String::new(),
        };
        if !content.is_empty() {
            builder = builder.header("content-type", "application/json");
        }
        builder.body(Body::from(content)).unwrap()
    }

    async fn exchange(&self, app: &App, request: &Value) -> Value {
        let (status, body) = send(&app.router, self.request(request)).await;
        json!({"status": status.as_u16(), "json": body})
    }

    /// 上次取出之后发出的请求；`seen` 为已取出的数量。
    fn requests(&self, seen: &mut usize) -> Vec<Value> {
        let (log, unmatched) = self.proxy.take();
        assert!(unmatched.is_empty(), "契约没有的请求：{unmatched:?}");
        let mut requests = support::briefs(&log[*seen..]);
        *seen = log.len();
        support::sort_briefs(&mut requests);
        requests
    }

    /// 回放全部场景；`compared_error` 选出要比较的模块异常。
    async fn replay(&self, compared_error: impl Fn(&Value) -> bool) {
        let mut failures = Failures::default();
        let mut exchanges = 0;
        for scenario in list(&self.contract["scenarios"]) {
            let name = scenario["name"].as_str().unwrap();
            let app = self.app(scenario);
            self.seed("ScrapingSwitchs", scenario.get("switchs")).await;
            let deviation = scenario.get("deviation");
            let unchanged = deviation.is_some_and(|item| item["unchanged"] == true);
            let mut seen = 0;
            for (index, expected) in list(&scenario["exchanges"]).iter().enumerate() {
                exchanges += 1;
                let request = &expected["request"];
                let label = label(name, index, request);
                let mut before = None;
                if scenario.get("tree").is_some() {
                    self.rebuild(scenario);
                    before = Some(tree::tree(&self.root()));
                }
                let mut response = self.exchange(&app, request).await;
                if let Some(deviation) = deviation {
                    assert_eq!(response["json"]["message"], deviation["message"], "{label}");
                    if unchanged {
                        assert_eq!(response["json"]["success"], false, "{label}");
                        assert_eq!(before, Some(tree::tree(&self.root())), "{label}");
                        assert_eq!(self.requests(&mut seen), Vec::<Value>::new(), "{label}");
                        continue;
                    }
                    response["json"]["message"] = expected["response"]["json"]["message"].clone();
                }
                failures.compare(&label, "response", &expected["response"], &response);
                let mut wanted = list(&expected["requests"]).to_vec();
                support::sort_briefs(&mut wanted);
                let requests = self.requests(&mut seen);
                failures.compare(&label, "requests", &json!(wanted), &json!(requests));
                let errors = list(&expected["module_errors"]).iter();
                let errors: Vec<_> = errors.filter(|error| compared_error(error)).collect();
                failures.compare(
                    &label,
                    "module_errors",
                    &json!(errors),
                    &json!(app.errors.take()),
                );
                if let Some(wanted) = expected.get("final_tree") {
                    let mut actual = tree::tree(&self.root());
                    tree::normalize_tree(list(wanted), &mut actual, &self.material_hashes());
                    failures.compare(&label, "final_tree", wanted, &json!(actual));
                }
            }
        }
        failures.finish();
        assert_eq!(json!(exchanges), self.contract["meta"]["exchanges"]);
    }

    fn material_hashes(&self) -> HashSet<String> {
        use sha2::{Digest, Sha256};
        let images = tree::images(&self.contract);
        let hashes = images
            .values()
            .map(|bytes| tree::hex(&Sha256::digest(bytes)));
        hashes.collect()
    }

    /// 刮削 `path` 的请求。
    fn scrape(user: &str, path: &Path) -> Value {
        json!({
            "method": "POST", "path": "/media/scrape/local", "query": [], "user": user,
            "body": {"storage": "local", "type": "dir", "path": path},
        })
    }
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
    let content = ["query", "raw", "body"]
        .iter()
        .find_map(|key| request.get(*key))
        .map_or_else(String::new, |value| {
            value.to_string().chars().take(300).collect()
        });
    format!(
        "{name}#{index} {} {} {} {content}",
        request["method"], request["path"], request["user"]
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recognize_matches_python_contract() {
    let harness = Harness::new("recognize", "recognize").await;
    harness.replay(|_| true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scrape_matches_python_contract() {
    let harness = Harness::new("scrape", "scrape").await;
    harness.replay(|_| true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rule_test_matches_python_contract() {
    let harness = Harness::new("ruletest", "ruletest").await;
    harness
        .seed("UserFilterRuleGroups", harness.contract.get("rule_groups"))
        .await;
    harness
        .seed("CustomFilterRules", harness.contract.get("custom_rules"))
        .await;
    // 规则执行失败在 Rust 只写日志，不经识别链的模块调度。
    harness
        .replay(|error| error["module"] != "FilterModule")
        .await;
}

/// 管理用户只能刮削已配置目录里的对象；范围外的对象存在与否得到同样的响应，不发出请求。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managers_only_scrape_configured_directories() {
    let harness = Harness::new("scrape", "scrape_scope").await;
    let scenario = harness.scenario("movie_dir");
    let app = harness.app(scenario);
    harness.rebuild(scenario);
    let library = harness.root().join("movies");
    let movie = library.join("Fight Club (1999)");
    let outside = harness.sandbox.0.join("outside");
    let secret = outside.join("Fight Club (1999)");
    std::fs::create_dir_all(&secret).unwrap();
    std::fs::write(secret.join("Fight.Club.1999.mkv"), "video").unwrap();
    std::os::unix::fs::symlink(&secret, library.join("link")).unwrap();
    let directories = json!([{"library_path": library, "library_storage": "local"}]);
    harness.seed("Directories", Some(&directories)).await;

    let mut refused = Vec::new();
    for path in [
        secret.clone(),
        outside.join("missing"),
        library.join("link"),
        library.join("../../outside/Fight Club (1999)"),
    ] {
        let response = harness
            .exchange(&app, &Harness::scrape("manager", &path))
            .await;
        assert_eq!(response["status"], 403, "{}：{response}", path.display());
        refused.push(response);
    }
    refused.dedup();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(harness.requests(&mut 0).is_empty());
    assert_eq!(std::fs::read_dir(&secret).unwrap().count(), 1);

    let response = harness
        .exchange(&app, &Harness::scrape("manager", &movie))
        .await;
    assert_eq!(response["json"]["success"], true, "{response}");
    assert!(movie.join("Fight.Club.1999.1080p.nfo").is_file());

    for (user, status) in [("user", 403), (ANONYMOUS, 401)] {
        let response = harness.exchange(&app, &Harness::scrape(user, &movie)).await;
        assert_eq!(response["status"], status, "{user}：{response}");
    }
}

/// 目录里指向范围外的链接不跟随，消息里写明跳过的数量；超级管理员也一样。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn links_leaving_the_directory_are_skipped() {
    let harness = Harness::new("scrape", "scrape_links").await;
    let scenario = harness.scenario("tv_root");
    let app = harness.app(scenario);
    harness.rebuild(scenario);
    let show = harness.root().join("tv/Breaking Bad (2008)");
    let outside = harness.sandbox.0.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("Breaking.Bad.S02E01.mkv"), "video").unwrap();
    std::os::unix::fs::symlink(&outside, show.join("Season 2")).unwrap();
    let response = harness
        .exchange(&app, &Harness::scrape("admin", &show))
        .await;
    let message = response["json"]["message"].as_str().unwrap();
    assert_eq!(response["json"]["success"], true, "{message}");
    assert!(
        message.ends_with("，已跳过 1 个不在允许范围内的目录"),
        "{message}"
    );
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    assert!(show.join("Season 1/season.nfo").is_file());
}

/// 客户端断开后刮削继续做完；停机后不再开始新的刮削。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scraping_outlives_the_client_but_not_the_service() {
    let harness = Harness::new("scrape", "scrape_stop").await;
    let scenario = harness.scenario("movie_dir");
    let app = harness.app(scenario);
    harness.rebuild(scenario);
    let movie = harness.root().join("movies/Fight Club (1999)");
    let request = Harness::scrape("admin", &movie);
    let client = tokio::spawn(app.router.clone().oneshot(harness.request(&request)));
    let deadline = tokio::time::Instant::now() + Duration::from_mins(1);
    while harness.proxy.take().0.is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "刮削没有开始");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    client.abort();
    let written = ["Fight.Club.1999.1080p.nfo", "poster.jpg", "logo.png"];
    while !written.iter().all(|name| movie.join(name).is_file()) {
        assert!(tokio::time::Instant::now() < deadline, "刮削没有做完");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    app.state.scrape_control().stop();
    harness.rebuild(scenario);
    let response = harness.exchange(&app, &request).await;
    assert_eq!(response["status"], 200, "{response}");
    assert_eq!(response["json"]["success"], false);
    assert_eq!(response["json"]["message"], STOPPED_MESSAGE);
    assert_eq!(std::fs::read_dir(&movie).unwrap().count(), 2);
}
