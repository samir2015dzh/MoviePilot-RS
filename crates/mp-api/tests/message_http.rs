//! 消息历史、通知中心与通知渠道管理接口（工单 #87）。
//!
//! `contracts/message/api.json` 由 `scripts/export_message_contract.py` 在 Python 版上导出：每个场景写入消息记录、系统配置与
//! `ClawBot` 登录缓存后依次发请求，记录状态码、响应体、发布的 `ConfigChanged`、保存后的系统配置与登录缓存。另外用本机替身
//! 验证联网的管理动作、脱敏、凭据还原与网页实时消息。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod database;
#[path = "../../mp-message/tests/support/mod.rs"]
mod platform;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use database::TestDb;
use http_body_util::BodyExt;
use jiff::tz::TimeZone;
use mp_api::{AppState, Health, messaging};
use mp_auth::service::AuthService;
use mp_config::{Environment, Settings};
use mp_message::system::{Level, SystemMessage};
use mp_message::{MessageDeps, MessageService};
use mp_notify::config::ClientDeps;
use mp_runtime::clock::ManualClock;
use mp_runtime::event::{EventBus, EventHandler, EventType};
use platform::{Platform, SECRETS};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const CONFIG: &str = "/notification/config";
const MANAGE: &str = "/notification/manage";

fn contract() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/message/api.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Events = Arc<Mutex<Vec<Value>>>;

struct Harness {
    app: Router,
    service: Arc<AuthService>,
    messages: MessageService,
    pool: PgPool,
    events: Events,
    states: PathBuf,
    _temp: TempDir,
    _db: TestDb,
}

fn recording_bus(events: &Events) -> EventBus {
    let bus = EventBus::new();
    let events = Arc::clone(events);
    let handler = EventHandler::blocking("test.config.recorder", move |event| {
        let mut data = event.event_data.clone();
        data["event"] = json!("ConfigChanged");
        events.lock().unwrap().push(data);
        Ok(())
    });
    bus.add_listener(EventType::ConfigChanged, handler, None);
    bus.start();
    bus
}

impl Harness {
    async fn new(label: &str) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let temp =
            TempDir(std::env::temp_dir().join(format!("mp-api-{label}-{}", std::process::id())));
        let root = temp.0.display().to_string();
        for dir in ["config", "secrets"] {
            std::fs::create_dir_all(temp.0.join(dir)).unwrap();
        }
        let env = Environment::new([
            ("CONFIG_DIR".to_owned(), format!("{root}/config")),
            (
                "MOVIEPILOT_SECRETS_DIR".to_owned(),
                format!("{root}/secrets"),
            ),
            ("HOME".to_owned(), root),
        ]);
        let settings = Settings::load_with(env, Vec::new()).unwrap();
        let states = settings.temp_path();
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        let clients = messaging::client_deps(&state, &service)
            .await
            .unwrap_or_else(|error| panic!("{}", error.message));
        let events = Events::default();
        let bus = recording_bus(&events);
        state.set_event_bus(bus.clone());
        let messages = MessageService::new(MessageDeps {
            pool: pool.clone(),
            clock: Arc::new(ManualClock::new(
                contract()["now"].as_str().unwrap().parse().unwrap(),
            )),
            tz: TimeZone::get("Asia/Shanghai").unwrap(),
            superuser: "admin".into(),
            bus: Some(bus),
            hostname: "host".into(),
            clients: ClientDeps {
                env: platform::env(),
                ..clients
            },
        });
        messages.start().await.unwrap();
        state.set_messages(&service, messages.clone());
        let harness = Self {
            app: mp_api::router(state),
            service,
            messages,
            pool,
            events,
            states: states.join("DEFAULT"),
            _temp: temp,
            _db: db,
        };
        let body = json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": "test-api-key-0123456789"});
        let request = Request::post("/api/v1/login/initialization")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        assert_eq!(harness.request(request).await.0, StatusCode::OK);
        // 用户编号依次为 1、2、3，与契约里的登录用户一致。
        for name in ["manager", "user"] {
            sqlx::query(
                "INSERT INTO \"user\" (name, account_type, hashed_password, is_active, is_superuser, is_otp, permissions, notification_identity) \
                 SELECT $1, 'local', hashed_password, true, false, false, '{}', $1 FROM \"user\" WHERE name = 'admin'",
            )
            .bind(name)
            .execute(&harness.pool)
            .await
            .unwrap();
        }
        harness
    }

    async fn request(&self, request: Request<Body>) -> (StatusCode, Value) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn bearer(&self, name: &str) -> String {
        let user = mp_auth::store::user_by_name(&self.pool, name)
            .await
            .unwrap()
            .unwrap();
        let (token, _) = self.service.token_response(&user).unwrap();
        format!("Bearer {}", token["access_token"].as_str().unwrap())
    }

    async fn send(&self, request: &Value) -> (StatusCode, Value) {
        let mut url = format!("/api/v1{}", request["path"].as_str().unwrap());
        if let Some(query) = request["query"].as_str() {
            url = format!("{url}?{query}");
        }
        let mut builder = Request::builder()
            .method(request["method"].as_str().unwrap())
            .uri(url)
            .header(
                "authorization",
                self.bearer(request["user"].as_str().unwrap_or("admin"))
                    .await,
            );
        let raw = request
            .get("raw")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let body = raw.or_else(|| request.get("body").map(ToString::to_string));
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        self.request(builder.body(Body::from(body.unwrap_or_default())).unwrap())
            .await
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let (status, reply) = self
            .send(&json!({"method": "POST", "path": path, "body": body}))
            .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        reply
    }

    async fn reset(&self, scenario: &Value, files: &Map<String, Value>) {
        sqlx::query("TRUNCATE systemconfig, message RESTART IDENTITY")
            .execute(&self.pool)
            .await
            .unwrap();
        for (key, value) in scenario["config"].as_object().unwrap() {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
                .bind(key)
                .bind(value.to_string())
                .execute(&self.pool)
                .await
                .unwrap();
        }
        for row in scenario["messages"].as_array().unwrap() {
            let note = (!row["note"].is_null()).then(|| row["note"].to_string());
            sqlx::query(
                "INSERT INTO message (channel, source, mtype, title, text, image, poster, link, userid, reg_time, action, note) \
                 SELECT channel, source, mtype, title, text, image, poster, link, userid, reg_time, action, CAST($2 AS json) \
                 FROM json_populate_record(NULL::message, CAST($1 AS json))",
            )
            .bind(row.to_string())
            .bind(note)
            .execute(&self.pool)
            .await
            .unwrap();
        }
        let _ = std::fs::remove_dir_all(&self.states);
        std::fs::create_dir_all(&self.states).unwrap();
        for (name, state) in scenario["states"].as_object().unwrap() {
            std::fs::write(
                self.states.join(files[name].as_str().unwrap()),
                state.to_string(),
            )
            .unwrap();
        }
    }

    async fn config(&self) -> Value {
        let rows: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT key, value::text FROM systemconfig ORDER BY key")
                .fetch_all(&self.pool)
                .await
                .unwrap();
        rows.into_iter()
            .map(|(key, value)| {
                (
                    key,
                    value.map_or(Value::Null, |text| serde_json::from_str(&text).unwrap()),
                )
            })
            .collect::<Map<_, _>>()
            .into()
    }

    fn states(&self, files: &Map<String, Value>) -> Value {
        files
            .iter()
            .filter_map(|(name, file)| {
                let content = std::fs::read(self.states.join(file.as_str().unwrap())).ok()?;
                Some((name.clone(), serde_json::from_slice(&content).unwrap()))
            })
            .collect::<Map<String, Value>>()
            .into()
    }
}

