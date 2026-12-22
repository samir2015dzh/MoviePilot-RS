//! 消息接收、命令与媒体服务器回调接口（工单 #88）。
//!
//! `contracts/interaction/api.json` 由 `scripts/export_interaction_contract.py` 在 Python 版上导出：逐个请求比对状态码、
//! 响应体、集合响应头与发布的命令事件。另外用本机的消息平台替身验证企业微信回调从接口到回复的完整路径，用本机的 Emby
//! 替身验证回调事件。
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
use axum::http::{HeaderMap, StatusCode};
use database::TestDb;
use http_body_util::BodyExt;
use jiff::tz::TimeZone;
use mp_api::interaction::{Interaction, compose};
use mp_api::{AppState, Health, messaging};
use mp_auth::service::AuthService;
use mp_config::{Environment, Settings};
use mp_message::{MessageDeps, MessageService};
use mp_notify::config::ClientDeps;
use mp_notify::wechat::crypto::WxBizMsgCrypt;
use mp_runtime::clock::SystemClock;
use mp_runtime::event::{EventBus, EventHandler, EventType};
use platform::Platform;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const TOKEN: &str = "test-api-key-0123456789";
const AES_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
const PATIENCE: Duration = Duration::from_secs(30);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Events = Arc<Mutex<Vec<(String, Value)>>>;

struct Harness {
    app: Router,
    state: AppState,
    service: Arc<AuthService>,
    messages: MessageService,
    interaction: Interaction,
    bus: EventBus,
    events: Events,
    pool: PgPool,
    _temp: TempDir,
    _db: TestDb,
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
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        let clients = messaging::client_deps(&state, &service).await;
        let clients = clients.unwrap_or_else(|error| panic!("{}", error.message));
        let events = Events::default();
        let bus = EventBus::new();
        for kind in [
            EventType::CommandExcute,
            EventType::NoticeMessage,
            EventType::WebhookMessage,
        ] {
            let events = Arc::clone(&events);
            let recorder = EventHandler::blocking("test.recorder", move |event| {
                let item = (format!("{kind:?}"), event.event_data.clone());
                events.lock().unwrap().push(item);
                Ok(())
            });
            bus.add_listener(kind, recorder, None);
        }
        bus.start();
        state.set_event_bus(bus.clone());
        let messages = MessageService::new(MessageDeps {
            pool: pool.clone(),
            clock: Arc::new(SystemClock),
            tz: TimeZone::UTC,
            superuser: "admin".into(),
            bus: Some(bus.clone()),
            hostname: "host".into(),
            clients: ClientDeps {
                env: platform::env(),
                ..clients
            },
        });
        messages.start().await.unwrap();
        state.set_messages(&service, messages.clone());
        let interaction = compose(&state, &service, bus.clone(), Arc::new(SystemClock));
        let interaction = interaction.unwrap_or_else(|error| panic!("{}", error.message));
        let harness = Self {
            app: mp_api::router(state.clone()),
            state,
            service,
            messages,
            interaction,
            bus,
            events,
            pool,
            _temp: temp,
            _db: db,
        };
        let body = json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": TOKEN});
        let request = Request::post("/api/v1/login/initialization")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        assert_eq!(harness.request(request).await.0, StatusCode::OK);
        harness.user("manager", &json!({})).await;
        harness.user("user", &json!({})).await;
        harness
    }

    async fn user(&self, name: &str, permissions: &Value) {
        sqlx::query(
            "INSERT INTO \"user\" (name, account_type, hashed_password, is_active, is_superuser, is_otp, permissions, notification_identity) \
             SELECT $1, 'local', hashed_password, true, false, false, $2::text::json, $1 FROM \"user\" WHERE name = 'admin'",
        )
        .bind(name)
        .bind(permissions.to_string())
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn channels(&self, channels: &Value) {
        sqlx::query("DELETE FROM systemconfig WHERE key = 'Notifications'")
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO systemconfig (key, value) VALUES ('Notifications', $1::text::json)",
        )
        .bind(channels.to_string())
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn request(&self, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, body.to_vec())
    }

    async fn bearer(&self, name: &str) -> String {
        let user = mp_auth::store::user_by_name(&self.pool, name).await;
        let (token, _) = self
            .service
            .token_response(&user.unwrap().unwrap())
            .unwrap();
        format!("Bearer {}", token["access_token"].as_str().unwrap())
    }

    /// 契约格式的请求。
    async fn send(&self, request: &Value) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut url = format!("/api/v1{}", request["path"].as_str().unwrap());
        if let Some(query) = request["query"].as_str() {
            url = format!("{url}?{query}");
        }
        let mut builder = Request::builder()
            .method(request["method"].as_str().unwrap())
            .uri(url);
        if let Some(user) = request["user"].as_str() {
            builder = builder.header("authorization", self.bearer(user).await);
        }
        if let Some(kind) = request["content_type"].as_str() {
            builder = builder.header("content-type", kind);
        }
        let body = request["body"].as_str().unwrap_or_default().to_owned();
        self.request(builder.body(Body::from(body)).unwrap()).await
    }

    /// 等后台任务与事件处理完。
    async fn settle(&self) {
        self.interaction.receiver.in_flight().settle().await;
        self.interaction.running.settle().await;
        assert!(self.bus.drain(None, false).await);
        self.interaction.running.settle().await;
        assert!(self.messages.settle(PATIENCE).await);
    }

    fn take_events(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    async fn stored(&self) -> Vec<Value> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT row_to_json(m)::text FROM message m ORDER BY id")
                .fetch_all(&self.pool)
                .await
                .unwrap();
        rows.iter()
            .map(|row| serde_json::from_str(row).unwrap())
            .collect()
    }
}

