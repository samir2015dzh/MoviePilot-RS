//! `/api/v1/subscribe/*` 的契约回放（工单 #72）。
//!
//! `contracts/subscribe/api.json` 由 `scripts/export_subscribe_contract.py` 在 Python 版上导出：每个场景清空订阅、
//! 历史、活动与 Outbox 四张表并执行种子 SQL，再依次发请求。这里在临时库上建同名用户（权限相同）、注入固定时钟、
//! 按表返回的身份投影与执行状态，逐项比较状态码、集合响应头、响应体与提交后发布的事件（含键顺序），场景结束后比较
//! 四张表全部列的 `::text` 原文。随机标识按首次出现的次序编号后比较。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-subscribe/tests/scenario/mod.rs"]
mod scenario;
#[path = "../../mp-db/tests/support/mod.rs"]
mod test_db;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use mp_api::subscriptions::SubscriptionRuntime;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_classify::model::Category;
use mp_config::{Environment, PyValue, Settings};
use mp_runtime::event::{EventBus, EventHandler, EventType};
use mp_subscribe::SubscriptionIdentity;
use mp_subscribe::lookup::{BoxFuture, IdentityProjector, ProjectedIdentity};
use mp_subscribe::service::PublishEvent;
use mp_subscribe::view::ExecutionStatusSource;
use scenario::{FixedClock, localize, mask, reset, tables};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use test_db::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const API_KEY: &str = "test-api-key-0123456789";
const HEADERS: [&str; 4] = ["x-total-count", "x-result-count", "x-page", "x-page-size"];

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/subscribe/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let name = format!("mp-api-subscribe-{label}-{}", std::process::id());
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

/// 契约里的身份投影。
struct TableProjector(Map<String, Value>);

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
            let found = self.0.get(&key).filter(|v| !v.is_null());
            Ok(found.map(|v| ProjectedIdentity {
                media_id: v["id"]
                    .as_str()
                    .map_or_else(|| v["id"].to_string(), str::to_owned),
                season: v["season"].as_i64(),
            }))
        })
    }
}

/// 契约里的执行状态。
struct TableStatuses(Map<String, Value>);

impl ExecutionStatusSource for TableStatuses {
    fn for_subscriptions<'a>(
        &'a self,
        ids: &'a [i64],
    ) -> BoxFuture<'a, Result<HashMap<i64, Value>, String>> {
        let found = ids
            .iter()
            .filter_map(|id| Some((*id, self.0.get(&id.to_string())?.clone())))
            .collect();
        Box::pin(async move { Ok(found) })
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

/// 把契约的分类策略发布为活动策略。`tv.bad` 的目录不合法、不能发布，接口场景也不
/// 引用它；内置的两个兜底分类是发布的必要条件，一并保留。
async fn publish_policy(state: &AppState, service: &Arc<AuthService>, raw: &Value) {
    let runtime = state.classification(service).await.unwrap().runtime.clone();
    let mut policy = runtime.active().unwrap();
    policy.rules.clear();
    policy
        .categories
        .retain(|category| category.id.ends_with(".uncategorized"));
    let added = raw["categories"].as_array().unwrap().iter();
    policy.categories.extend(
        added
            .filter(|c| c["id"] != "tv.bad")
            .map(|c| serde_json::from_value::<Category>(c.clone()).unwrap()),
    );
    let target = raw["revision"].as_i64().unwrap();
    while runtime.active().unwrap().revision < target {
        let revision = runtime.active().unwrap().revision;
        runtime.publish_policy(&policy, revision).await.unwrap();
    }
}

struct Harness {
    _db: TestDb,
    _sandbox: TempDir,
    pool: PgPool,
    app: Router,
    tokens: Map<String, Value>,
    events: Arc<Mutex<Vec<Value>>>,
}

