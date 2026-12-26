//! 工单 #76 的 `/mediaserver` 接口契约回放（8 个接口）。
//!
//! `contracts/mediaserver/api.json` 由 `scripts/export_mediaserver_contract.py` 在 Python 版上导出。Emby 换成按录制顺序
//! 应答的本机模拟服务，媒体识别换成查表，本地媒体库是临时目录；逐项比较状态码、集合响应头、响应体与发给 Emby 的请求。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-mediaserver/tests/common/mod.rs"]
mod common;
#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use common::{MockServer, json_equal};
use http_body_util::BodyExt;
use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery};
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_library::MediaServerRuntime;
use mp_library::sign::sign_url;
use mp_mediaserver::emby::ClientDeps;
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const HEADERS: [&str; 4] = ["x-total-count", "x-result-count", "x-page", "x-page-size"];

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/mediaserver/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn list(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let index = NEXT.fetch_add(1, Ordering::Relaxed);
            std::env::temp_dir().join(format!("mp-api-mediaserver-{}-{index}", std::process::id()))
        };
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

fn make_tree(root: &Path, tree: &Value) {
    for name in list(tree) {
        let name = name.as_str().unwrap();
        let path = root.join(name);
        if name.ends_with('/') {
            std::fs::create_dir_all(path).unwrap();
        } else {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
    }
}

/// 按“来源:编号”查表的识别服务。
#[derive(Debug)]
struct Table(Value);

impl MediaRecognizer for Table {
    fn parse_options(&self) -> Arc<ParseOptions> {
        ParseOptions::default_shared()
    }

    fn recognize_by_path<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, Result<(MetaInfo, Option<MediaInfo>), String>> {
        unreachable!("媒体服务器接口不按路径识别")
    }

    fn recognize_by_meta<'a>(
        &'a self,
        _: &'a mut MetaInfo,
        _: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        unreachable!("媒体服务器接口不按标题识别")
    }

    fn tmdb_episodes<'a>(
        &'a self,
        _: Option<i64>,
        _: i64,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        unreachable!("媒体服务器接口不查集信息")
    }

    fn recognize_media<'a>(
        &'a self,
        _: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let found = self
            .0
            .get(format!("{media_source}:{media_id}"))
            .and_then(Value::as_object)
            .map(|media| MediaInfo::from_dict(media).unwrap());
        Box::pin(async move { Ok(found) })
    }
}

async fn send(app: &Router, request: Request<Body>) -> Value {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let headers: Map<String, Value> = HEADERS
        .iter()
        .filter_map(|name| {
            let value = response.headers().get(*name)?;
            Some(((*name).to_owned(), json!(value.to_str().unwrap())))
        })
        .collect();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&bytes)}));
    json!({"status": status, "headers": headers, "json": body})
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
    assert_eq!(reply["status"], 200, "{username}: {reply}");
    format!("Bearer {}", reply["json"]["access_token"].as_str().unwrap())
}

