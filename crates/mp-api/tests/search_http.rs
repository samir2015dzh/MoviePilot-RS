//! `/search` 6 个接口的契约回放与取消、停止测试（工单 #74）。
//!
//! `contracts/search_api/api.json` 由 `scripts/export_search_api_contract.py` 在 Python 版上导出。站点请求与媒体识别换成按
//! 场景应答并记录调用的替身，系统配置写入一次性库，搜索缓存落在临时目录；逐步比较状态码、响应头、响应体或事件序列，
//! 以及期间的站点、识别与插件调用。场景包括并发搜索（一方在站点请求处挂起）与客户端断开。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-site-access/tests/support/mod.rs"]
mod fakes;
#[path = "../../mp-search/tests/support/mod.rs"]
mod stage;
#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;
use http_body_util::BodyExt;
use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery};
use mp_api::search::{SearchRuntime, StreamTiming};
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_search::SearchSettings;
use mp_search::ports::{MediaRecognizer as _, SearchSites};
use mp_site_access::SearchReport;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use stage::{Diff, Fixed, Stage};
use support::TestDb;
use tokio::sync::Notify;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const HEADERS: [&str; 8] = [
    "x-total-count",
    "x-result-count",
    "x-page",
    "x-page-size",
    "content-type",
    "cache-control",
    "x-accel-buffering",
    "www-authenticate",
];
/// 场景会写入的系统配置。
const CONFIG_KEYS: [&str; 5] = [
    "UserFilterRuleGroups",
    "CustomFilterRules",
    "SearchFilterRuleGroups",
    "IndexerSites",
    "TorrentsPriority",
];
/// 替身动作的等待上限，只在出错时用到。
const LIMIT: Duration = Duration::from_mins(1);

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/search_api/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "mp-api-search-p{}n{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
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

/// 在搜索替身上增加挂起、出错与每步替换的站点应答。
struct Sites {
    stage: Mutex<Arc<Stage>>,
    /// 挂起一次的站点请求 `站点:页:关键词`
    hold: Mutex<Option<String>>,
    held: Notify,
    release: Notify,
    fail: Mutex<Option<String>>,
}

/// 未完成就被丢弃的站点请求。
struct Cancelled(Option<(Arc<Stage>, Value)>);

impl Drop for Cancelled {
    fn drop(&mut self) {
        if let Some((stage, site)) = self.0.take() {
            stage
                .calls
                .lock()
                .unwrap()
                .push(json!(["cancelled", site["id"]]));
        }
    }
}

impl Sites {
    fn new(scenario: &Value) -> Arc<Self> {
        Arc::new(Self {
            stage: Mutex::new(Stage::new(scenario)),
            hold: Mutex::default(),
            held: Notify::new(),
            release: Notify::new(),
            fail: Mutex::default(),
        })
    }

    fn stage(&self) -> Arc<Stage> {
        Arc::clone(&self.stage.lock().unwrap())
    }

    fn calls(&self) -> Vec<Value> {
        self.stage().calls.lock().unwrap().clone()
    }

    fn cancellations(&self) -> usize {
        let calls = self.calls();
        calls.iter().filter(|call| call[0] == "cancelled").count()
    }

    /// 等到又有一次站点请求被取消；其他站点的请求可能在它之后才登记，所以按次数判断。
    async fn cancelled(&self, before: usize) {
        let started = tokio::time::Instant::now();
        while self.cancellations() == before {
            assert!(started.elapsed() < LIMIT, "站点请求仍未取消");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    fn fails(&self, what: &str) -> bool {
        self.fail.lock().unwrap().as_deref() == Some(what)
    }

    /// 合并本步替换的站点应答，已记录的调用保留。
    fn patch(&self, replies: &Value) {
        let Some(replies) = replies.as_object() else {
            return;
        };
        let old = self.stage();
        let mut scenario = old.scenario.clone();
        for (key, reply) in replies {
            scenario["replies"][key] = reply.clone();
        }
        let stage = Stage::new(&scenario);
        let calls = old.calls.lock().unwrap().clone();
        *stage.calls.lock().unwrap() = calls;
        *self.stage.lock().unwrap() = stage;
    }

    /// 命中挂起条件时记录调用并等待放行。
    async fn pause(
        &self,
        site: &Value,
        keyword: &str,
        mtype: Option<MediaType>,
        page: i64,
    ) -> bool {
        {
            let mut hold = self.hold.lock().unwrap();
            if hold.as_deref() != Some(&format!("{}:{page}:{keyword}", site["id"])) {
                return false;
            }
            *hold = None;
        }
        let stage = self.stage();
        let call = json!([
            "search",
            site["id"],
            keyword,
            mtype.map(MediaType::as_str),
            page
        ]);
        stage.calls.lock().unwrap().push(call);
        let mut cancelled = Cancelled(Some((stage, site.clone())));
        self.held.notify_one();
        self.release.notified().await;
        cancelled.0 = None;
        true
    }
}

impl SearchSites for Sites {
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async move {
            if self.fails("sites") {
                return Err("站点目录不可用".to_owned());
            }
            self.stage().indexers().await
        })
    }

