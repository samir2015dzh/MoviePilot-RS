//! 工单 #69 的种子缓存接口契约回放（`/torrent/cache*` 5 个接口）。
//!
//! `contracts/rss/api.json` 由 `scripts/export_rss_contract.py` 在 Python 版上导出；资源包、站点 HTTP 与媒体识别换成与
//! 导出脚本相同的替身，逐项比较状态码、集合响应头、响应体与下载失败台账。
//!
//! 同一套环境另验证订阅刷新（工单 #81）的正式装配。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-site-access/tests/support/mod.rs"]
mod fakes;
#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use fakes::{FakeHttp, FakeSites};
use http_body_util::BodyExt;
use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery};
use mp_api::subscriptions::SubscriptionRuntime;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_resource::service::SitesApi;
use mp_runtime::clock::ManualClock;
use mp_site::throttle::RequestRateLimiter;
use mp_subscribe::chain::{MediaRequest, SubscriptionMedia};
use mp_subscribe::metadata::CheckHost;
use mp_subscribe_refresh::{RefreshRequest, ScheduleStore as _};
use mp_torrent::TorrentFileCache;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const HEADERS: [&str; 4] = ["x-total-count", "x-result-count", "x-page", "x-page-size"];

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/rss/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("mp-api-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Reply {
    status: StatusCode,
    headers: Map<String, Value>,
    bytes: Vec<u8>,
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let mut headers = Map::new();
    for name in HEADERS {
        if let Some(value) = response.headers().get(name) {
            headers.insert(name.to_owned(), json!(value.to_str().unwrap()));
        }
    }
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Reply {
        status,
        headers,
        bytes,
    }
}

async fn login(app: &Router, username: &str) -> String {
    let reply = send(
        app,
        Request::post("/api/v1/login/access-token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "username={username}&password={PASSWORD}"
            )))
            .unwrap(),
    )
    .await;
    let body: Value = serde_json::from_slice(&reply.bytes).unwrap_or(Value::Null);
    assert_eq!(reply.status, StatusCode::OK, "{username}: {body}");
    format!("Bearer {}", body["access_token"].as_str().unwrap())
}

async fn execute(pool: &PgPool, sql: String) {
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

/// 按识别名或“来源:ID”查表的识别服务。
#[derive(Debug, Default)]
struct Table(Mutex<Value>);

impl Table {
    fn find(&self, key: &str) -> Option<MediaInfo> {
        let table = self.0.lock().unwrap();
        Some(MediaInfo::from_dict(table.get(key)?.as_object()?).unwrap())
    }
}

impl MediaRecognizer for Table {
    fn parse_options(&self) -> Arc<ParseOptions> {
        ParseOptions::default_shared()
    }

    fn recognize_by_path<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, Result<(MetaInfo, Option<MediaInfo>), String>> {
        unreachable!("种子缓存不按路径识别")
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        _: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let found = self.find(&meta.name());
        Box::pin(async move { Ok(found) })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        _: Option<i64>,
        _: i64,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { Vec::new() })
    }

    fn recognize_media<'a>(
        &'a self,
        _: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let found = self.find(&format!("{media_source}:{media_id}"));
        Box::pin(async move { Ok(found) })
    }
}

struct Harness {
    _db: TestDb,
    _sandbox: TempDir,
    pool: PgPool,
    app: Router,
    tokens: Map<String, Value>,
    sites: Arc<FakeSites>,
    http: Arc<FakeHttp>,
    media: Arc<Table>,
    service: Arc<AuthService>,
    state: AppState,
}