async fn execute(pool: &PgPool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

/// 签名覆盖随机端口：真实签名有效时换成对占位地址的签名（与导出脚本 `resign` 一致），无效时原样留下。
fn resign(value: &mut Value, secret: &str, mock: &MockServer) {
    match value {
        Value::Object(map) => map.values_mut().for_each(|v| resign(v, secret, mock)),
        Value::Array(items) => items.iter_mut().for_each(|v| resign(v, secret, mock)),
        Value::String(text) => {
            if let Some((url, _)) = text.split_once("#mp_sig=")
                && sign_url(url, secret) == *text
            {
                let url = mock.normalize(&json!(url));
                *text = sign_url(url.as_str().unwrap(), secret);
            }
        }
        _ => {}
    }
}

struct Harness {
    _db: TestDb,
    sandbox: TempDir,
    pool: PgPool,
    app: Router,
    tokens: Map<String, Value>,
    runtime: MediaServerRuntime,
}

impl Harness {
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("mediaserver_http").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new();
        make_tree(&sandbox.0, &contract["tree"]);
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
        let fixed = [
            ("FRONTEND_PATH", PyValue::str(format!("{root}/public"))),
            (
                "RESOURCE_SECRET_KEY",
                PyValue::str(contract["secret"].as_str().unwrap()),
            ),
            ("FS_PROXY_ENABLED", PyValue::Bool(false)),
        ];
        let settings = Settings::load_with(
            env,
            fixed.map(|(key, value)| (key.to_owned(), value)).to_vec(),
        )
        .unwrap();
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let runtime = MediaServerRuntime::assemble(
            Value::Null,
            Arc::new(|| Some("admin".to_owned())),
            ClientDeps::default(),
        )
        .await;
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        state.set_mediaserver(runtime.clone());
        state.set_recognizer(Arc::new(Table(contract["media"].clone())));
        let app = mp_api::router(state);
        let mut harness = Self {
            _db: db,
            sandbox,
            pool,
            app,
            tokens: Map::new(),
            runtime,
        };
        harness.sign_in(contract).await;
        harness
    }

    /// 初始化管理员并建好其余主体，逐个登录。
    async fn sign_in(&mut self, contract: &Value) {
        let reply = send(
            &self.app,
            Request::post("/api/v1/login/initialization")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": "test-api-key-0123456789"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(reply["status"], 200, "{reply}");
        for name in contract["principals"].as_object().unwrap().keys() {
            if name != "admin" {
                sqlx::query(
                    "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                     is_superuser, is_otp, permissions, settings, notification_identity) \
                     SELECT $1, 'local', NULL, hashed_password, true, false, false, '{}'::json, \
                     NULL, $1 FROM \"user\" WHERE name = 'admin'",
                )
                .bind(name)
                .execute(&self.pool)
                .await
                .unwrap();
            }
            let token = login(&self.app, name).await;
            self.tokens.insert(name.clone(), json!(token));
        }
    }

    async fn prepare(&self, scenario: &Value, mock: &MockServer) {
        for table in ["mediaserveritem", "systemconfig"] {
            execute(
                &self.pool,
                &format!("TRUNCATE {table} RESTART IDENTITY CASCADE"),
            )
            .await;
        }
        for statement in list(&scenario["seed"]) {
            execute(&self.pool, statement.as_str().unwrap()).await;
        }
        let configs = mock.substitute(&scenario["configs"]);
        let root = self.sandbox.0.display().to_string();
        let directories = scenario["directories"].to_string().replace("<root>", &root);
        for (key, value) in [
            ("MediaServers", configs.to_string()),
            ("Directories", directories),
        ] {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, $2::text::json)")
                .bind(key)
                .bind(value)
                .execute(&self.pool)
                .await
                .unwrap();
        }
        self.runtime.reload(configs).await;
    }

    async fn request(&self, request: &Value) -> Value {
        let mut uri = format!("/api/v1{}", request["path"].as_str().unwrap());
        if let Some(query) = request["query"].as_object().filter(|q| !q.is_empty()) {
            let mut out = form_urlencoded::Serializer::new(String::new());
            for (key, value) in query {
                out.append_pair(key, value.as_str().unwrap());
            }
            uri = format!("{uri}?{}", out.finish());
        }
        let user = request["user"].as_str().unwrap();
        let mut builder = Request::builder()
            .method(request["method"].as_str().unwrap())
            .uri(uri)
            .header("authorization", self.tokens[user].as_str().unwrap());
        let body = match (request.get("raw"), request.get("body")) {
            (Some(raw), _) => Some(raw.as_str().unwrap().to_owned()),
            (_, Some(body)) => Some(body.to_string()),
            _ => None,
        };
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let body = body.map_or_else(Body::empty, Body::from);
        send(&self.app, builder.body(body).unwrap()).await
    }
}

/// `notexists_tv` 场景里请求第 9 季那一次的录制请求。
const NOT_EXISTS_UNKNOWN_SEASON: std::ops::Range<usize> = 11..14;

