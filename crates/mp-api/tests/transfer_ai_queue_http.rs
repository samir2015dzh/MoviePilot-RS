//! `/api/v1/transfer/ai-queue*` 的契约回放（工单 #48）。
//!
//! `contracts/transfer_followup/api.json` 由 `scripts/export_transfer_followup_contract.py` 在 Python 版上导出：
//! 每个场景在一次性库里写入失败整理历史，经服务入队种子条目，再以 `admin`（超管）、`manager`（管理权限）
//! 与 `plain`（无权限）依次发请求。这里在临时库上建同名用户，按场景注入同样确定性的 AI 队列服务（固定
//! 时钟、顺序令牌、执行端口替身），逐项比较状态码、响应体原文与对执行端口的调用，场景结束后比较认领
//! 令牌序列与 `transferaiqueue`、`outboxmessage` 两张表。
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
use jiff::tz::TimeZone;
use mp_api::{AppState, Health, HistoryRuntime};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_history::recovery::ReplanRequest;
use mp_history::{FailedRetryCache, HistoryClock};
use mp_runtime::clock::{Clock, ManualClock};
use mp_runtime::event::BoxFuture;
use mp_transfer::error::{TransferError, TransferResult};
use mp_transfer_followup::aiqueue::{AiQueueSettings, TransferAiQueueService};
use mp_transfer_followup::execution::{ExecutionSnapshot, ReplanOutcome, TransferExecutionPort};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool, Row};
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/transfer_followup/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn text(value: &Value) -> String {
    serde_json::to_string(value).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("mp-api-aiqueue-{label}-{}-{n}", std::process::id()));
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

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, bytes)
}

async fn login(app: &Router, username: &str) -> String {
    let (status, bytes) = send(
        app,
        Request::post("/api/v1/login/access-token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "username={username}&password={PASSWORD}"
            )))
            .unwrap(),
    )
    .await;
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(status, StatusCode::OK, "{username}: {body}");
    format!("Bearer {}", body["access_token"].as_str().unwrap())
}

// ---------------------------------------------------------------------------
// 执行端口替身
// ---------------------------------------------------------------------------

/// 快照按任务返回，授权与重新规划依次取预设结果，全部调用按 Python 参数记录。
#[derive(Default)]
struct StubPort {
    snapshots: Map<String, Value>,
    grants: Mutex<Vec<bool>>,
    replans: Mutex<Vec<Value>>,
    calls: Mutex<Vec<Value>>,
}

impl StubPort {
    fn from_scenario(scenario: &Value) -> Self {
        let list = |key: &str| {
            scenario
                .get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        Self {
            snapshots: scenario
                .get("snapshots")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            grants: Mutex::new(list("grant").iter().map(|v| v.as_bool().unwrap()).collect()),
            replans: Mutex::new(list("replan")),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn take_calls(&self) -> Vec<Value> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl TransferExecutionPort for StubPort {
    fn get_snapshot<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFuture<'a, TransferResult<Option<ExecutionSnapshot>>> {
        self.calls
            .lock()
            .unwrap()
            .push(json!({"get_snapshot": {"task_id": task_id}}));
        let snapshot = self.snapshots.get(task_id).map(|s| {
            stub_snapshot(
                task_id,
                s["state"].as_str().unwrap(),
                s["terminal_history_id"]
                    .as_i64()
                    .map(|id| i32::try_from(id).unwrap()),
                0,
                Vec::new(),
            )
        });
        Box::pin(async move { Ok(snapshot) })
    }

    fn grant_manual_identity_authorization<'a>(
        &'a self,
        history_id: i32,
        task_id: &'a str,
        settlement_revision: i32,
    ) -> BoxFuture<'a, TransferResult<bool>> {
        self.calls.lock().unwrap().push(json!({"grant": {
            "history_id": history_id, "task_id": task_id, "settlement_revision": settlement_revision,
        }}));
        let granted = self.grants.lock().unwrap().remove(0);
        Box::pin(async move { Ok(granted) })
    }

    fn request_replan<'a>(
        &'a self,
        request: &'a ReplanRequest,
        _raw_max_failed_retries: i64,
    ) -> BoxFuture<'a, TransferResult<ReplanOutcome>> {
        self.calls.lock().unwrap().push(json!({"replan": {
            "history_id": request.history_id,
            "task_id": request.task_id,
            "settlement_revision": request.settlement_revision,
            "media_source": request.media_source,
            "media_id": request.media_id,
            "media_type": request.media_type,
            "season": request.season,
            "episode": request.episode,
            "requested_by": request.requested_by,
        }}));
        let outcome = self.replans.lock().unwrap().remove(0);
        let message = outcome["message"].as_str().unwrap().to_owned();
        let result = match outcome.get("raise").and_then(Value::as_str) {
            Some("ValueError") => Err(TransferError::Invalid(message)),
            Some(_) => Err(TransferError::ExecutionConflict(message)),
            None => Ok(ReplanOutcome {
                accepted: outcome["accepted"].as_bool().unwrap(),
                message,
            }),
        };
        Box::pin(async move { result })
    }
}

