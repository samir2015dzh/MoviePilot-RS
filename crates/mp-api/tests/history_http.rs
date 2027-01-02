//! `/api/v1/history/*` 与 `/dashboard/transfer`、`/dashboard/statistic` 的契约回放（工单 #45，重新规划 #46）。
//!
//! `contracts/history/api.json` 由 `scripts/export_history_contract.py` 在 Python 版上导出：每个场景在临时目录
//! 下建文件树、在一次性库里写入种子行（系统配置 `Storages`/`Directories` 指向该目录），再按 `x-contract-user`
//! 指定的主体依次发请求；地址在契约中替换为 `<ROOT>`，文件时间与标识替换为 `<masked>`。时钟固定为契约的
//! `now`（Asia/Shanghai）。这里在临时库上建同名用户（权限相同）、做相同准备，逐项比较状态码、
//! `x-total-count`、响应体，场景结束后比较七张表的行原文与文件树。
//!
//! `transfer_replan` 场景（#46）覆盖识别修正后的重新规划：接纳（含人工身份授权）与各类拒绝，以及改写后的
//! 规划输入、归档证据和清除的计划/执行检查点。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_api::{AppState, Health, HistoryRuntime};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_history::{FailedRetryCache, HistoryClock};
use mp_runtime::clock::ManualClock;
use regex::Regex;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const ROOT: &str = "<ROOT>";
const MASK: &str = "<masked>";
const TABLES: [&str; 7] = [
    "transferhistory",
    "downloadhistory",
    "downloadfiles",
    "transferpending",
    "transferexecutionstep",
    "transfersettlementreceipt",
    "transferaiqueue",
];

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/history/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("mp-api-history-{label}-{}-{n}", std::process::id()));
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
    total: Option<String>,
    bytes: Vec<u8>,
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let total = response
        .headers()
        .get("x-total-count")
        .map(|v| v.to_str().unwrap().to_owned());
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Reply {
        status,
        total,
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

// ---------------------------------------------------------------------------
// 种子与快照（与导出脚本 `_reset`、`_snapshot` 相同）
// ---------------------------------------------------------------------------

/// 契约里有的列及其类型，按名称排序。
async fn columns(pool: &PgPool, table: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT column_name::text, data_type::text FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = $1 AND column_name = ANY($2) ORDER BY column_name",
    )
    .bind(table)
    .bind(support::contract_columns(pool, table).await)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn seed_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Bool(flag) => Some(flag.to_string()),
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Array(_) | Value::Object(_) => Some(mp_core::pyjson::dumps_default(value)),
    }
}