#[tokio::test(flavor = "multi_thread")]
async fn mediaserver_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let mut failures = Vec::new();
    for scenario in list(&contract["scenarios"]) {
        let name = scenario["name"].as_str().unwrap();
        let mut exchanges = list(&scenario["exchanges"]).to_vec();
        if name == "notexists_tv" {
            // 请求第 9 季的那一次：契约录制时照样查媒体库（按名称查剧，再取条目与分集）；官方版 v3.3.10 起
            // 媒体信息里没有目标季就不再查询。
            exchanges.drain(NOT_EXISTS_UNKNOWN_SEASON);
        }
        let mock = MockServer::start(&exchanges).await;
        harness.prepare(scenario, &mock).await;
        for (index, reply) in list(&scenario["replies"]).iter().enumerate() {
            let mut actual = harness.request(&reply["request"]).await;
            resign(&mut actual, contract["secret"].as_str().unwrap(), &mock);
            let actual = mock.normalize(&actual);
            if !json_equal(&actual, &reply["response"]) {
                failures.push(format!(
                    "{name}#{index} {}\n  期望 {}\n  实际 {actual}",
                    reply["request"], reply["response"]
                ));
            }
        }
        if failures.is_empty() {
            mock.assert_requests(name, &exchanges);
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// 仪表盘的媒体总量是各台媒体服务器之和；`name` 只算那一台，没有这一台时为 0（Python `DashboardQueryService.statistic`）。
#[tokio::test(flavor = "multi_thread")]
async fn dashboard_statistic_sums_media_servers() {
    async fn emby(counts: Value, users: i64) -> String {
        let app = Router::new()
            .route(
                "/emby/Items/Counts",
                axum::routing::get(move || async move { axum::Json(counts) }),
            )
            .route(
                "/emby/Users/Query",
                axum::routing::get(move || async move {
                    axum::Json(json!({"TotalRecordCount": users}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let ask = async |query: Value| {
        let reply = harness
            .request(
                &json!({"method": "GET", "path": "/dashboard/statistic", "query": query, "user": "admin"}),
            )
            .await;
        assert_eq!(reply["status"], 200, "{reply}");
        let data = &reply["json"]["data"];
        ["movie_count", "tv_count", "episode_count", "user_count"].map(|key| data[key].clone())
    };
    assert_eq!(ask(json!({})).await, [0, 0, 0, 0].map(|n| json!(n)));

    let first = emby(
        json!({"MovieCount": 3, "SeriesCount": 2, "EpisodeCount": 40}),
        5,
    )
    .await;
    let second = emby(json!({"MovieCount": 10, "SeriesCount": 1}), 1).await;
    let server = |name: &str, host: &str| json!({"name": name, "type": "emby", "enabled": true, "config": {"host": host, "apikey": "test-key"}});
    harness
        .runtime
        .reload(json!([server("家里", &first), server("别处", &second)]))
        .await;
    assert_eq!(ask(json!({})).await, [13, 3, 40, 6].map(|n| json!(n)));
    assert_eq!(
        ask(json!({"name": "别处"})).await,
        [10, 1, 0, 1].map(|n| json!(n))
    );
    assert_eq!(
        ask(json!({"name": "没有这一台"})).await,
        [0, 0, 0, 0].map(|n| json!(n))
    );
}

/// 没有令牌时全部接口为 401，不访问媒体服务器。
#[tokio::test(flavor = "multi_thread")]
async fn every_endpoint_requires_a_token() {
    let db = TestDb::create("mediaserver_guard").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let env = Environment::new([(
        "CONFIG_DIR".to_owned(),
        "/nonexistent/moviepilot-test".to_owned(),
    )]);
    let values = mp_config::SettingValues::defaults(&env);
    let settings = Settings::from_values(env, values);
    let state = AppState::new(Arc::new(Health::default()), "/api/v1");
    state.set_auth(Arc::new(AuthService::new(
        pool,
        Arc::new(RwLock::new(settings)),
    )));
    let app = mp_api::router(state);
    for (method, path) in [
        ("GET", "episodes?itemid=1"),
        ("GET", "exists"),
        ("POST", "exists_remote"),
        ("POST", "notexists"),
        ("GET", "latest?server=a"),
        ("GET", "playing?server=a"),
        ("GET", "library?server=a"),
        ("GET", "clients"),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/v1/mediaserver/{path}"))
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let reply = send(&app, request).await;
        assert_eq!(
            reply["status"],
            StatusCode::UNAUTHORIZED.as_u16(),
            "{method} {path}: {reply}"
        );
    }
}
