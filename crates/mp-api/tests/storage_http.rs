//! `/api/v1/storage` 存储实例与文件管理接口的契约回放（工单 #41）。
//!
//! `contracts/storage/api.json` 由 `scripts/export_storage_contract.py` 在 Python 版上导出：每个场景
//! 在临时目录建出同一棵树、写入 `Storages`/`Directories` 系统配置，以超级用户、管理用户与普通用户
//! 依次发请求，记录状态码、关键响应头、响应体、执行后的 `Storages` 与目录树。这里在临时库上按同样
//! 的数据回放并逐项比对（文件项里随环境变化的目录时间、`ctime` 与 inode 已在两侧换成占位符）。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

#[path = "../../mp-storage/tests/common/fs_tree.rs"]
mod fs_tree;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use serde_json::{Map, Value, json};
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const ROOT: &str = "<root>";

/// 导出脚本记录的响应头（非 JSON 响应另加 `content-length`）。
const RECORDED_HEADERS: &[&str] = &[
    "content-type",
    "x-total-count",
    "x-result-count",
    "x-page",
    "x-page-size",
    "content-disposition",
    "accept-ranges",
    "etag",
    "last-modified",
];

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/storage/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("mp-api-storage-{label}-{}-{n}", std::process::id()));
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

struct Harness {
    db: TestDb,
    _sandbox: TempDir,
    app: Router,
    tokens: BTreeMap<&'static str, String>,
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

impl Harness {
    async fn new() -> Self {
        let db = TestDb::create("storage_http").await;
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
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        // 未注入存储时 `AppState` 按配置建立直接访问磁盘的本地存储（导出时同样关闭了隔离进程）。
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(service);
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
        for (name, permissions) in [("manager", r#"{"manage": true}"#), ("user", "{}")] {
            sqlx::query(
                "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                 is_superuser, is_otp, permissions, settings, notification_identity) \
                 SELECT $1, 'local', NULL, hashed_password, true, false, false, (CAST($2 AS jsonb) || '{\"search\": true, \"subscribe\": true}')::json, \
                 NULL, $1 FROM \"user\" WHERE name = 'admin'",
            )
            .bind(name)
            .bind(permissions)
            .execute(&pool)
            .await
            .unwrap();
        }
        let mut tokens = BTreeMap::new();
        for name in ["admin", "manager", "user"] {
            tokens.insert(name, login(&app, name).await);
        }
        Self {
            db,
            _sandbox: sandbox,
            app,
            tokens,
        }
    }

    /// 写入场景的系统配置（`None` 表示没有这条记录）。
    async fn seed(&self, key: &str, value: Option<&Value>) {
        let pool = self.db.pool().await;
        sqlx::query("DELETE FROM systemconfig WHERE key = $1")
            .bind(key)
            .execute(&pool)
            .await
            .unwrap();
        if let Some(value) = value {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
                .bind(key)
                .bind(value.to_string())
                .execute(&pool)
                .await
                .unwrap();
        }
        pool.close().await;
    }

    async fn stored(&self, key: &str) -> Value {
        let pool = self.db.pool().await;
        let row: Option<(String,)> =
            sqlx::query_as("SELECT CAST(value AS text) FROM systemconfig WHERE key = $1")
                .bind(key)
                .fetch_optional(&pool)
                .await
                .unwrap();
        pool.close().await;
        row.map_or(Value::Null, |(text,)| serde_json::from_str(&text).unwrap())
    }
}

/// 把 JSON 里的 `<root>` 换成真实根目录。
fn with_root(value: &Value, root: &Path) -> Value {
    serde_json::from_str(&value.to_string().replace(ROOT, &root.display().to_string())).unwrap()
}

fn query_string(query: &Map<String, Value>) -> String {
    let mut out = form_urlencoded::Serializer::new(String::new());
    for (key, value) in query {
        let text = match value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        out.append_pair(key, &text);
    }
    out.finish()
}

/// 与导出脚本 `_normalize_json` 相同的规范化。
fn normalize(value: &Value, root: &str) -> Value {
    match value {
        Value::Object(map) => {
            let mut out: Map<String, Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), normalize(v, root)))
                .collect();
            if out.contains_key("path") && out.contains_key("type") && out.contains_key("storage") {
                if out["type"] == "dir" && out.get("modify_time").is_some_and(|v| !v.is_null()) {
                    out.insert("modify_time".into(), json!("<mtime>"));
                }
                for (key, placeholder) in [("change_time_ns", "<ctime>"), ("fileid", "<fileid>")] {
                    if out.get(key).is_some_and(|v| !v.is_null()) {
                        out.insert(key.into(), json!(placeholder));
                    }
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(|v| normalize(v, root)).collect()),
        Value::String(text) => Value::String(text.replace(root, ROOT)),
        other => other.clone(),
    }
}

fn encode_reply(reply: &Reply, root: &str) -> Value {
    let mut headers = Map::new();
    for name in RECORDED_HEADERS {
        if let Some(value) = reply.headers.get(*name) {
            headers.insert(
                (*name).to_owned(),
                json!(value.to_str().unwrap().to_owned()),
            );
        }
    }
    let content_type = reply
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let is_json = content_type.starts_with("application/json");
    if !is_json && let Some(length) = reply.headers.get("content-length") {
        headers.insert(
            "content-length".into(),
            json!(length.to_str().unwrap().to_owned()),
        );
    }
    let mut out = Map::new();
    out.insert("status".into(), json!(reply.status.as_u16()));
    out.insert("headers".into(), Value::Object(headers));
    if is_json {
        let body: Value = serde_json::from_slice(&reply.bytes).unwrap_or(Value::Null);
        out.insert("json".into(), normalize(&body, root));
    } else {
        match String::from_utf8(reply.bytes.clone()) {
            Ok(text) => out.insert("text".into(), json!(text)),
            Err(err) => out.insert("hex".into(), json!(fs_tree::hex(err.as_bytes()))),
        };
    }
    Value::Object(out)
}

#[tokio::test]
async fn storage_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new().await;
    let mut problems = Vec::new();
    let mut requests = 0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let temp = TempDir::new(name);
        let root = temp.0.join("root");
        std::fs::create_dir(&root).unwrap();
        fs_tree::build_tree(&root, &contract["tree"]);
        let root_text = root.display().to_string();
        let config = &scenario["config"];
        harness.seed("Storages", config.get("storages")).await;
        let directories = config.get("directories").map(|d| with_root(d, &root));
        harness.seed("Directories", directories.as_ref()).await;

