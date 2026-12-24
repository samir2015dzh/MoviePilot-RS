//! `/api/v1/media/classification/*`、`/media/category` 与 `/media/category/config` 的契约回放
//! （工单 #43）。
//!
//! `contracts/classification/api.json` 由 `scripts/export_classification_contract.py` 在 Python 版上导出：
//! 每个场景先在一次性库里准备系统配置（已有状态包、旧版 `category.yaml`、目录配置与近期历史），再经
//! 启动组合根得到分类运行时（时钟固定为契约的 `now`），然后依次发请求。影响分析重新读取历史媒体时
//! 走按 `来源|编号|类型` 查表的桩（`recognized_media`），记录被调用的参数。
//! 这里在临时库上做相同准备、注入同样的桩，逐项比较状态码、修订号响应头、响应体、桩调用与场景结束时
//! 库里的 `MediaClassificationPolicy`。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use mp_api::classification::Classification;
use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery, ParseConfig};
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_classify::execution::ClassificationExecution;
use mp_classify::model::Policy;
use mp_classify::runtime::{ClassificationRuntime, Clock};
use mp_config::{Environment, PyValue, Settings};
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use serde_json::{Map, Value, json};
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/classification/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mp-api-classification-{label}-{}-{n}",
            std::process::id()
        ));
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

/// 与导出脚本 `StubMediaChain` 相同：按 `来源|编号|类型` 查媒体详情并记录调用。
#[derive(Debug)]
struct StubRecognizer {
    media: Map<String, Value>,
    options: Arc<ParseOptions>,
    calls: Mutex<Vec<(String, String, String)>>,
}

impl MediaRecognizer for StubRecognizer {
    fn parse_options(&self) -> Arc<ParseOptions> {
        Arc::clone(&self.options)
    }

    fn recognize_by_path<'a>(
        &'a self,
        _path: &'a str,
    ) -> BoxFuture<'a, Result<(MetaInfo, Option<MediaInfo>), String>> {
        Box::pin(async { Err("契约场景不按路径识别".to_owned()) })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        _meta: &'a mut MetaInfo,
        _query: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async { Err("契约场景不按元数据识别".to_owned()) })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        _tmdbid: Option<i64>,
        _season: i64,
        _episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { Vec::new() })
    }

    fn recognize_by_id<'a>(
        &'a self,
        media_source: &'a str,
        media_id: &'a str,
        mtype: MediaType,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push((
                media_source.to_owned(),
                media_id.to_owned(),
                mtype.as_str().to_owned(),
            ));
            let key = format!("{media_source}|{media_id}|{}", mtype.as_str());
            Ok(self
                .media
                .get(&key)
                .and_then(Value::as_object)
                .map(|data| MediaInfo::from_dict(data).unwrap()))
        })
    }
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    bytes: Vec<u8>,
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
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

struct Harness {
    db: TestDb,
    _sandbox: TempDir,
    service: Arc<AuthService>,
    stub: Arc<StubRecognizer>,
    admin: String,
    user: String,
}