async fn execute(pool: &PgPool, sql: String) {
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

async fn reset(pool: &PgPool, seed: &Value, root: &str) {
    for table in TABLES.iter().rev() {
        execute(pool, format!("DELETE FROM {table}")).await;
    }
    for table in TABLES {
        execute(
            pool,
            format!("SELECT setval(pg_get_serial_sequence('{table}', 'id'), 1, false)"),
        )
        .await;
    }
    let seed: Value = serde_json::from_str(&seed.to_string().replace(ROOT, root)).unwrap();
    for table in TABLES {
        let Some(rows) = seed.get(table).and_then(Value::as_array) else {
            continue;
        };
        if rows.is_empty() {
            continue;
        }
        let types: Map<String, Value> = columns(pool, table)
            .await
            .into_iter()
            .map(|(name, kind)| (name, Value::String(kind)))
            .collect();
        for row in rows {
            let row = row.as_object().unwrap();
            let names: Vec<&String> = row.keys().collect();
            let sql = format!(
                "INSERT INTO {table} ({}) VALUES ({})",
                names
                    .iter()
                    .map(|n| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                names
                    .iter()
                    .enumerate()
                    .map(|(i, n)| format!("CAST(${} AS {})", i + 1, types[*n].as_str().unwrap()))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
            for name in &names {
                query = query.bind(seed_text(&row[*name]));
            }
            query.execute(pool).await.unwrap();
        }
        execute(
            pool,
            format!(
                "SELECT setval(pg_get_serial_sequence('{table}', 'id'), (SELECT max(id) FROM {table}))"
            ),
        )
        .await;
    }
}

/// 七张表的行原文：地址换回 `<ROOT>`，JSON 文本中的文件时间与标识换成 `<masked>`。
async fn snapshot(pool: &PgPool, root: &str) -> Map<String, Value> {
    let mask = Regex::new(r#"("(?:modify_time|fileid)": )(-?[0-9][0-9.eE+-]*|"[^"]*")"#).unwrap();
    let mut out = Map::new();
    for table in TABLES {
        let names: Vec<String> = columns(pool, table)
            .await
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let select = names
            .iter()
            .map(|n| format!("\"{n}\"::text"))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {select} FROM {table} ORDER BY id"
        )))
        .fetch_all(pool)
        .await
        .unwrap();
        let rows: Vec<Value> = rows
            .iter()
            .map(|row| {
                let mut object = Map::new();
                for (i, name) in names.iter().enumerate() {
                    let value: Option<String> = row.try_get(i).unwrap();
                    let value = value.map(|text| {
                        let text = text.replace(root, ROOT);
                        mask.replace_all(&text, format!("${{1}}\"{MASK}\""))
                            .into_owned()
                    });
                    object.insert(name.clone(), value.map_or(Value::Null, Value::String));
                }
                Value::Object(object)
            })
            .collect();
        out.insert(table.to_owned(), Value::Array(rows));
    }
    out
}

/// 响应体：地址换回 `<ROOT>`，非空的文件时间与标识换成 `<masked>`。
fn mask_json(value: &Value, root: &str) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let masked = if (k == "modify_time" || k == "fileid") && !v.is_null() {
                        json!(MASK)
                    } else {
                        mask_json(v, root)
                    };
                    (k.clone(), masked)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(|v| mask_json(v, root)).collect()),
        Value::String(text) => Value::String(text.replace(root, ROOT)),
        other => other.clone(),
    }
}

fn tree(root: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                out.push(path.strip_prefix(base).unwrap().display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

fn query_string(query: &Map<String, Value>, root: &str) -> String {
    let mut out = form_urlencoded::Serializer::new(String::new());
    for (key, value) in query {
        out.append_pair(key, &value.as_str().unwrap().replace(ROOT, root));
    }
    out.finish()
}

// ---------------------------------------------------------------------------
// 回放
// ---------------------------------------------------------------------------

struct Harness {
    _db: TestDb,
    _sandbox: TempDir,
    pool: PgPool,
    app: Router,
    tokens: Map<String, Value>,
}

impl Harness {
    async fn new(contract: &Value) -> Self {
        let db = TestDb::create("history_http").await;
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
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        let now: Timestamp = contract["now"].as_str().unwrap().parse().unwrap();
        let tz = TimeZone::get(contract["timezone"].as_str().unwrap()).unwrap();
        state.set_history(HistoryRuntime {
            clock: HistoryClock::new(Arc::new(ManualClock::new(now)), tz),
            retry_cache: Box::leak(Box::new(FailedRetryCache::new())),
        });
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
        // 其余主体按契约主键顺序建立，权限相同。
        let mut principals: Vec<&Value> = contract["principals"]
            .as_object()
            .unwrap()
            .values()
            .collect();
        principals.sort_by_key(|p| p["id"].as_i64().unwrap());
        for principal in principals.iter().filter(|p| p["name"] != "admin") {
            let id: i32 = sqlx::query_scalar(
                "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                 is_superuser, is_otp, permissions, settings, notification_identity) \
                 SELECT $1, 'local', NULL, hashed_password, true, $2, false, CAST($3 AS json), \
                 NULL, $1 FROM \"user\" WHERE name = 'admin' RETURNING id",
            )
            .bind(principal["name"].as_str().unwrap())
            .bind(principal["is_superuser"].as_bool().unwrap())
            .bind(principal["permissions"].to_string())
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(i64::from(id), principal["id"].as_i64().unwrap());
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
        }
    }

    async fn configure(&self, contract: &Value, root: &str) {
        execute(
            &self.pool,
            "DELETE FROM systemconfig WHERE key IN ('Storages', 'Directories')".to_owned(),
        )
        .await;
        for (key, value) in [
            ("Storages", &contract["storages"]),
            ("Directories", &contract["directories"]),
        ] {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
                .bind(key)
                .bind(value.to_string().replace(ROOT, root))
                .execute(&self.pool)
                .await
                .unwrap();
        }
    }

    async fn request(&self, request: &Value, root: &str) -> Value {
        let mut uri = format!("/api/v1{}", request["path"].as_str().unwrap());
        if let Some(query) = request.get("query").and_then(Value::as_object) {
            uri = format!("{uri}?{}", query_string(query, root));
        }
        // 有意差异：查看整理历史要有管理权限。
        let user = match (
            request["path"].as_str().unwrap(),
            request["user"].as_str().unwrap(),
        ) {
            ("/history/transfer", "viewer") => "manager",
            (_, user) => user,
        };
        let mut builder = Request::builder()
            .method(request["method"].as_str().unwrap())
            .uri(uri)
            .header("authorization", self.tokens[user].as_str().unwrap());
        let body = if let Some(raw) = request.get("raw").and_then(Value::as_str) {
            builder = builder.header("content-type", "application/json");
            Body::from(raw.to_owned())
        } else if let Some(body) = request.get("body") {
            builder = builder.header("content-type", "application/json");
            Body::from(body.to_string().replace(ROOT, root))
        } else {
            Body::empty()
        };
        let reply = send(&self.app, builder.body(body).unwrap()).await;
        let mut out = Map::new();
        out.insert("status".into(), json!(reply.status.as_u16()));
        if let Some(total) = reply.total {
            out.insert("x-total-count".into(), json!(total));
        }
        let body: Value = serde_json::from_slice(&reply.bytes)
            .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&reply.bytes)}));
        out.insert("json".into(), mask_json(&body, root));
        Value::Object(out)
    }
}