    fn search<'a>(
        &'a self,
        site: &'a Value,
        keyword: &'a str,
        mtype: Option<MediaType>,
        page: i64,
    ) -> BoxFuture<'a, SearchReport> {
        Box::pin(async move {
            let paused = self.pause(site, keyword, mtype, page).await;
            let stage = self.stage();
            let report = SearchSites::search(&*stage, site, keyword, mtype, page).await;
            if paused {
                // 挂起时已记录过这次调用。
                stage.calls.lock().unwrap().pop();
            }
            report
        })
    }

    fn page_size(&self, site: &Value, keyword: &str) -> Option<i64> {
        self.stage().page_size(site, keyword)
    }

    fn cooldown(&self, site: &Value) -> f64 {
        self.stage().cooldown(site)
    }
}

impl std::fmt::Debug for Sites {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sites")
    }
}

impl MediaRecognizer for Sites {
    fn parse_options(&self) -> Arc<ParseOptions> {
        ParseOptions::default_shared()
    }

    fn recognize_by_path<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, Result<(MetaInfo, Option<MediaInfo>), String>> {
        unreachable!("搜索不按路径识别")
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        _: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move { self.stage().recognize_by_meta(meta).await })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        _: Option<i64>,
        _: i64,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        unreachable!("搜索不查集信息")
    }

    fn recognize_media<'a>(
        &'a self,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move {
            let identity = (media_source.to_owned(), media_id.to_owned());
            let found = self.stage().recognize_media(mtype, Some(identity)).await;
            if self.fails("recognize") {
                return Err("识别服务不可用".to_owned());
            }
            found
        })
    }

    fn supplement_media_info<'a>(
        &'a self,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move { self.stage().supplement(media).await })
    }
}

/// 一次性库上的认证服务与登录凭据。
struct Harness {
    _db: TestDb,
    _sandbox: TempDir,
    pool: PgPool,
    service: Arc<AuthService>,
    /// 各用户的认证令牌与资源令牌
    tokens: HashMap<String, (String, String)>,
    cookie: String,
    api_key: String,
    now: i64,
}

async fn text(app: &Router, request: Request<Body>) -> (StatusCode, Vec<String>, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let cookies = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|value| value.to_str().unwrap().to_owned())
        .collect();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, cookies, serde_json::from_slice(&bytes).unwrap())
}