        let exchanges = scenario["requests"]
            .as_array()
            .unwrap()
            .iter()
            .zip(scenario["responses"].as_array().unwrap());
        for (index, (request, expected)) in exchanges.enumerate() {
            requests += 1;
            let mut uri = format!("/api/v1{}", request["path"].as_str().unwrap());
            if let Some(query) = request.get("query").and_then(Value::as_object) {
                uri = format!("{uri}?{}", query_string(query));
            }
            // 有意差异：浏览存储目录要有管理权限。
            let path = request["path"].as_str().unwrap();
            let user = match request["user"].as_str().unwrap() {
                "user" if path.ends_with("/storage/agent/list") => "manager",
                user => user,
            };
            let mut builder = Request::builder()
                .method(request["method"].as_str().unwrap())
                .uri(&uri)
                .header("authorization", &harness.tokens[user]);
            let body = if let Some(raw) = request.get("raw").and_then(Value::as_str) {
                builder = builder.header("content-type", "application/json");
                Body::from(raw.to_owned())
            } else if let Some(body) = request.get("body") {
                builder = builder.header("content-type", "application/json");
                Body::from(body.to_string().replace(ROOT, &root_text).into_bytes())
            } else {
                Body::empty()
            };
            let reply = send(&harness.app, builder.body(body).unwrap()).await;
            let actual = encode_reply(&reply, &root_text);
            if &actual != expected {
                problems.push(format!(
                    "{name} #{index} {} {uri}（{user}）\n  期望 {expected}\n  实际 {actual}",
                    request["method"].as_str().unwrap()
                ));
            }
        }

        let storages = harness.stored("Storages").await;
        if storages != scenario["storages_after"] {
            problems.push(format!(
                "{name}：执行后的 Storages\n  期望 {}\n  实际 {storages}",
                scenario["storages_after"]
            ));
        }
        let after = fs_tree::tree_state(&root);
        if after != scenario["after"] {
            problems.push(format!(
                "{name}：执行后的目录树\n  期望 {}\n  实际 {after}",
                scenario["after"]
            ));
        }
    }
    assert_eq!(requests, contract["meta"]["requests"].as_u64().unwrap());
    assert!(
        problems.is_empty(),
        "{} 处不一致：\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// 关键字默认不区分大小写；`case_sensitive` 只在明确要求时区分，非法取值按参数错误拒绝。
#[tokio::test]
async fn keyword_case_sensitivity_is_optional() {
    let harness = Harness::new().await;
    let temp = TempDir::new("case");
    for name in ["Alpha.mkv", "alpha.srt"] {
        std::fs::write(temp.0.join(name), "x").unwrap();
    }
    let body = json!({"storage": "local", "type": "dir", "path": temp.0});
    let list = async |query: &str| {
        let request = Request::post(format!("/api/v1/storage/list?keyword={query}"))
            .header("authorization", &harness.tokens["admin"])
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let reply = send(&harness.app, request).await;
        let data: Value = serde_json::from_slice(&reply.bytes).unwrap();
        let mut names: Vec<String> = data["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["name"].as_str().map(str::to_owned))
            .collect();
        names.sort();
        (reply.status, names)
    };
    let both = ["Alpha.mkv", "alpha.srt"];
    assert_eq!(list("ALPHA*").await.1, both);
    assert_eq!(list("ALPHA*&case_sensitive=false").await.1, both);
    assert_eq!(list("Alpha*&case_sensitive=true").await.1, ["Alpha.mkv"]);
    assert!(list("ALPHA*&case_sensitive=true").await.1.is_empty());
    assert_eq!(
        list("a*&case_sensitive=x").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}