impl Harness {
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("classification_http").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new("sandbox");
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
        let stub = Arc::new(StubRecognizer {
            media: contract["recognized_media"].as_object().unwrap().clone(),
            options: ParseConfig::default().parse_options(&settings),
            calls: Mutex::new(Vec::new()),
        });
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        let app = mp_api::router(state);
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
        sqlx::query(
            "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
             is_superuser, is_otp, permissions, settings, notification_identity) \
             SELECT 'user', 'local', NULL, hashed_password, true, false, false, CAST('{}' AS json), \
             NULL, 'user' FROM \"user\" WHERE name = 'admin'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let admin = login(&app, "admin").await;
        let user = login(&app, "user").await;
        Self {
            db,
            _sandbox: sandbox,
            service,
            stub,
            admin,
            user,
        }
    }

    /// 与导出脚本 `seed` 相同：清空系统配置与历史，再写入场景数据。
    async fn seed(&self, pool: &sqlx::PgPool, setup: &Value, config_dir: &std::path::Path) {
        for table in ["systemconfig", "downloadhistory", "transferhistory"] {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
                .execute(pool)
                .await
                .unwrap();
        }
        if let Some(raw) = setup.get("raw_state") {
            insert_config(pool, "MediaClassificationPolicy", raw).await;
        }
        for row in setup["download_history"].as_array().into_iter().flatten() {
            sqlx::query(
                "INSERT INTO downloadhistory (id, path, title, type, year, media_source, media_id, date) \
                 VALUES ($1, '/downloads', $2, $3, $4, $5, $6, $7)",
            )
            .bind(i32::try_from(row["id"].as_i64().unwrap()).unwrap())
            .bind(row["title"].as_str())
            .bind(row["type"].as_str())
            .bind(row["year"].as_str())
            .bind(row["media_source"].as_str())
            .bind(row["media_id"].as_str())
            .bind(row["date"].as_str())
            .execute(pool)
            .await
            .unwrap();
        }
        for row in setup["transfer_history"].as_array().into_iter().flatten() {
            sqlx::query(
                "INSERT INTO transferhistory (id, src_storage, title, type, year, media_source, media_id, \
                 date, status) VALUES ($1, 'local', $2, $3, $4, $5, $6, $7, $8)",
            )
            .bind(i32::try_from(row["id"].as_i64().unwrap()).unwrap())
            .bind(row["title"].as_str())
            .bind(row["type"].as_str())
            .bind(row["year"].as_str())
            .bind(row["media_source"].as_str())
            .bind(row["media_id"].as_str())
            .bind(row["date"].as_str())
            .bind(row["status"].as_bool())
            .execute(pool)
            .await
            .unwrap();
        }
        if let Some(text) = setup.get("legacy_yaml").and_then(Value::as_str) {
            std::fs::write(config_dir.join("category.yaml"), text).unwrap();
        }
    }
}

async fn insert_config(pool: &sqlx::PgPool, key: &str, value: &Value) {
    sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
        .bind(key)
        .bind(value.to_string())
        .execute(pool)
        .await
        .unwrap();
}

async fn stored_policy(pool: &sqlx::PgPool) -> Value {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT CAST(value AS text) FROM systemconfig WHERE key = $1")
            .bind("MediaClassificationPolicy")
            .fetch_optional(pool)
            .await
            .unwrap();
    row.and_then(|(text,)| text)
        .map_or(Value::Null, |text| serde_json::from_str(&text).unwrap())
}

fn query_string(query: &Map<String, Value>) -> String {
    let mut out = form_urlencoded::Serializer::new(String::new());
    for (key, value) in query {
        out.append_pair(key, value.as_str().unwrap());
    }
    out.finish()
}

/// 官方版后来增加的两个字段不在契约里（工单 #120）：核对定义，再从字段列表里去掉。
fn without_official_fields(fields: &mut Vec<Value>) {
    let text = json!([
        "equals",
        "not_equals",
        "in",
        "not_in",
        "contains",
        "starts_with",
        "ends_with",
        "exists",
        "not_exists"
    ]);
    let index = fields.iter().position(|field| field["id"] == "media.title");
    let title = fields.remove(index.unwrap());
    assert_eq!(index, Some(2));
    assert_eq!(
        title,
        json!({
            "id": "media.title", "label": "媒体标题", "group": "通用",
            "description": "标准媒体标题，可配合包含、前缀、后缀等条件按标题关键词分类",
            "value_type": "string", "operators": text, "media_types": ["电影", "电视剧"],
            "options": [], "source_options": {}, "allow_custom_values": true,
            "source_support": {"themoviedb": "native", "douban": "native"},
            "selectable": true, "replacement_field": null
        })
    );
    let keywords = fields.pop().unwrap();
    assert_eq!(keywords["id"], "media.keywords");
    assert_eq!(keywords["value_type"], "string_list");
    assert_eq!(keywords["options"], json!([]));
    assert_eq!(
        keywords["source_support"],
        json!({"themoviedb": "unavailable", "douban": "unavailable"})
    );
}