impl Harness {
    async fn new(label: &str, contract: &Value) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new(label);
        let root = sandbox.0.display().to_string();
        for dir in ["config", "secrets", "public"] {
            std::fs::create_dir_all(sandbox.0.join(dir)).unwrap();
        }
        let env = Environment::new([
            ("CONFIG_DIR".to_owned(), format!("{root}/config")),
            (
                "MOVIEPILOT_SECRETS_DIR".to_owned(),
                format!("{root}/secrets"),
            ),
            ("HOME".to_owned(), root.clone()),
        ]);
        let settings = Settings::load_with(
            env,
            vec![(
                "FRONTEND_PATH".to_owned(),
                PyValue::str(format!("{root}/public")),
            )],
        )
        .unwrap();
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let sites = Arc::new(FakeSites::default());
        let http = Arc::new(FakeHttp::default());
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        state.set_sites_api(Arc::clone(&sites) as Arc<dyn SitesApi>);
        let mut deps = fakes::access(
            pool.clone(),
            Arc::clone(&http),
            Arc::clone(&sites),
            Arc::new(RequestRateLimiter::default()),
            fakes::settings(contract),
        )
        .into_deps();
        deps.tz = jiff::tz::TimeZone::get("Asia/Shanghai").unwrap();
        state.set_site_access(Arc::new(mp_site_access::SiteAccess::new(deps)));
        let media = Arc::new(Table::default());
        state.set_recognizer(Arc::clone(&media) as Arc<dyn MediaRecognizer>);
        let app = mp_api::router(state.clone());
        let reply = send(
            &app,
            Request::post("/api/v1/login/initialization")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": "test-api-key-0123456789"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        let mut principals: Vec<&Value> = contract["principals"]
            .as_object()
            .unwrap()
            .values()
            .collect();
        principals.sort_by_key(|p| p["id"].as_i64().unwrap());
        for principal in principals.iter().filter(|p| p["name"] != "admin") {
            sqlx::query(
                "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                 is_superuser, is_otp, permissions, settings, notification_identity) \
                 SELECT $1, 'local', NULL, hashed_password, true, $2, false, CAST($3 AS json), \
                 NULL, $1 FROM \"user\" WHERE name = 'admin'",
            )
            .bind(principal["name"].as_str().unwrap())
            .bind(principal["is_superuser"].as_bool().unwrap())
            .bind(principal["permissions"].to_string())
            .execute(&pool)
            .await
            .unwrap();
        }
        let mut tokens = Map::new();
        for principal in principals {
            let name = principal["name"].as_str().unwrap();
            tokens.insert(name.to_owned(), json!(login(&app, name).await));
        }
        Self {
            _db: db,
            _sandbox: sandbox,
            pool,
            app,
            tokens,
            sites,
            http,
            media,
            service,
            state,
        }
    }

    async fn prepare(&self, scenario: &Value) {
        for table in ["site", "systemconfig", "downloadfailure"] {
            execute(&self.pool, format!("TRUNCATE {table} RESTART IDENTITY")).await;
        }
        for statement in scenario["seed"].as_array().unwrap() {
            execute(&self.pool, statement.as_str().unwrap().to_owned()).await;
        }
        {
            let mut settings = self.service.settings_handle().write().unwrap();
            let mut values = settings.values().clone();
            scenario["mode"]
                .as_str()
                .unwrap_or("spider")
                .clone_into(&mut values.subscribe_mode);
            *settings = Settings::from_values(settings.environment().clone(), values);
        }
        let cleared = self
            .request(&json!({"method": "DELETE", "path": "/torrent/cache", "user": "admin"}))
            .await;
        assert_eq!(cleared["json"]["success"], true, "{cleared}");
        let list = scenario["indexer_list"].as_array().unwrap().clone();
        *self.sites.indexers.lock().unwrap() = list
            .iter()
            .map(|indexer| {
                let url = indexer["domain"].as_str().unwrap();
                let domain = mp_site::domain::site_domain(Some(url)).unwrap();
                (domain, indexer.clone())
            })
            .collect();
        *self.sites.list.lock().unwrap() = list;
        *self.media.0.lock().unwrap() = scenario["media"].clone();
        let replies = scenario["replies"].as_array().unwrap();
        self.http.replies.lock().unwrap().clone_from(replies);
    }

    async fn request(&self, request: &Value) -> Value {
        let path = request["path"].as_str().unwrap();
        let encoded: String = path
            .bytes()
            .map(|b| {
                if b.is_ascii_graphic() {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        let mut uri = format!("/api/v1{encoded}");
        if let Some(query) = request.get("query").and_then(Value::as_object) {
            let mut out = form_urlencoded::Serializer::new(String::new());
            for (key, value) in query {
                out.append_pair(key, value.as_str().unwrap());
            }
            uri = format!("{uri}?{}", out.finish());
        }
        let user = request["user"].as_str().unwrap();
        let reply = send(
            &self.app,
            Request::builder()
                .method(request["method"].as_str().unwrap())
                .uri(uri)
                .header("authorization", self.tokens[user].as_str().unwrap())
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let body: Value = serde_json::from_slice(&reply.bytes)
            .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&reply.bytes)}));
        json!({
            "status": reply.status.as_u16(),
            "headers": Value::Object(reply.headers),
            "json": body,
        })
    }
}