/// 逐个请求与 Python 比对。
#[tokio::test(flavor = "multi_thread")]
async fn responses_match_python() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/interaction/api.json"
    );
    let contract: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let h = Harness::new("interaction_contract").await;
    let exchanges = contract["exchanges"].as_array().unwrap();
    assert_eq!(exchanges.len(), 60);
    let mut failures = Vec::new();
    for exchange in exchanges {
        let request = &exchange["request"];
        let name = request["name"].as_str().unwrap();
        if !request["config"].is_null() {
            h.channels(&request["config"]).await;
        }
        let (status, headers, body) = h.send(request).await;
        let kind = headers
            .get("content-type")
            .map_or("", |kind| kind.to_str().unwrap());
        let body = if exchange["text"].is_string() {
            json!(String::from_utf8(body).unwrap())
        } else {
            serde_json::from_slice(&body).unwrap_or_default()
        };
        let expected = if exchange["text"].is_string() {
            &exchange["text"]
        } else {
            &exchange["json"]
        };
        // Python 遇到损坏的 multipart 正文时报 500；这里按请求错误处理。
        let status_matches = if name == "回调：multipart 损坏" {
            status == StatusCode::BAD_REQUEST
        } else {
            exchange["status"] == status.as_u16() && *expected == body
        };
        let listed = exchange["headers"].as_object().unwrap();
        let headers_match = listed.iter().all(|(key, value)| {
            headers.get(key).and_then(|found| found.to_str().ok()) == value.as_str()
        });
        if !status_matches
            || !headers_match
            || kind.split(';').next() != exchange["content_type"].as_str()
        {
            failures.push(format!(
                "{name}：{status} {kind} {body} != {} {expected}",
                exchange["status"]
            ));
        }
        h.settle().await;
        let events = h.take_events().into_iter();
        let commands: Vec<Value> = events
            .filter(|(name, _)| name == "CommandExcute")
            .map(|(_, data)| data)
            .collect();
        let calls = exchange["calls"].as_array().unwrap().iter();
        let expected: Vec<Value> = calls
            .filter_map(|call| {
                let mut command = call.get("command")?.clone();
                command.as_object_mut()?.remove("event");
                Some(command)
            })
            .collect();
        if commands.len() != expected.len()
            || commands.iter().zip(&expected).any(|(found, expected)| {
                found["cmd"] != expected["cmd"] || !found["user"].is_null()
            })
        {
            failures.push(format!("{name}：事件 {commands:?} != {expected:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn callback(content: &str, message_id: u32, nonce: &str) -> (String, String) {
    let xml = format!(
        "<xml><ToUserName>corp</ToUserName><FromUserName>zhang</FromUserName><CreateTime>1</CreateTime>\
         <MsgType>text</MsgType><Content>{content}</Content><MsgId>{message_id}</MsgId></xml>"
    );
    let crypt = WxBizMsgCrypt::new(Some("callback-token"), Some(AES_KEY), Some("corp")).unwrap();
    let (_, body) = crypt.encrypt_msg(&xml, nonce, "1765000001", b"0123456789abcdef");
    let body = body.unwrap();
    let (_, rest) = body.split_once("<MsgSignature><![CDATA[").unwrap();
    let (signature, _) = rest.split_once("]]>").unwrap();
    let query = format!(
        "token={TOKEN}&source=%E4%BC%81%E5%BE%AE&msg_signature={signature}&timestamp=1765000001&nonce={nonce}"
    );
    (query, body)
}

/// 企业微信回调从接口到回复：验签失败与重试不重复执行；关联码不留痕迹；停止后返回 503。
#[tokio::test(flavor = "multi_thread")]
async fn wechat_callbacks_reach_the_chat() {
    let h = Harness::new("interaction_wechat").await;
    let platform = Platform::start().await;
    let mut channel = platform.wechat();
    channel["config"]["WECHAT_TOKEN"] = json!("callback-token");
    channel["config"]["WECHAT_ENCODING_AESKEY"] = json!(AES_KEY);
    h.channels(&json!([channel])).await;
    h.messages.reload_channels(None).await.unwrap();
    h.interaction.reload(&h.messages).await;
    let post = async |query: &str, body: &str| {
        let request = json!({"method": "POST", "path": "/message/", "query": query, "content_type": "text/xml", "body": body});
        let (status, _, _) = h.send(&request).await;
        h.settle().await;
        let sent = platform
            .take()
            .into_iter()
            .filter(|sent| sent.channel == "wechat");
        (status, sent.map(|sent| sent.text).collect::<Vec<_>>())
    };

    let (query, body) = callback("/version", 1, "n1");
    let forged = query.replace("&msg_signature=", "&msg_signature=0");
    let quiet = (StatusCode::OK, Vec::new());
    assert_eq!(post(&forged, &body).await, quiet);
    let (status, sent) = post(&query, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("需要管理员授权"), "{sent:?}");
    let (retry, retry_body) = callback("/version", 1, "n2");
    assert_eq!(post(&retry, &retry_body).await, quiet, "平台重试");

    let access = h
        .state
        .channel_authorization()
        .unwrap_or_else(|error| panic!("{}", error.message));
    let code = access.create_binding(1).await.unwrap().code;
    let (query, body) = callback(&format!("绑定账号 {code}"), 2, "n3");
    let (_, sent) = post(&query, &body).await;
    assert!(sent[0].contains("账号已关联"), "{sent:?}");
    // 连续提交错误的关联码后限次，给出等待时间。
    let mut limited = String::new();
    for id in 10..30 {
        let (query, body) = callback("绑定账号 wrongWrong0123456789abcd", id, "n4");
        let (_, sent) = post(&query, &body).await;
        limited = sent.concat();
        assert!(!limited.contains("wrongWrong"));
        if limited.contains('秒') {
            break;
        }
    }
    assert!(limited.contains('秒'), "{limited}");
    let stored = h.stored().await;
    let stored = json!(stored).to_string();
    assert!(
        !stored.contains(&code) && !stored.contains("wrongWrong"),
        "{stored}"
    );
    let events = json!(h.take_events()).to_string();
    assert!(!events.contains(&code), "{events}");

    h.interaction.receiver.stop().await;
    let (query, body) = callback("/version", 50, "n5");
    assert_eq!(post(&query, &body).await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert!(h.interaction.drain(PATIENCE).await);
    let web = json!({"method": "POST", "path": "/message/web", "query": "text=x", "user": "admin"});
    assert_eq!(h.send(&web).await.0, StatusCode::SERVICE_UNAVAILABLE);
}

/// 网页消息按账号当前的权限执行；命令只给管理员；请求体有上限。
#[tokio::test(flavor = "multi_thread")]
async fn web_messages_follow_the_account() {
    let h = Harness::new("interaction_web").await;
    // 网页交互的回复不写历史，从通知事件里读。
    let say = async |user: &str, text: &str| {
        let query = format!("text={}", text.replace('/', "%2F"));
        let request =
            json!({"method": "POST", "path": "/message/web", "query": query, "user": user});
        assert_eq!(h.send(&request).await.0, StatusCode::OK);
        h.settle().await;
        h.take_events()
    };
    let titles = |events: &[(String, Value)]| -> String {
        let notices = events.iter().filter(|(name, _)| name == "NoticeMessage");
        notices
            .map(|(_, data)| data["title"].as_str().unwrap_or_default())
            .collect()
    };
    let events = say("admin", "/version").await;
    assert!(titles(&events).contains("当前后端版本"), "{events:?}");
    let events = say("user", "/version").await;
    assert!(titles(&events).contains("管理员"), "{events:?}");
    assert!(
        events.iter().all(|(name, _)| name != "CommandExcute"),
        "{events:?}"
    );
    let stored = h.stored().await;
    assert_eq!(stored.len(), 2, "收到的消息写入历史：{stored:?}");

    let body = "x".repeat(3 * 1024 * 1024);
    let request = json!({"method": "POST", "path": "/message/", "query": format!("token={TOKEN}&source=x"), "body": body});
    assert_eq!(h.send(&request).await.0, StatusCode::PAYLOAD_TOO_LARGE);
}

/// Emby 回调发布事件；没有配置的来源不发布，令牌不进入事件。
#[tokio::test(flavor = "multi_thread")]
async fn emby_webhooks_publish_events() {
    let h = Harness::new("interaction_webhook").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let emby = Router::new().fallback(|uri: axum::http::Uri| async move {
        axum::Json(match uri.path() {
            "/System/Info" => json!({"Id": "server-1"}),
            "/Users" => json!([{"Name": "admin", "Id": "u", "Policy": {"IsAdministrator": true}}]),
            "/emby/Library/SelectableMediaFolders" => json!([]),
            _ => json!({"Items": []}),
        })
    });
    tokio::spawn(async move { axum::serve(listener, emby).await.unwrap() });
    let servers = json!([{"name": "家里", "type": "emby", "enabled": true, "sync_libraries": ["all"],
                          "config": {"host": url, "apikey": "emby-test-api-key-0000"}}]);
    let runtime = h.state.mediaserver(&h.service).await;
    let runtime = runtime.unwrap_or_else(|error| panic!("{}", error.message));
    runtime.reload(servers).await;
    assert_eq!(runtime.module().get_instances().len(), 1);
    let event = json!({
        "Event": "playback.start", "User": {"Name": "小明"},
        "Item": {"Type": "Movie", "Name": "甲", "Id": "9", "Path": "/media/甲.mkv", "ProductionYear": 2020},
        "Session": {"RemoteEndPoint": "10.0.0.1", "DeviceName": "电视", "Client": "Emby"},
    });
    let form: String =
        mp_http::Url::parse_with_params("http://form/", [("data", event.to_string())])
            .unwrap()
            .query()
            .unwrap()
            .to_owned();
    let post = async |source: &str| {
        let query = format!("token={TOKEN}&source={source}");
        let request = json!({"method": "POST", "path": "/webhook/", "query": query,
                             "content_type": "application/x-www-form-urlencoded", "body": form});
        assert_eq!(h.send(&request).await.0, StatusCode::OK);
        h.settle().await;
        h.take_events()
    };
    assert_eq!(post("%E5%88%AB%E5%A4%84").await, []);
    let events = post("%E5%AE%B6%E9%87%8C").await;
    assert_eq!(events.len(), 1, "{events:?}");
    let (name, data) = &events[0];
    assert_eq!(name, "WebhookMessage");
    assert_eq!(data["event"], "playback.start");
    assert_eq!(data["channel"], "emby");
    assert_eq!(data["server_name"], "家里");
    assert_eq!(data["user_name"], "小明");
    assert!(!data.to_string().contains(TOKEN));
    assert!(!data.to_string().contains("emby-test-api-key-0000"));
}