#[tokio::test]
async fn classification_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let now: jiff::Timestamp = contract["now"].as_str().unwrap().parse().unwrap();
    let clock: Clock = Arc::new(move || now);
    let mut problems = Vec::new();
    let mut requests = 0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let setup = &scenario["setup"];
        let config_dir = TempDir::new(name);
        let pool = harness.db.pool().await;
        harness.seed(&pool, setup, &config_dir.0).await;
        let mut runtime =
            ClassificationRuntime::compose(pool.clone(), &config_dir.0, clock.clone())
                .await
                .unwrap();
        if setup["initialize"] == "policy" {
            let policy = Policy::parse(&setup["policy"]).unwrap();
            runtime.publish_policy(&policy, 1).await.unwrap();
            runtime = ClassificationRuntime::compose(pool.clone(), &config_dir.0, clock.clone())
                .await
                .unwrap();
        }
        if let Some(directories) = setup.get("directories") {
            insert_config(&pool, "Directories", directories).await;
        }
        let runtime = Arc::new(runtime);
        let execution = ClassificationExecution::new(runtime.clone(), None);
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&harness.service));
        state.set_recognizer(harness.stub.clone());
        state.set_classification(Arc::new(Classification::new(runtime, execution)));
        let app = mp_api::router(state);
        harness.stub.calls.lock().unwrap().clear();

        for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
            requests += 1;
            let request = &exchange["request"];
            let expected = &exchange["response"];
            let mut uri = format!("/api/v1{}", request["path"].as_str().unwrap());
            if let Some(query) = request.get("query").and_then(Value::as_object) {
                uri = format!("{uri}?{}", query_string(query));
            }
            let token = if request["user"] == "admin" {
                &harness.admin
            } else {
                &harness.user
            };
            let mut builder = Request::builder()
                .method(request["method"].as_str().unwrap())
                .uri(&uri)
                .header("authorization", token);
            let body = if let Some(raw) = request.get("raw").and_then(Value::as_str) {
                builder = builder.header("content-type", "application/json");
                Body::from(raw.to_owned())
            } else if let Some(body) = request.get("body").filter(|b| !b.is_null()) {
                builder = builder.header("content-type", "application/json");
                Body::from(body.to_string())
            } else {
                Body::empty()
            };
            let reply = send(&app, builder.body(body).unwrap()).await;
            let json: Value = serde_json::from_slice(&reply.bytes).unwrap_or(Value::Null);
            let mut actual = Map::new();
            actual.insert("status".into(), json!(reply.status.as_u16()));
            if let Some(header) = reply.headers.get("x-classification-current-revision") {
                actual.insert(
                    "headers".into(),
                    json!({"x-classification-current-revision": header.to_str().unwrap()}),
                );
            }
            actual.insert("json".into(), json);
            let mut actual = Value::Object(actual);
            if let Some(fields) = actual.pointer_mut("/json/data/fields") {
                without_official_fields(fields.as_array_mut().unwrap());
            }
            if &actual != expected {
                problems.push(format!(
                    "{name} #{index} {} {uri}\n  期望 {expected}\n  实际 {actual}",
                    request["method"].as_str().unwrap()
                ));
            }
        }
        let mut calls = harness.stub.calls.lock().unwrap().clone();
        calls.sort();
        let calls: Vec<Value> = calls
            .into_iter()
            .map(|(source, id, mtype)| json!({"media_source": source, "media_id": id, "mtype": mtype}))
            .collect();
        if Value::Array(calls.clone()) != scenario["recognized"] {
            problems.push(format!(
                "{name}：重新识别调用\n  期望 {}\n  实际 {}",
                scenario["recognized"],
                Value::Array(calls)
            ));
        }
        let after = stored_policy(&pool).await;
        if after != scenario["state_after"] {
            problems.push(format!(
                "{name}：场景结束时的策略状态\n  期望 {}\n  实际 {after}",
                scenario["state_after"]
            ));
        }
        pool.close().await;
    }
    assert_eq!(requests, contract["meta"]["requests"].as_u64().unwrap());
    assert!(
        problems.is_empty(),
        "{} 处不一致：\n{}",
        problems.len(),
        problems.join("\n\n")
    );
}