#[tokio::test]
async fn torrent_cache_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new("torrent_cache_http", &contract).await;
    let mut failures = Vec::new();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        harness.prepare(scenario).await;
        for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
            let request = &exchange["request"];
            let actual = harness.request(request).await;
            let label = format!("{name}#{index} {request}");
            if actual != exchange["response"] {
                failures.push(format!(
                    "{label}\n  期望 {}\n  实际 {actual}",
                    exchange["response"]
                ));
            }
            for statement in exchange["then"].as_array().into_iter().flatten() {
                execute(&harness.pool, statement.as_str().unwrap().to_owned()).await;
            }
            let ledger: Vec<String> =
                sqlx::query_scalar("SELECT fingerprint FROM downloadfailure ORDER BY id")
                    .fetch_all(&harness.pool)
                    .await
                    .unwrap();
            if json!(ledger) != exchange["failures"] {
                failures.push(format!(
                    "{label} 失败台账\n  期望 {}\n  实际 {ledger:?}",
                    exchange["failures"]
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// 识别不到任何媒体的订阅识别端口。
struct NoMedia;

impl SubscriptionMedia for NoMedia {
    fn parse_options(&self) -> Arc<ParseOptions> {
        ParseOptions::default_shared()
    }

    fn recognize<'a>(
        &'a self,
        _: Option<&'a mut MetaInfo>,
        _: MediaRequest<'a>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        _: &'a mut MetaInfo,
        _: Option<&'a str>,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn obtain_images<'a>(&'a self, _: &'a mut MediaInfo) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

struct Host;

impl CheckHost for Host {}

/// 订阅刷新（工单 #81）按正式装配访问站点：排程存在种子缓存目录，重新装配后沿用；候选写入共享缓存；手动刷新不看时间片。
#[tokio::test]
async fn subscription_refresh_uses_the_shared_cache_and_schedule() {
    let contract = contract();
    let harness = Harness::new("subscribe_refresh_sites", &contract).await;
    let clock = Arc::new(ManualClock::new("2026-12-10T04:00:00Z".parse().unwrap()));
    harness.state.set_subscriptions(SubscriptionRuntime {
        clock: clock.clone(),
        media: Some(Arc::new(NoMedia)),
        ..SubscriptionRuntime::default()
    });
    let scenarios = contract["scenarios"].as_array().unwrap();
    let list = scenarios.iter().find(|s| s["name"] == "list").unwrap();
    harness.prepare(list).await;
    execute(
        &harness.pool,
        "INSERT INTO subscribe (activity_key, name, year, type, media_source, media_id, state) \
         VALUES ('key-1', '电影一', '2026', '电影', 'themoviedb', '101', 'R')"
            .to_owned(),
    )
    .await;
    // 固定排程的种子：随机的种子偶尔把某个站点排在第 0 秒，第一次就到期
    let temp = harness.service.settings().temp_path();
    let schedule = json!({"version": 1, "seed": "fixed-seed"});
    TorrentFileCache::new(temp).save(&schedule).unwrap();
    // 每次重新装配，等于重启
    let refresh = async |scheduled: bool| {
        let service = harness.state.subscribe_refresh(&harness.service).await;
        let request = RefreshRequest {
            scheduled,
            ..RefreshRequest::default()
        };
        service.unwrap().refresh(&request, &Host).await.unwrap();
        std::mem::take(&mut *harness.http.requests.lock().unwrap()).len()
    };
    let activities = || async {
        sqlx::query_as::<_, (String, String)>(
            "SELECT status, details::text FROM subscribeactivity ORDER BY id",
        )
        .fetch_all(&harness.pool)
        .await
        .unwrap()
    };
    assert_eq!(refresh(true).await, 0, "新站点先分散，不同时访问");
    clock.advance(jiff::SignedDuration::from_secs(301));
    let visited = refresh(true).await;
    assert!(visited >= 2, "{visited}");
    let cached = harness
        .request(&json!({"method": "GET", "path": "/torrent/cache", "user": "admin"}))
        .await;
    assert_eq!(cached["json"]["data"]["sites"], 2, "{cached}");

    // 最短间隔内重启不再访问；手动刷新立即访问全部站点
    clock.advance(jiff::SignedDuration::from_mins(10));
    assert_eq!(refresh(true).await, 0);
    // 先完成的站点先匹配，后完成的留到下一次；两轮合计两个站点
    let recorded = activities().await;
    let sites = recorded.iter().map(|(_, details)| {
        let details: Value = serde_json::from_str(details).unwrap();
        details["sites"].as_array().unwrap().len()
    });
    assert_eq!(sites.sum::<usize>(), 2, "{recorded:?}");
    assert!(refresh(false).await >= 2);
    let text = format!("{:?}", activities().await);
    assert!(
        !text.contains("passkey") && !text.contains("http"),
        "{text}"
    );
}