impl Harness {
    async fn new(label: &str, contract: &Value) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new();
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
        let mut harness = Self {
            _db: db,
            _sandbox: sandbox,
            pool,
            cookie: service.cookie_name(),
            service,
            tokens: HashMap::new(),
            api_key: contract["api_token"].as_str().unwrap().to_owned(),
            now: contract["now"].as_i64().unwrap(),
        };
        harness.sign_in(&contract["users"]).await;
        harness
    }

    fn state(&self) -> AppState {
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&self.service));
        state
    }

    /// 建好用户并逐个登录，随后停用标记为停用的用户。
    async fn sign_in(&mut self, users: &Value) {
        let app = mp_api::router(self.state());
        let body = json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": self.api_key});
        let request = Request::post("/api/v1/login/initialization")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        assert_eq!(text(&app, request).await.0, StatusCode::OK);
        for (name, user) in users.as_object().unwrap() {
            if name != "admin" {
                let id: i32 = sqlx::query_scalar(
                    "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                     is_superuser, is_otp, permissions, settings, notification_identity) \
                     SELECT $1, 'local', NULL, hashed_password, true, false, false, '{\"search\": true, \"subscribe\": true}'::json, \
                     NULL, $1 FROM \"user\" WHERE name = 'admin' RETURNING id",
                )
                .bind(name)
                .fetch_one(&self.pool)
                .await
                .unwrap();
                assert_eq!(i64::from(id), user["id"].as_i64().unwrap());
            }
            let request = Request::post("/api/v1/login/access-token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("username={name}&password={PASSWORD}")))
                .unwrap();
            let (status, _, body) = text(&app, request).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let access = body["access_token"].as_str().unwrap().to_owned();
            // 带认证令牌的请求换发资源 Cookie。
            let request = Request::get("/api/v1/search/last/context")
                .header("authorization", format!("Bearer {access}"))
                .body(Body::empty())
                .unwrap();
            let (_, cookies, _) = text(&app, request).await;
            let prefix = format!("{}=", self.cookie);
            let resource = cookies
                .iter()
                .find_map(|cookie| cookie.strip_prefix(&prefix)?.split(';').next())
                .expect("应换发资源令牌")
                .to_owned();
            self.tokens.insert(name.clone(), (access, resource));
        }
        for (name, user) in users.as_object().unwrap() {
            if user["disabled"] == true {
                sqlx::query("UPDATE \"user\" SET is_active = false WHERE name = $1")
                    .bind(name)
                    .execute(&self.pool)
                    .await
                    .unwrap();
            }
        }
    }

    /// 清空缓存并写入场景的系统配置，组合使用替身的应用。
    async fn app(&self, scenario: &Value, sites: &Arc<Sites>) -> (Router, SearchRuntime) {
        let _ = std::fs::remove_dir_all(self.service.settings().temp_path().join("torrents"));
        for key in CONFIG_KEYS {
            sqlx::query("DELETE FROM systemconfig WHERE key = $1")
                .bind(key)
                .execute(&self.pool)
                .await
                .unwrap();
        }
        for (key, value) in scenario["config"].as_object().into_iter().flatten() {
            assert!(CONFIG_KEYS.contains(&key.as_str()), "{key}");
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, $2::text::json)")
                .bind(key)
                .bind(value.to_string())
                .execute(&self.pool)
                .await
                .unwrap();
        }
        let settings = SearchSettings {
            resource_pages: 1,
            max_name_limit: 3,
            multiple_name: scenario["settings"]["multiple"] == true,
            threadpool: 1,
        };
        let number = AtomicU64::new(0);
        let runtime = SearchRuntime {
            sites: Some(Arc::clone(sites) as _),
            plugins: sites.stage(),
            settings: Some(Arc::new(move || settings)),
            sleeper: Arc::new(Sleepless(Arc::clone(sites))),
            clock: Arc::new(Fixed(jiff::Timestamp::from_second(self.now).unwrap())),
            ids: Arc::new(move || format!("{:032x}", number.fetch_add(1, Ordering::SeqCst) + 1)),
            timing: StreamTiming {
                flush: Duration::from_secs(30),
                heartbeat: Duration::from_mins(1),
            },
            ..SearchRuntime::default()
        };
        let state = self.state();
        state.set_recognizer(Arc::clone(sites) as _);
        state.set_search(runtime.clone());
        (mp_api::router(state), runtime)
    }

    fn request(&self, step: &Value, source: Option<&String>) -> Request<Body> {
        let mut query = form_urlencoded::Serializer::new(String::new());
        for item in list(&step["query"]) {
            query.append_pair(item[0].as_str().unwrap(), item[1].as_str().unwrap());
        }
        if let Some(source) = source {
            query.append_pair("source", source);
        }
        let uri = format!(
            "/api/v1{}?{}",
            step["path"].as_str().unwrap(),
            query.finish()
        );
        let mut request = Request::get(uri);
        let Some(user) = step["user"].as_str() else {
            return request.body(Body::empty()).unwrap();
        };
        let (access, resource) = &self.tokens[user];
        let (bearer, cookie) = match step["credential"].as_str() {
            None => (Some(access.as_str()), Some(resource.as_str())),
            Some("swapped") => (Some(resource.as_str()), Some(access.as_str())),
            Some("bearer") => (Some(access.as_str()), None),
            Some("cookie") => (None, Some(resource.as_str())),
            Some("garbage") => (Some("abc"), Some("abc")),
            Some("apikey") => {
                request = request.header("x-api-key", &self.api_key);
                (None, None)
            }
            Some(other) => panic!("未知凭据 {other}"),
        };
        if let Some(bearer) = bearer {
            request = request.header("authorization", format!("Bearer {bearer}"));
        }
        if let Some(cookie) = cookie {
            request = request.header("cookie", format!("{}={cookie}", self.cookie));
        }
        request.body(Body::empty()).unwrap()
    }
}