// ---------------------------------------------------------------------------
// 回放
// ---------------------------------------------------------------------------

/// 共享的库、认证服务与各主体的令牌。
struct Harness {
    _db: TestDb,
    _sandbox: TempDir,
    pool: PgPool,
    auth: Arc<AuthService>,
    tokens: Map<String, Value>,
}

/// 一个场景的路由与替身。
struct Scenario {
    app: Router,
    port: Arc<StubPort>,
    issued: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    async fn new() -> Self {
        let db = TestDb::create("aiqueue_http").await;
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
        let auth = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&auth));
        let app = mp_api::router(state);
        let (status, _) = send(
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
        assert_eq!(status, StatusCode::OK);
        for (name, permissions) in [("manager", json!({"manage": true})), ("plain", json!({}))] {
            sqlx::query(
                "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                 is_superuser, is_otp, permissions, settings, notification_identity) \
                 SELECT $1, 'local', NULL, hashed_password, true, false, false, CAST($2 AS json), \
                 NULL, $1 FROM \"user\" WHERE name = 'admin'",
            )
            .bind(name)
            .bind(permissions.to_string())
            .execute(&pool)
            .await
            .unwrap();
        }
        let mut tokens = Map::new();
        for name in ["admin", "manager", "plain"] {
            tokens.insert(name.to_owned(), json!(login(&app, name).await));
        }
        Self {
            _db: db,
            _sandbox: sandbox,
            pool,
            auth,
            tokens,
        }
    }

    async fn reset(&self, histories: &[Value]) {
        sqlx::query("TRUNCATE transferaiqueue, outboxmessage, transferhistory RESTART IDENTITY")
            .execute(&self.pool)
            .await
            .unwrap();
        for row in histories {
            let columns = row
                .as_object()
                .unwrap()
                .keys()
                .map(|k| format!("\"{k}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "INSERT INTO transferhistory ({columns}) SELECT {columns} \
                 FROM json_populate_record(NULL::transferhistory, $1::json)"
            );
            sqlx::query(AssertSqlSafe(sql))
                .bind(row.to_string())
                .execute(&self.pool)
                .await
                .unwrap();
        }
    }

    /// 按场景装配确定性服务并入队种子条目。
    async fn scenario(&self, scenario: &Value, t0: &str) -> Scenario {
        self.reset(scenario["histories"].as_array().unwrap()).await;
        let settings = &scenario["settings"];
        let config = AiQueueSettings {
            max_failed_retries: settings["max_failed_retries"].as_i64().unwrap(),
            webhook_enabled: settings["webhook"].as_bool().unwrap(),
        };
        let port = Arc::new(StubPort::from_scenario(scenario));
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(t0.parse().unwrap()));
        let history_clock = HistoryClock::new(clock, TimeZone::UTC);
        let issued = Arc::new(Mutex::new(Vec::<String>::new()));
        let counter = Arc::clone(&issued);
        let cache: &'static FailedRetryCache = Box::leak(Box::new(FailedRetryCache::new()));
        let service = TransferAiQueueService::new(
            self.pool.clone(),
            port.clone(),
            history_clock.clone(),
            Arc::new(move || config),
        )
        .with_tokens(Arc::new(move || {
            let mut issued = counter.lock().unwrap();
            let token = format!("claim-token-{:020}", issued.len() + 1);
            issued.push(token.clone());
            token
        }))
        .with_retry_cache(cache);
        for seed in scenario["seed"].as_array().unwrap() {
            let result = service
                .enqueue(
                    seed["history_id"].as_i64().unwrap(),
                    seed["origin"].as_str().unwrap(),
                )
                .await
                .unwrap();
            assert!(result.queued, "种子入队失败：{}", result.message);
        }
        port.take_calls();
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&self.auth));
        state.set_history(HistoryRuntime {
            clock: history_clock,
            retry_cache: cache,
        });
        state.set_transfer_ai_queue(Arc::new(service));
        Scenario {
            app: mp_api::router(state),
            port,
            issued,
        }
    }

    async fn request(&self, scenario: &Scenario, request: &Value) -> Value {
        let mut uri = format!("/api/v1{}", request["path"].as_str().unwrap());
        if let Some(query) = request.get("query").and_then(Value::as_array) {
            let mut encoded = form_urlencoded::Serializer::new(String::new());
            for pair in query {
                encoded.append_pair(pair[0].as_str().unwrap(), pair[1].as_str().unwrap());
            }
            uri = format!("{uri}?{}", encoded.finish());
        }
        let user = request["user"].as_str().unwrap();
        let mut builder = Request::builder()
            .method(request["method"].as_str().unwrap())
            .uri(uri)
            .header("authorization", self.tokens[user].as_str().unwrap());
        let body = if let Some(body) = request.get("json") {
            // `{"token": n}` 取第 n 次认领的令牌（只替换对象的顶层值）。
            let body = match body {
                Value::Object(object) => {
                    let issued = scenario.issued.lock().unwrap();
                    Value::Object(
                        object
                            .iter()
                            .map(|(key, value)| {
                                let value = match value.get("token").and_then(Value::as_u64) {
                                    Some(n) => json!(issued[usize::try_from(n).unwrap() - 1]),
                                    None => value.clone(),
                                };
                                (key.clone(), value)
                            })
                            .collect(),
                    )
                }
                other => other.clone(),
            };
            builder = builder.header("content-type", "application/json");
            Body::from(body.to_string())
        } else if let Some(raw) = request.get("raw").and_then(Value::as_str) {
            builder = builder.header("content-type", "application/json");
            Body::from(raw.to_owned())
        } else {
            Body::empty()
        };
        let (status, bytes) = send(&scenario.app, builder.body(body).unwrap()).await;
        let json: Value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&bytes)}));
        json!({"status": status.as_u16(), "json": json})
    }

    async fn rows(&self, sql: &str) -> Value {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT row_to_json(t)::text AS row FROM ({sql}) t"
        )))
        .fetch_all(&self.pool)
        .await
        .unwrap();
        Value::Array(
            rows.iter()
                .map(|row| serde_json::from_str(&row.get::<String, _>("row")).unwrap())
                .collect(),
        )
    }
}