impl Harness {
    /// `bus` 为 `None` 时用契约里的替身，否则是正式服务的缺省装配，事件发往总线。
    async fn new(label: &str, contract: &Value, bus: Option<EventBus>) -> Self {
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
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        let table = |name: &str| contract[name].as_object().unwrap().clone();
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let publish: PublishEvent = Arc::new(move |kind, payload| {
            let data = Value::Object(payload.clone());
            sink.lock()
                .unwrap()
                .push(json!({"event": kind.value(), "data": data}));
            Ok(())
        });
        match bus {
            Some(bus) => state.set_event_bus(bus),
            None => state.set_subscriptions(SubscriptionRuntime {
                clock: Arc::new(FixedClock),
                projector: Arc::new(TableProjector(table("projections"))),
                execution: Some(Arc::new(TableStatuses(table("execution_statuses")))),
                publish: Some(publish),
                ..SubscriptionRuntime::default()
            }),
        }
        publish_policy(&state, &service, &contract["policy"]).await;
        let app = mp_api::router(state);
        let reply = send(
            &app,
            Request::post("/api/v1/login/initialization")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": API_KEY})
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
            let id: i32 = sqlx::query_scalar(
                "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                 is_superuser, is_otp, permissions, settings, notification_identity) \
                 SELECT $1, 'local', NULL, hashed_password, true, $2, false, (CAST($3 AS jsonb) || '{\"search\": true, \"subscribe\": true}')::json, \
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
            events,
        }
    }

    async fn request(&self, request: &Value) -> (Value, Vec<Value>) {
        self.events.lock().unwrap().clear();
        let mut uri = format!("/api/v1{}", request["path"].as_str().unwrap());
        if let Some(query) = request.get("query").and_then(Value::as_object) {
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
        if request["path"] == "/subscribe/list" {
            builder = builder.header("x-api-key", API_KEY);
        }
        let body = if let Some(raw) = request.get("raw").and_then(Value::as_str) {
            builder = builder.header("content-type", "application/json");
            Body::from(raw.to_owned())
        } else if let Some(body) = request.get("body") {
            builder = builder.header("content-type", "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        let reply = send(&self.app, builder.body(body).unwrap()).await;
        let body: Value = serde_json::from_slice(&reply.bytes)
            .unwrap_or_else(|_| json!({"<非 JSON 响应>": String::from_utf8_lossy(&reply.bytes)}));
        let response = json!({
            "status": reply.status.as_u16(),
            "headers": Value::Object(reply.headers),
            "json": body,
        });
        let events = self.events.lock().unwrap().clone();
        (response, events)
    }
}

#[tokio::test]
async fn subscribe_api_matches_python_contract() {
    let contract = contract();
    let harness = Harness::new("subscribe_http", &contract, None).await;
    let mut failures = Vec::new();
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        reset(&harness.pool, scenario).await;
        let exchanges = scenario["exchanges"].as_array().unwrap();
        let mut actual = Vec::new();
        for exchange in exchanges {
            actual.push(harness.request(&exchange["request"]).await);
        }
        let rows = tables(&harness.pool).await;
        let masked = mask(&rows);
        for (index, (exchange, (response, events))) in exchanges.iter().zip(actual).enumerate() {
            let request = &exchange["request"];
            let (want, got) = (localize(&exchange["response"]), masked(&response));
            if got != want {
                failures.push(format!(
                    "{name}#{index} {request}\n  期望 {want}\n  实际 {got}"
                ));
            }
            // 契约里的载荷是保留键顺序的 JSON 文本，两边都序列化成文本比较
            let line = |event: &Value, data: &Value| format!("{} {data}", event["event"]);
            let expected: Vec<String> = exchange["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| {
                    let data = serde_json::from_str(e["data"].as_str().unwrap()).unwrap();
                    line(e, &localize(&data))
                })
                .collect();
            let published: Vec<String> = events
                .iter()
                .map(|e| line(e, &masked(&e["data"])))
                .collect();
            if expected != published {
                failures.push(format!(
                    "{name}#{index} {request} 事件\n  期望 {expected:?}\n  实际 {published:?}"
                ));
            }
        }
        let (want, got) = (localize(&scenario["tables"]), masked(&rows));
        for table in scenario::TABLES {
            if want[table]["columns"] != got[table]["columns"] {
                failures.push(format!("{name} 表 {table} 的列不同"));
            }
            let rows = |side: &Value| side[table]["rows"].as_array().unwrap().clone();
            let (want, got) = (rows(&want), rows(&got));
            if want.len() != got.len() {
                failures.push(format!(
                    "{name} 表 {table}：期望 {} 行，实际 {} 行",
                    want.len(),
                    got.len()
                ));
            }
            for (want, got) in want.iter().zip(&got).filter(|(want, got)| want != got) {
                failures.push(format!("{name} 表 {table}\n  期望 {want}\n  实际 {got}"));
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

/// 正式服务的缺省装配：没有执行状态与身份投影，提交后的事件经事件总线送达监听者。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_runtime_publishes_through_the_event_bus() {
    let contract = contract();
    let bus = EventBus::new();
    let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
    for kind in [EventType::SubscribeModified, EventType::SubscribeDeleted] {
        let sender = sender.clone();
        let handler = EventHandler::blocking(format!("test.{}", kind.value()), move |event| {
            let _ = sender.send((kind.value(), event.event_data.clone()));
            Ok(())
        });
        bus.add_listener(kind, handler, None);
    }
    bus.start();
    let harness = Harness::new("subscribe_http_bus", &contract, Some(bus)).await;
    let scenarios = contract["scenarios"].as_array().unwrap();
    let list = scenarios.iter().find(|s| s["name"] == "list").unwrap();
    reset(&harness.pool, list).await;

    let request =
        |method: &str, path: &str| json!({"method": method, "path": path, "user": "admin"});
    let (reply, _) = harness.request(&request("GET", "/subscribe/")).await;
    let items = reply["json"]["data"].as_array().unwrap();
    assert_eq!(items.len(), 7);
    assert!(items.iter().all(|item| item["execution_status"].is_null()));

    for (method, path, topic) in [
        ("POST", "/subscribe/reset/1", "subscribe.modified"),
        ("DELETE", "/subscribe/1", "subscribe.deleted"),
    ] {
        let (reply, _) = harness.request(&request(method, path)).await;
        assert_eq!(reply["json"]["success"], true, "{reply}");
        let wait = std::time::Duration::from_secs(10);
        let (kind, data) = tokio::time::timeout(wait, received.recv())
            .await
            .unwrap_or_else(|_| panic!("没有收到 {topic}"))
            .unwrap();
        assert_eq!(kind, topic);
        assert_eq!(data["subscribe_id"], 1, "{data}");
    }
}

/// 分页列表：各页拼起来就是全部订阅；普通用户只看到自己的；自定义顺序取自用户配置；只回传变了的块。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscriptions_are_paged_on_the_server() {
    let contract = contract();
    let harness = Harness::new("subscribe_http_page", &contract, None).await;
    let scenarios = contract["scenarios"].as_array().unwrap();
    let list = scenarios.iter().find(|s| s["name"] == "list").unwrap();
    reset(&harness.pool, list).await;
    let get = async |user: &str, path: &str, query: Value| {
        let request = json!({"method": "GET", "path": path, "user": user, "query": query});
        harness.request(&request).await.0["json"]["data"].clone()
    };
    let ids = |items: &Value| -> Vec<i64> {
        let items = items.as_array().unwrap().iter();
        items.map(|item| item["id"].as_i64().unwrap()).collect()
    };

    let mut expected = ids(&get("admin", "/subscribe/", json!({})).await);
    let mut found = Vec::new();
    for page in 1..=4 {
        let query = json!({"page": page.to_string(), "count": "2"});
        let body = get("admin", "/subscribe/page", query).await;
        assert_eq!(body["total"], 7);
        assert_eq!(body["has_more"], page < 4, "第 {page} 页");
        assert!(body.get("block_versions").is_none());
        found.extend(ids(&body["items"]));
    }
    found.sort_unstable();
    expected.sort_unstable();
    assert_eq!(found, expected);

    let owned = ids(&get("user", "/subscribe/", json!({})).await);
    let body = get("user", "/subscribe/page", json!({})).await;
    assert!(owned.len() < 7);
    assert_eq!(body["total"], owned.len());
    assert_eq!(body["usernames"], json!(["user"]));

    let shows = json!({"type": "电视剧", "sort_by": "custom"});
    let before = ids(&get("admin", "/subscribe/page", shows.clone()).await["items"]);
    let wanted: Vec<i64> = before.iter().rev().copied().collect();
    assert!(wanted.len() > 1);
    let order: Vec<Value> = wanted.iter().map(|id| json!({"id": id})).collect();
    let saved = json!({"method": "POST", "path": "/user/config/SubscribeTvOrder", "user": "admin", "body": order});
    assert_eq!(harness.request(&saved).await.0["status"], 200);
    let body = get("admin", "/subscribe/page", shows).await;
    assert_eq!(ids(&body["items"]), wanted);

    let first = get("admin", "/subscribe/page", json!({"blocks": "v1"})).await;
    let version = first["block_versions"][0].as_str().unwrap();
    assert_eq!(first["items"].as_array().unwrap().len(), 7);
    let blocks = json!({"blocks": format!("v1.{version}")});
    let second = get("admin", "/subscribe/page", blocks.clone()).await;
    assert_eq!(second["items"], json!([]));
    assert_eq!(second["block_versions"], first["block_versions"]);
    sqlx::query("UPDATE subscribe SET name = name || ' 改' WHERE id = 1")
        .execute(&harness.pool)
        .await
        .unwrap();
    let third = get("admin", "/subscribe/page", blocks).await;
    assert_eq!(third["items"].as_array().unwrap().len(), 7);
    assert_ne!(third["block_versions"], first["block_versions"]);
}