/// 记录换词等待但不等待。
struct Sleepless(Arc<Sites>);

impl mp_torrent::helper::Sleeper for Sleepless {
    fn sleep(&self, seconds: u64) -> BoxFuture<'_, ()> {
        Box::pin(async move { self.0.stage().sleep(seconds).await })
    }
}

/// 拆出响应的状态、关注的响应头与正文；事件流解析为事件列表。
async fn read(response: Response) -> Value {
    let status = response.status().as_u16();
    let headers: Map<String, Value> = HEADERS
        .iter()
        .filter_map(|name| {
            let value = response.headers().get(*name)?;
            Some(((*name).to_owned(), json!(value.to_str().unwrap())))
        })
        .collect();
    let stream = headers["content-type"]
        .as_str()
        .is_some_and(|kind| kind.starts_with("text/event-stream"));
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let mut out = json!({"status": status, "headers": headers});
    if stream {
        out["events"] = events(std::str::from_utf8(&bytes).unwrap()).into();
    } else {
        out["json"] = serde_json::from_slice(&bytes).unwrap();
    }
    out
}

fn events(text: &str) -> Vec<Value> {
    let mut frames: Vec<&str> = text.split("\n\n").collect();
    assert_eq!(frames.pop(), Some(""), "事件流应以空行结束");
    frames
        .into_iter()
        .map(|frame| serde_json::from_str(frame.strip_prefix("data: ").unwrap()).unwrap())
        .collect()
}

/// 有意与 Python 不同（见 `torrent_secrets`）：站点 Cookie 置空，下载地址换成加密串。
#[derive(Default)]
struct Secrets {
    cookies: usize,
    /// 加密串与（站点、原始地址）的对应关系
    sealed: HashMap<String, (Value, String)>,
    plain: HashMap<(String, String), String>,
}

impl Secrets {
    /// 核对加密的下载地址并从两边移除，期望值里的 Cookie 置空；其余字段仍逐一比较。
    fn settle(&mut self, expected: &mut Value, actual: &mut Value) {
        match (expected, actual) {
            (Value::Object(expected), Value::Object(actual)) => {
                if let Some(cookie) = expected.get_mut("site_cookie")
                    && !cookie.is_null()
                {
                    *cookie = Value::Null;
                    self.cookies += 1;
                }
                if let Some(Value::String(plain)) = expected.get("enclosure")
                    && !plain.is_empty()
                {
                    let sealed = actual["enclosure"]
                        .as_str()
                        .expect("缺少下载地址")
                        .to_owned();
                    assert!(sealed.starts_with("mp-sealed:"), "没有加密：{sealed}");
                    let source = (expected["site"].clone(), plain.clone());
                    let key = (source.0.to_string(), plain.clone());
                    assert_eq!(*self.plain.entry(key).or_insert(sealed.clone()), sealed);
                    assert_eq!(*self.sealed.entry(sealed).or_insert(source.clone()), source);
                    expected.remove("enclosure");
                    actual.remove("enclosure");
                }
                for (name, value) in expected.iter_mut() {
                    if let Some(actual) = actual.get_mut(name) {
                        self.settle(value, actual);
                    }
                }
            }
            (Value::Array(expected), Value::Array(actual)) => {
                for (expected, actual) in expected.iter_mut().zip(actual) {
                    self.settle(expected, actual);
                }
            }
            _ => {}
        }
    }
}

/// 一个场景的回放。
struct Replay<'a> {
    harness: &'a Harness,
    app: Router,
    sites: Arc<Sites>,
    sources: HashMap<String, String>,
    diff: &'a mut Diff,
    secrets: &'a mut Secrets,
}