#[tokio::test]
async fn transfer_ai_queue_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new().await;
    let t0 = contract["t0"].as_str().unwrap();
    let mut failures = Vec::new();
    let mut total = 0;
    for scenario_doc in contract["scenarios"].as_array().unwrap() {
        let name = scenario_doc["name"].as_str().unwrap();
        let scenario = harness.scenario(scenario_doc, t0).await;
        for (index, exchange) in scenario_doc["exchanges"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            total += 1;
            let request = &exchange["request"];
            let mut actual = Map::new();
            actual.insert("request".into(), request.clone());
            actual.insert("response".into(), harness.request(&scenario, request).await);
            let calls = scenario.port.take_calls();
            if !calls.is_empty() {
                actual.insert("calls".into(), Value::Array(calls));
            }
            let actual = Value::Object(actual);
            if text(&actual) != text(exchange) {
                failures.push(format!(
                    "{name}#{index} {} {}\n  期望 {}\n  实际 {}",
                    request["method"].as_str().unwrap(),
                    request["path"].as_str().unwrap(),
                    text(exchange),
                    text(&actual)
                ));
            }
        }
        let tokens = json!(scenario.issued.lock().unwrap().clone());
        if text(&tokens) != text(&scenario_doc["tokens"]) {
            failures.push(format!(
                "{name} 令牌：期望 {}，实际 {tokens}",
                scenario_doc["tokens"]
            ));
        }
        let queue = harness
            .rows("SELECT * FROM transferaiqueue ORDER BY id")
            .await;
        let outbox = harness
            .rows(
                "SELECT id, event_key, topic, payload_version, payload::text AS payload, status, attempt, \
                 next_retry_at, lease_until, last_error, created_at, completed_at \
                 FROM outboxmessage ORDER BY id",
            )
            .await;
        for (table, actual) in [("transferaiqueue", queue), ("outboxmessage", outbox)] {
            if text(&actual) != text(&scenario_doc[table]) {
                failures.push(format!(
                    "{name} 表 {table}\n  期望 {}\n  实际 {}",
                    text(&scenario_doc[table]),
                    text(&actual)
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(json!(total), contract["meta"]["requests"]);
}

/// 测试用执行快照（只填接管判定读取的字段）。
fn stub_snapshot(
    task_id: &str,
    state: &str,
    terminal_history_id: Option<i32>,
    retry_count: i32,
    steps: Vec<Value>,
) -> ExecutionSnapshot {
    ExecutionSnapshot {
        task_id: task_id.to_owned(),
        state: state.to_owned(),
        checkpoint: None,
        retry_generation: 0,
        retry_count,
        retry_due_at: None,
        settlement_revision: 0,
        terminal_history_id,
        last_error: None,
        steps,
    }
}