/// 随机生成的渠道编号换成 `<uuid>`，同导出脚本。
fn hide_uuids(value: &mut Value) {
    match value {
        Value::String(text) => {
            let parts: Vec<&str> = text.split('-').collect();
            let uuid = parts.iter().map(|part| part.len()).eq([8, 4, 4, 4, 12])
                && parts
                    .iter()
                    .all(|part| part.bytes().all(|byte| byte.is_ascii_hexdigit()));
            if uuid {
                "<uuid>".clone_into(text);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(hide_uuids),
        Value::Object(map) => map.values_mut().for_each(hide_uuids),
        _ => {}
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replies_match_python() {
    let contract = contract();
    let files = contract["state_files"].as_object().unwrap();
    let harness = Harness::new("message_http").await;
    let mut failures = Vec::new();
    let mut count = 0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        harness.reset(scenario, files).await;
        for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
            count += 1;
            harness.events.lock().unwrap().clear();
            let (status, reply) = harness.send(&exchange["request"]).await;
            let events = Value::Array(harness.events.lock().unwrap().clone());
            for (what, mut actual) in [
                ("status", json!(status.as_u16())),
                ("json", reply),
                ("events", events),
                ("config", harness.config().await),
                ("states", harness.states(files)),
            ] {
                hide_uuids(&mut actual);
                if exchange[what] != actual {
                    failures.push(format!(
                        "[{} #{index}] {what}\n  请求 {}\n  Python {}\n  Rust   {actual}",
                        scenario["name"], exchange["request"], exchange[what]
                    ));
                }
            }
        }
    }
    assert_eq!(json!(count), contract["meta"]["exchanges"]);
    assert!(
        failures.is_empty(),
        "{} 处不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn assert_no_secret(value: &Value) {
    let text = value.to_string();
    for secret in SECRETS {
        assert!(!text.contains(secret), "响应里有凭据：{text}");
    }
}

/// 保存渠道配置：响应不带凭据，库里是原值；原样提交 `***` 保留原值，改了的值照存。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_credentials_stay_on_the_server() {
    let harness = Harness::new("message_secret").await;
    let platform = Platform::start().await;
    let saved = json!([
        platform.telegram("chat"),
        platform.wechat(),
        platform.clawbot(None)
    ]);
    let reply = harness.post(CONFIG, saved.clone()).await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_no_secret(&reply);
    assert_eq!(reply["data"]["value"][0]["config"]["TELEGRAM_TOKEN"], "***");
    assert_eq!(
        reply["data"]["value"][0]["config"]["TELEGRAM_CHAT_ID"],
        "chat"
    );
    assert_eq!(harness.config().await["Notifications"], saved);

    let mut again = reply["data"]["value"].clone();
    again[0]["config"]["TELEGRAM_CHAT_ID"] = json!("chat-2");
    again[1]["config"]["WECHAT_APP_SECRET"] = json!("new-secret");
    let reply = harness.post(CONFIG, again).await;
    assert_no_secret(&reply);
    let stored = harness.config().await["Notifications"].clone();
    assert_eq!(
        stored[0]["config"]["TELEGRAM_TOKEN"],
        platform::TELEGRAM_TOKEN
    );
    assert_eq!(stored[0]["config"]["TELEGRAM_CHAT_ID"], "chat-2");
    assert_eq!(stored[1]["config"]["WECHAT_APP_SECRET"], "new-secret");

    // 失败的响应也不带提交的凭据。
    let mut invalid = saved.clone();
    invalid[1]["name"] = invalid[0]["name"].clone();
    let reply = harness.post(CONFIG, invalid).await;
    assert_eq!(reply["success"], false);
    assert_no_secret(&reply);
    let mut invalid = saved;
    invalid[0]["name"] = json!({"token": platform::TELEGRAM_TOKEN});
    let request = json!({"method": "POST", "path": CONFIG, "body": invalid});
    let (status, reply) = harness.send(&request).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_no_secret(&reply);
}

/// 扫码、状态、连接测试与退出登录：二维码照常返回，登录令牌不返回。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clawbot_is_managed_through_the_platform() {
    let harness = Harness::new("message_claw").await;
    let platform = Platform::start().await;
    harness.post(CONFIG, json!([platform.clawbot(None)])).await;
    harness.messages.reload_channels(None).await.unwrap();
    let manage = async |action: &str, params: Value| {
        let body = json!({"target": "WechatClawBot", "action": action, "params": params});
        let reply = harness.post(MANAGE, body).await;
        assert_no_secret(&reply);
        reply
    };
    let reply = manage("refresh_qrcode", json!({"source": "机器人"})).await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["data"]["qrcode"], "qr-login-code");
    assert_eq!(
        reply["data"]["qrcode_url"],
        "https://qr.example.invalid/q?code=qr-login-code"
    );
    assert_eq!(reply["data"]["connected"], false);
    let reply = manage("test_connection", json!({})).await;
    assert_eq!(
        (&reply["success"], &reply["message"]),
        (&json!(false), &json!("未登录，请先扫码完成绑定"))
    );

    let file = harness
        .states
        .join(mp_notify::clawbot::bot::cache_key("id-wechatclawbot"));
    std::fs::write(&file, platform::clawbot_state(&platform.base)).unwrap();
    harness.messages.reload_channels(None).await.unwrap();
    let reply = manage("status", json!({})).await;
    assert_eq!(reply["data"]["connected"], true, "{reply}");
    let reply = manage("logout", json!({})).await;
    assert_eq!(reply["message"], "已退出微信 ClawBot 登录");
    let state: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(state["bot_token"], Value::Null);
}