impl Replay<'_> {
    fn step<'b>(&'b mut self, label: String, step: &'b Value) -> BoxFuture<'b, ()> {
        Box::pin(async move {
            let source = step["source_from"].as_str().map(|key| &self.sources[key]);
            let request = self.harness.request(step, source);
            *self.sites.fail.lock().unwrap() = step["fail"].as_str().map(str::to_owned);
            self.sites.patch(&step["replies"]);
            let start = self.sites.calls().len();
            let mut response = if step["disconnect"] == true {
                self.disconnect(step, request).await
            } else if step["hold"].is_string() {
                self.hold(step);
                let running = tokio::spawn(self.app.clone().oneshot(request));
                // 流式搜索由读取响应体推动，整个响应放在独立任务里读完。
                let running =
                    tokio::spawn(async move { read(running.await.unwrap().unwrap()).await });
                self.held().await;
                for (at, inner) in list(&step["during"]).iter().enumerate() {
                    self.step(format!("{label} 期间#{at}"), inner).await;
                }
                self.sites.release.notify_one();
                tokio::time::timeout(LIMIT, running).await.unwrap().unwrap()
            } else {
                read(self.app.clone().oneshot(request).await.unwrap()).await
            };
            for item in list(&response["events"])
                .iter()
                .flat_map(|event| list(&event["sources"]))
            {
                let name = item["site_name"].as_str().unwrap_or("plugin").to_owned();
                let source = item["source"].as_str().unwrap().to_owned();
                self.sources.insert(name, source);
            }
            let what = format!("{label} {} {}", step["path"], step["query"]);
            let mut expected = step["response"].clone();
            let kind = list(&step["query"]).iter().find(|q| q[0] == "mtype");
            if expected["status"] == 500 && kind.is_some_and(|q| q[1] != "电影" && q[1] != "电视剧")
            {
                // 有意差异：无效的媒体类型说明原因，不再报内部错误。
                expected["status"] = json!(400);
                expected["json"]["message"] = json!("不支持的媒体类型");
            }
            self.secrets.settle(&mut expected, &mut response);
            self.diff.eq(&what, &expected, &response);
            let calls = self.sites.calls()[start..].to_vec();
            self.diff
                .eq(&format!("{what} 调用"), &step["calls"], &calls.into());
        })
    }

    fn hold(&self, step: &Value) {
        *self.sites.hold.lock().unwrap() = step["hold"].as_str().map(str::to_owned);
    }

    async fn held(&self) {
        tokio::time::timeout(LIMIT, self.sites.held.notified())
            .await
            .expect("站点请求没有到达");
    }

    /// 读到站点请求挂起后丢弃响应体，等待请求被取消。
    async fn disconnect(&self, step: &Value, request: Request<Body>) -> Value {
        self.hold(step);
        let response = self.app.clone().oneshot(request).await.unwrap();
        let (parts, mut body) = response.into_parts();
        let mut received = String::new();
        loop {
            tokio::select! {
                frame = body.frame() => {
                    let bytes = frame.expect("搜索不应结束").unwrap().into_data().unwrap();
                    received.push_str(std::str::from_utf8(&bytes).unwrap());
                }
                () = self.held() => break,
            }
        }
        let before = self.sites.cancellations();
        drop(body);
        self.sites.cancelled(before).await;
        let mut out = read(Response::from_parts(parts, Body::empty())).await;
        out["events"] = events(&received).into();
        out
    }
}

// 单线程运行时使各站任务按登记顺序排队，与契约导出时的并发数 1 一致。
#[tokio::test]
async fn search_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new("search_http", &contract).await;
    let mut diff = Diff::default();
    let mut requests = 0;
    let mut secrets = Secrets::default();
    for scenario in list(&contract["scenarios"]) {
        let sites = Sites::new(scenario);
        let (app, _) = harness.app(scenario, &sites).await;
        let mut replay = Replay {
            harness: &harness,
            app,
            sites,
            sources: HashMap::new(),
            diff: &mut diff,
            secrets: &mut secrets,
        };
        for (at, step) in list(&scenario["steps"]).iter().enumerate() {
            requests += 1 + list(&step["during"]).len();
            replay
                .step(format!("{}#{at}", scenario["name"].as_str().unwrap()), step)
                .await;
        }
    }
    assert_eq!(json!(requests), contract["meta"]["items"]["requests"]);
    diff.finish(requests * 2);
    assert!(secrets.cookies > 0, "契约里应有带 Cookie 的资源");
    assert!(secrets.sealed.len() > 1, "契约里应有带下载地址的资源");
}

fn hold_scenario() -> Value {
    let reply = |title: &str| json!({"items": [{"site": 1, "site_name": "站点1", "title": title, "enclosure": title}], "attempted": true, "outcome": "success", "raw_count": 1});
    json!({
        "sites": [{"id": 1, "name": "站点1"}, {"id": 2, "name": "站点2"}],
        "replies": {"1:0": reply("Star.Voyager.2024.1080p"), "2:0": reply("Star.Voyager.2024.2160p")},
    })
}

