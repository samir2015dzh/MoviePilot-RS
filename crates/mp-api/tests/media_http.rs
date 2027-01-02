//! 工单 #77 的 `/media` 查询接口契约回放（8 个接口）。
//!
//! 契约由 `scripts/export_media_api_contract.py` 在 Python 版上导出：
//! - `contracts/media_api/query.json`：搜索、详情、季、剧集组与剧集组季，走真实识别链，TMDB、豆瓣、Fanart 由本地
//!   mock 代理按场景应答；比较状态码、响应体、发出的请求与被隔离的模块异常；
//! - `contracts/media_api/status.json`：批量状态，一次性库上执行种子 SQL，另比较对共享关系端口的调用；
//! - `contracts/media_api/mapping.json`：共享关系查询与按需查找，端口与匹配都是替身。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-recognize/tests/support/chain.rs"]
mod chain_support;
#[path = "../../mp-recognize/tests/support/mapping.rs"]
mod mapping_support;
#[path = "../../mp-db/tests/support/mod.rs"]
mod pg;
#[path = "../../mp-recognize/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use chain_support::{ChainEnv, ModuleErrors, load_settings};
use http_body_util::BodyExt;
use mapping_support::{TablePort, query_value, relation};
use mp_api::media::ChainCatalog;
use mp_api::recognize::ChainRecognizer;
use mp_api::subscriptions::SubscriptionRuntime;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_media::cache::TlruCache;
use mp_media::fanart::{FanartClient, FanartConfig};
use mp_meta::ParseOptions;
use mp_recognize::mapping::lookup::{MappingMatcher, MediaMappingLookup};
use mp_recognize::mapping::tasks::BackgroundTasks;
use mp_recognize::mapping::{MediaMappingPort, MediaMappingQuery};
use mp_scrape::{MetadataModules, ScrapeSettings, TmdbApiSource, TmdbScraper};
use mp_subscribe::SubscriptionIdentity;
use mp_subscribe::lookup::{BoxFuture, IdentityProjector, ProjectedIdentity};
use pg::TestDb;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::MockProxy;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const ANONYMOUS: &str = "anonymous";

fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../contracts/media_api/{name}.json"));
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
            "mp-api-media-{label}-p{}n{number}",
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

    /// 初始化管理员，按契约的编号建两个普通用户并登录。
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
        for name in ["user", "other"] {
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
        for name in ["admin", "user", "other"] {
            let request = Request::post("/api/v1/login/access-token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("username={name}&password={PASSWORD}")))
                .unwrap();
            let (status, body) = send(&app, request).await;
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
        let path = request["path"].as_str().unwrap().replace(' ', "%20");
        let mut uri = format!("/api/v1{path}");
        if let Some(query) = request.get("query").filter(|query| !list(query).is_empty()) {
            let mut out = form_urlencoded::Serializer::new(String::new());
            for pair in list(query) {
                out.append_pair(pair[0].as_str().unwrap(), pair[1].as_str().unwrap());
            }
            uri = format!("{uri}?{}", out.finish());
        }
        let mut builder = Request::builder()
            .method(request["method"].as_str().unwrap())
            .uri(uri);
        let user = request["user"].as_str().unwrap();
        if user != ANONYMOUS {
            builder = builder.header("authorization", self.tokens[user].as_str().unwrap());
        }
        let content = match (request.get("raw"), request.get("body")) {
            (Some(raw), _) => Some(raw.as_str().unwrap().to_owned()),
            (None, Some(body)) => Some(body.to_string()),
            (None, None) => None,
        };
        if content.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let body = content.map_or_else(Body::empty, Body::from);
        let (status, body) = send(app, builder.body(body).unwrap()).await;
        json!({"status": status.as_u16(), "json": body})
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

/// 契约里的响应。有意差异：无效的媒体类型说明原因，不再报内部错误。
fn wanted_response(exchange: &Value) -> Value {
    let mut wanted = exchange["response"].clone();
    let query = exchange["request"]["query"].as_array();
    let kind = query.and_then(|q| q.iter().find(|q| q[0] == "type_name"));
    if wanted["status"] == 500 && kind.is_some_and(|q| q[1] != "电影" && q[1] != "电视剧") {
        wanted["status"] = json!(400);
        wanted["json"]["message"] = json!("不支持的媒体类型");
    }
    wanted
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn query_endpoints_match_python_contract() {
    let contract = contract("query");
    let harness = Harness::new("media_query").await;
    let environment = &contract["environment"];
    let materials: Map<String, Value> = contract["materials"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(group, items)| {
            items
                .as_object()
                .unwrap()
                .iter()
                .map(move |(name, body)| (format!("{group}/{name}"), body.clone()))
        })
        .collect();
    let proxy = MockProxy::start(materials).await;
    let fake_key = environment["fake_key"].as_str().unwrap();
    let mut failures = Failures::default();
    let mut exchanges = 0;
    for scenario in list(&contract["scenarios"]) {
        let name = scenario["name"].as_str().unwrap();
        let mut values = environment["baseline"].as_object().unwrap().clone();
        values.insert("FANART_ENABLE".to_owned(), json!(false));
        values.insert("FANART_API_KEY".to_owned(), json!(fake_key));
        values.insert("FANART_LANG".to_owned(), json!("zh,en"));
        if let Some(overrides) = scenario.get("settings").and_then(Value::as_object) {
            values.extend(overrides.clone());
        }
        let settings = load_settings(
            &harness.sandbox.0.join("chain").join(name),
            &values,
            fake_key,
            &proxy.url(),
        );
        // 接口每次请求读取搜索来源，改的是运行中的配置。
        // 接口每次请求读取搜索来源，改的是运行中的配置。
        let search_source = PyValue::str(values["SEARCH_SOURCE"].as_str().unwrap());
        harness
            .settings
            .write()
            .unwrap()
            .update_setting("SEARCH_SOURCE", &search_source);
        let parts = ChainEnv {
            proxy: &proxy,
            fake_key,
            fake_key2: environment["fake_key2"].as_str().unwrap(),
            load_ts: environment["load_ts"].as_str().unwrap(),
            call_ts: environment["call_ts"].as_str().unwrap(),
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
        let app = harness.app(|state| {
            state.set_recognizer(Arc::new(ChainRecognizer::new(chain)));
            state.set_media_catalog(Arc::new(catalog));
        });
        proxy.configure(list(&scenario["routes"]), scenario.get("drop_hosts"));
        let mut seen = 0;
        for (index, expected) in list(&scenario["exchanges"]).iter().enumerate() {
            exchanges += 1;
            let request = &expected["request"];
            let label = label(name, index, request);
            let response = harness.exchange(&app, request).await;
            failures.compare(&label, "response", &wanted_response(expected), &response);
            let (log, unmatched) = proxy.take();
            failures.compare(&label, "unmatched", &json!([]), &json!(unmatched));
            let mut requests = support::briefs(&log[seen..]);
            seen = log.len();
            support::sort_briefs(&mut requests);
            let mut wanted = list(&expected["requests"]).to_vec();
            support::sort_briefs(&mut wanted);
            failures.compare(&label, "requests", &json!(wanted), &json!(requests));
            failures.compare(
                &label,
                "module_errors",
                &expected["module_errors"],
                &json!(errors.take()),
            );
        }
    }
    failures.finish();
    assert_eq!(json!(exchanges), contract["meta"]["exchanges"]);
}

/// 契约里的订阅身份投影。
struct TableProjector(Value);

impl IdentityProjector for TableProjector {
    fn project<'a>(
        &'a self,
        identity: &'a SubscriptionIdentity,
    ) -> BoxFuture<'a, Result<Option<ProjectedIdentity>, String>> {
        Box::pin(async move {
            if identity.media_id == "bad" {
                return Err("投影失败".into());
            }
            let key = format!("{}:{}", identity.media_source, identity.media_id);
            Ok(self.0.get(&key).map(|found| ProjectedIdentity {
                media_id: found["id"].to_string(),
                season: found["season"].as_i64(),
            }))
        })
    }
}

#[tokio::test]
async fn status_endpoint_matches_python_contract() {
    let contract = contract("status");
    let harness = Harness::new("media_status").await;
    for statement in list(&contract["seed"]) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(statement.as_str().unwrap().to_owned()))
            .execute(&harness.pool)
            .await
            .unwrap();
    }
    let port = TablePort::new(contract["mappings"].clone());
    let app = harness.app(|state| {
        state.set_media_mapping(port.clone());
        state.set_subscriptions(SubscriptionRuntime {
            projector: Arc::new(TableProjector(contract["projections"].clone())),
            ..SubscriptionRuntime::default()
        });
    });
    let mut failures = Failures::default();
    let exchanges = list(&contract["exchanges"]);
    for (index, expected) in exchanges.iter().enumerate() {
        let request = &expected["request"];
        let label = label("status", index, request);
        let response = harness.exchange(&app, request).await;
        failures.compare(&label, "response", &expected["response"], &response);
        failures.compare(&label, "port", &expected["port"], &json!(port.take()));
    }
    failures.finish();
    assert_eq!(json!(exchanges.len()), contract["meta"]["exchanges"]);
}

/// 占满查找名额，直到进程结束都不返回。
fn saturate(lookup: &Arc<MediaMappingLookup>) {
    for id in 1..=mp_recognize::mapping::lookup::MATCH_LIMIT {
        let lookup = Arc::clone(lookup);
        tokio::spawn(async move {
            let query = MediaMappingQuery::new("plugin-x", &id.to_string(), None, None).unwrap();
            let _ = lookup.lookup(&query).await;
        });
    }
}

#[tokio::test]
async fn mapping_endpoints_match_python_contract() {
    let contract = contract("mapping");
    let harness = Harness::new("media_mapping").await;
    let port = TablePort::new(contract["mappings"].clone());
    let asked: Arc<Mutex<Vec<Value>>> = Arc::default();
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let matcher: MappingMatcher = {
        let (asked, started) = (Arc::clone(&asked), Arc::clone(&started));
        let table = contract["matches"].clone();
        Arc::new(move |query: MediaMappingQuery| {
            if query.media_source() == "plugin-x" {
                started.add_permits(1);
                return Box::pin(std::future::pending());
            }
            asked.lock().unwrap().push(query_value(&query));
            let found = if query.media_id() == "bad" {
                Err("匹配失败".to_owned())
            } else {
                Ok(relation(&table, &query))
            };
            Box::pin(async move { found })
        })
    };
    let lookup = |tasks: &BackgroundTasks| {
        Arc::new(MediaMappingLookup::new(
            Some(port.clone() as Arc<dyn MediaMappingPort>),
            Arc::clone(&matcher),
            tasks.clone(),
        ))
    };
    let app = |lookup: Arc<MediaMappingLookup>| {
        harness.app(|state| {
            state.set_media_mapping(port.clone());
            state.set_media_mapping_lookup(lookup);
        })
    };
    let ready = app(lookup(&BackgroundTasks::default()));
    let busy = lookup(&BackgroundTasks::default());
    saturate(&busy);
    let limit = u32::try_from(mp_recognize::mapping::lookup::MATCH_LIMIT).unwrap();
    let _permits = started.acquire_many(limit).await.unwrap();
    let busy = app(busy);
    let tasks = BackgroundTasks::default();
    let closed = app(lookup(&tasks));
    tasks.close();
    let missing = harness.app(|_| ());
    port.take();

    let mut failures = Failures::default();
    let exchanges = list(&contract["exchanges"]);
    for (index, expected) in exchanges.iter().enumerate() {
        let request = &expected["request"];
        let app = match request["mode"].as_str().unwrap() {
            "ready" => &ready,
            "busy" => &busy,
            "closed" => &closed,
            "missing" => &missing,
            other => panic!("未知模式 {other}"),
        };
        let label = label(request["mode"].as_str().unwrap(), index, request);
        let response = harness.exchange(app, request).await;
        failures.compare(&label, "response", &expected["response"], &response);
        failures.compare(&label, "port", &expected["port"], &json!(port.take()));
        let found = std::mem::take(&mut *asked.lock().unwrap());
        failures.compare(&label, "matches", &expected["matches"], &json!(found));
    }
    failures.finish();
    assert_eq!(json!(exchanges.len()), contract["meta"]["exchanges"]);
}