/// `GET /system/message` 推送实时消息；未登录不能订阅。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_messages_are_streamed() {
    let harness = Harness::new("message_sse").await;
    let anonymous = Request::get("/api/v1/system/message")
        .body(Body::empty())
        .unwrap();
    let response = harness.app.clone().oneshot(anonymous).await.unwrap();
    assert!(response.status().is_client_error());

    // 任一已登录请求都会带回资源令牌 Cookie。
    let request = Request::get("/api/v1/message/history")
        .header("authorization", harness.bearer("user").await)
        .body(Body::empty())
        .unwrap();
    let response = harness.app.clone().oneshot(request).await.unwrap();
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .to_owned();
    harness.messages.system().put(SystemMessage::system(
        "标题",
        "第一条\n换行",
        Level::Warning,
    ));
    let request = Request::get("/api/v1/system/message")
        .header("cookie", cookie.split(';').next().unwrap())
        .body(Body::empty())
        .unwrap();
    let response = harness.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "text/event-stream; charset=utf-8"
    );
    let mut body = response.into_body();
    let mut next = async || {
        let frame = tokio::time::timeout(Duration::from_secs(20), body.frame())
            .await
            .unwrap();
        String::from_utf8(frame.unwrap().unwrap().into_data().unwrap().to_vec()).unwrap()
    };
    let text = next().await;
    let payload = text
        .strip_prefix("data: ")
        .and_then(|text| text.strip_suffix("\n\n"))
        .unwrap();
    let payload: Value = serde_json::from_str(payload).unwrap();
    assert_eq!(payload["text"], "第一条\n换行");
    assert_eq!(
        (&payload["type"], &payload["level"]),
        (&json!("system"), &json!("warning"))
    );
    assert_eq!(next().await, "data: \n\n");
}