fn stream_step(manual: bool) -> Value {
    json!({
        "path": "/search/title/stream", "user": "admin", "hold": "2:0:词",
        "query": [["keyword", "词"], ["manual_paging", manual.to_string()]],
    })
}

/// 手动分页同样在断开时取消在途请求，不写缓存；之后的搜索不受影响。
#[tokio::test(flavor = "multi_thread")]
async fn disconnecting_a_manual_page_cancels_its_requests() {
    let contract = contract();
    let harness = Harness::new("search_drop", &contract).await;
    let scenario = hold_scenario();
    let sites = Sites::new(&scenario);
    let (app, _) = harness.app(&scenario, &sites).await;
    let mut diff = Diff::default();
    let replay = Replay {
        harness: &harness,
        app: app.clone(),
        sites: Arc::clone(&sites),
        sources: HashMap::new(),
        diff: &mut diff,
        secrets: &mut Secrets::default(),
    };
    let step = stream_step(true);
    let answer = replay.disconnect(&step, harness.request(&step, None)).await;
    assert_eq!(answer["status"], 200);
    let context = json!({"path": "/search/last/context", "user": "admin", "query": []});
    let answer = read(
        app.clone()
            .oneshot(harness.request(&context, None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(answer["json"]["data"]["results"], json!([]));
    let answer = read(app.oneshot(harness.request(&step, None)).await.unwrap()).await;
    let done = answer["events"].as_array().unwrap().last().unwrap();
    assert_eq!(
        (&done["type"], &done["total_items"]),
        (&json!("done"), &json!(2))
    );
}

/// 服务停止时取消在途的站点请求，事件流以已有结果收尾（与 Python 相同），不等站点返回。
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_ends_running_streams() {
    let contract = contract();
    let harness = Harness::new("search_stop", &contract).await;
    let scenario = hold_scenario();
    for manual in [false, true] {
        let sites = Sites::new(&scenario);
        let (app, runtime) = harness.app(&scenario, &sites).await;
        let step = stream_step(manual);
        *sites.hold.lock().unwrap() = step["hold"].as_str().map(str::to_owned);
        let request = harness.request(&step, None);
        let running = tokio::spawn(async move { read(app.oneshot(request).await.unwrap()).await });
        tokio::time::timeout(LIMIT, sites.held.notified())
            .await
            .unwrap();
        runtime.stop.stop();
        let reply = tokio::time::timeout(LIMIT, running).await.unwrap().unwrap();
        let last = reply["events"].as_array().unwrap().last().unwrap();
        assert_eq!(last["type"], "done", "{reply}");
        sites.cancelled(0).await;
    }
}

/// 没有注入替身时，搜索经真实的站点访问、通用爬虫与系统时钟完成；只有 HTTP 与资源包是合成的。
#[tokio::test]
async fn default_runtime_searches_through_the_site_service() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/site_access/flows.json");
    let flows: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let flow = list(&flows["scenarios"])
        .iter()
        .find(|flow| flow["name"] == "browse")
        .unwrap();
    let titles: Vec<&Value> = list(&flow["results"][0]["torrents"])
        .iter()
        .map(|torrent| &torrent["title"])
        .collect();
    assert!(!titles.is_empty());

    let harness = Harness::new("search_default", &contract()).await;
    let state = harness.state();
    let http = Arc::new(fakes::FakeHttp::default());
    let sites = Arc::new(fakes::FakeSites::default());
    sites.list.lock().unwrap().push(flow["site"].clone());
    state.set_site_access(Arc::new(fakes::access(
        harness.pool.clone(),
        Arc::clone(&http),
        sites,
        Arc::default(),
        fakes::settings(&flows),
    )));
    let app = mp_api::router(state);
    for path in ["/search/title", "/search/title/stream"] {
        *http.replies.lock().unwrap() = list(&flow["replies"])[..1].to_vec();
        let step = json!({"path": path, "user": "admin", "query": []});
        let request = harness.request(&step, None);
        let reply = read(app.clone().oneshot(request).await.unwrap()).await;
        let found = match reply["events"].as_array() {
            Some(events) => &events.last().unwrap()["items"],
            None => &reply["json"]["data"],
        };
        let found: Vec<&Value> = list(found)
            .iter()
            .map(|context| &context["torrent_info"]["title"])
            .collect();
        assert_eq!(found, titles, "{reply}");
    }
}