#[tokio::test]
async fn history_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new(&contract).await;
    let mut failures = Vec::new();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let sandbox = TempDir::new(name);
        let root_path = sandbox.0.join("root");
        std::fs::create_dir_all(&root_path).unwrap();
        let root = root_path.display().to_string();
        let sizes = &scenario["sizes"];
        for relative in scenario["files"].as_array().unwrap() {
            let relative = relative.as_str().unwrap();
            let path = root_path.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let size = sizes
                .get(relative)
                .and_then(Value::as_u64)
                .map_or(4, |n| usize::try_from(n).unwrap());
            std::fs::write(&path, "x".repeat(size)).unwrap();
        }
        harness.configure(&contract, &root).await;
        reset(&harness.pool, &scenario["seed"], &root).await;
        for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
            let request = &exchange["request"];
            let actual = harness.request(request, &root).await;
            if actual != exchange["response"] {
                failures.push(format!(
                    "{name}#{index} {} {} {}\n  期望 {}\n  实际 {actual}",
                    request["method"].as_str().unwrap(),
                    request["path"].as_str().unwrap(),
                    request.get("query").unwrap_or(&Value::Null),
                    exchange["response"]
                ));
            }
        }
        let tables = snapshot(&harness.pool, &root).await;
        for table in TABLES {
            let expected = scenario["tables"][table].as_array().unwrap();
            let actual = tables[table].as_array().unwrap();
            if expected.len() != actual.len() {
                failures.push(format!(
                    "{name} 表 {table} 行数：期望 {}，实际 {}\n  期望 {}\n  实际 {}",
                    expected.len(),
                    actual.len(),
                    Value::Array(expected.clone()),
                    Value::Array(actual.clone())
                ));
                continue;
            }
            for (want, got) in expected.iter().zip(actual) {
                for (column, value) in want.as_object().unwrap() {
                    if got.get(column) != Some(value) {
                        failures.push(format!(
                            "{name} 表 {table} id={} 列 {column}：期望 {value}，实际 {}",
                            want["id"],
                            got.get(column).unwrap_or(&Value::Null)
                        ));
                    }
                }
            }
        }
        let expected_tree: Vec<String> = scenario["tree"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        let actual_tree = tree(&root_path);
        if expected_tree != actual_tree {
            failures.push(format!(
                "{name} 文件树：期望 {expected_tree:?}，实际 {actual_tree:?}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}
