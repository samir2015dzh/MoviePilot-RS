//! 用户管理与渠道授权接口（工单 #86）。
//!
//! `contracts/user/api.json` 由 `scripts/export_user_contract.py` 在 Python 版上导出：每个场景依次执行接口请求、授权服务
//! 调用与准备数据的 SQL，逐步比较结果、私发的消息与各数据表。另外验证提权与越权、最后一个超级管理员的并发保护、令牌
//! 失效、头像限制与脱敏。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

// 每个用例按使用顺序串起一整段流程，拆开反而要重复建库。
#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod database;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use database::TestDb;
use http_body_util::BodyExt;
use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use mp_api::{AppState, Health, messaging};
use mp_auth::password::{get_password_hash, verify_password};
use mp_auth::service::AuthService;
use mp_auth::store::UserRecord;
use mp_auth::token::{TokenClaims, create_access_token, unix_now};
use mp_authorization::{
    AuthorizationError, ChannelAuthorization, Member, MemberChange, Principal, rules,
};
use mp_config::{Environment, Settings};
use mp_message::{Message, MessageDeps, MessageService, RenderContext};
use mp_runtime::clock::ManualClock;
use mp_runtime::event::{EventBus, EventHandler, EventType};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";
const NEW_PASSWORD: &str = "Chang3d-password";
const GIF: &str = "R0lGODlhAQABAIAAAP///wAAACH5BAAAAAAALAAAAAABAAEAAAICRAEAOw==";
const SEED_HASH: &str = "seed-hash";
const SECTIONS: [(&str, &str); 6] = [
    (
        "users",
        "SELECT id, name, account_type, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret, \
         permissions, settings, notification_identity FROM \"user\" ORDER BY id",
    ),
    (
        "userconfig",
        "SELECT username, key, value FROM userconfig ORDER BY username, key",
    ),
    (
        "members",
        "SELECT id, notification_id, channel, sender_id, display_name, status, role, scopes, user_id, user_identity, \
         linked_user_id, created_at, updated_at, origin, reviewed_by FROM channelauthorization \
         ORDER BY created_at, sender_id",
    ),
    (
        "bindings",
        "SELECT user_id, user_identity, expires_at, length(id) AS digest FROM channelbinding ORDER BY user_id",
    ),
    (
        "subscribes",
        "SELECT id, username, identity_key FROM subscribe ORDER BY id",
    ),
    (
        "histories",
        "SELECT 'subscribe' AS kind, id, username FROM subscribehistory UNION ALL \
         SELECT 'download', id, username FROM downloadhistory ORDER BY kind, id",
    ),
];

fn contract(name: &str) -> Value {
    let path = format!(
        "{}/../../contracts/user/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("应当是文本：{value}"))
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 本测试程序的全部日志，用于核对没有写出凭据。
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<String>>);

impl tracing::field::Visit for Captured {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        let _ = write!(self.0.lock().unwrap(), "{field}={value:?} ");
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        event.record(&mut self.clone());
    }
}

fn logs() -> &'static Captured {
    static LOGS: OnceLock<Captured> = OnceLock::new();
    LOGS.get_or_init(|| {
        use tracing_subscriber::layer::SubscriberExt;
        let captured = Captured::default();
        let subscriber = tracing_subscriber::registry().with(captured.clone());
        let _ = tracing::subscriber::set_global_default(subscriber);
        captured
    })
}

struct Harness {
    app: Router,
    state: AppState,
    service: Arc<AuthService>,
    messages: MessageService,
    pool: PgPool,
    clock: Arc<ManualClock>,
    start: Timestamp,
    notices: Arc<Mutex<Vec<Value>>>,
    _temp: TempDir,
    _db: TestDb,
}

impl Harness {
    async fn new(label: &str) -> Self {
        logs();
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
        let clients = messaging::client_deps(&state, &service)
            .await
            .unwrap_or_else(|error| panic!("{}", error.message));
        let notices = Arc::new(Mutex::new(Vec::new()));
        let bus = EventBus::new();
        let recorded = Arc::clone(&notices);
        let listener = EventHandler::blocking("test.notice.recorder", move |event| {
            recorded.lock().unwrap().push(event.event_data.clone());
            Ok(())
        });
        bus.add_listener(EventType::NoticeMessage, listener, None);
        bus.start();
        let start = Timestamp::from_second(1_772_716_029).unwrap();
        let clock = Arc::new(ManualClock::new(start));
        let messages = MessageService::new(MessageDeps {
            pool: pool.clone(),
            clock: clock.clone(),
            tz: TimeZone::get("Asia/Shanghai").unwrap(),
            superuser: "admin".into(),
            bus: Some(bus),
            hostname: "host".into(),
            clients,
        });
        messages.start().await.unwrap();
        state.set_messages(&service, messages.clone());
        state.set_channel_authorization(ChannelAuthorization::new(pool.clone(), clock.clone()));
        Self {
            app: mp_api::router(state.clone()),
            state,
            service,
            messages,
            pool,
            clock,
            start,
            notices,
            _temp: temp,
            _db: db,
        }
    }

    /// 清空数据表，写入契约场景的账号与渠道。
    async fn reset(&self, users: &[Value], channels: &Value) {
        self.execute(
            "TRUNCATE \"user\", userconfig, systemconfig, channelauthorization, channelbinding, subscribe, \
             subscribehistory, downloadhistory, message RESTART IDENTITY CASCADE",
        )
        .await;
        for user in users {
            sqlx::query(
                "INSERT INTO \"user\" (id, name, account_type, email, hashed_password, is_active, is_superuser, avatar, \
                 is_otp, permissions, settings, notification_identity) OVERRIDING SYSTEM VALUE \
                 SELECT id, name, account_type, email, $2, is_active, is_superuser, avatar, is_otp, permissions, \
                 settings, 'identity-' || id FROM json_populate_record(NULL::\"user\", $1::json)",
            )
            .bind(user.to_string())
            .bind(SEED_HASH)
            .execute(&self.pool)
            .await
            .unwrap();
        }
        self.execute("SELECT setval(pg_get_serial_sequence('\"user\"', 'id'), 10)")
            .await;
        self.execute("INSERT INTO systemconfig (key) VALUES ('Notifications')")
            .await;
        self.set_channels(channels).await;
        self.clock.set(self.start);
    }

    /// 契约里的账号（编号 1 管理员、2 管理权限、3 普通、4 停用的管理员），密码为 [`PASSWORD`]。
    async fn seeded(label: &str) -> Self {
        let harness = Self::new(label).await;
        let contract = contract("api");
        let scenario = &contract["scenarios"][0];
        harness
            .reset(list(&scenario["users"]), &scenario["channels"])
            .await;
        sqlx::query("UPDATE \"user\" SET hashed_password = $1")
            .bind(get_password_hash(PASSWORD).unwrap())
            .execute(&harness.pool)
            .await
            .unwrap();
        harness
    }

    async fn execute(&self, sql: &str) {
        sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
            .execute(&self.pool)
            .await
            .unwrap_or_else(|error| panic!("{sql}：{error}"));
    }

    async fn set_channels(&self, channels: &Value) {
        sqlx::query("UPDATE systemconfig SET value = $1::json WHERE key = 'Notifications'")
            .bind(channels.to_string())
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn rows(&self, sql: &str) -> Vec<Value> {
        let sql = format!("SELECT row_to_json(t)::text FROM ({sql}) t");
        let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(sql))
            .fetch_all(&self.pool)
            .await
            .unwrap();
        rows.iter()
            .map(|row| serde_json::from_str(row).unwrap())
            .collect()
    }

    async fn user(&self, id: i64) -> Option<UserRecord> {
        mp_auth::store::user_by_id(&self.pool, id).await.unwrap()
    }

    fn authorization(&self) -> Arc<ChannelAuthorization> {
        self.state
            .channel_authorization()
            .unwrap_or_else(|error| panic!("{}", error.message))
    }

    /// 登录令牌；另返回同一次登录的资源令牌。
    async fn tokens(&self, id: i64) -> (String, String) {
        let user = self.user(id).await.expect("账号不存在");
        let (body, level) = self.service.token_response(&user).unwrap();
        let payload = self.service.login_payload(&user, level);
        let cookie = self.service.resource_cookie(None, &payload, false).unwrap();
        let resource = cookie.split_once('=').unwrap().1;
        (
            text(&body["access_token"]).to_owned(),
            resource.split(';').next().unwrap().to_owned(),
        )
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

    /// 以账号 `user` 的当前身份发送契约格式的请求。
    async fn send(&self, request: &Value) -> (StatusCode, Value) {
        let (token, _) = self.tokens(request["user"].as_i64().unwrap()).await;
        self.send_with(&token, request).await
    }

    async fn send_with(&self, token: &str, request: &Value) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(text(&request["method"]))
            .uri(format!("/api/v1{}", text(&request["path"])))
            .header("authorization", format!("Bearer {token}"));
        let mut body = Vec::new();
        if let Some(file) = request.get("file") {
            use std::fmt::Write as _;
            const BOUNDARY: &str = "contract-boundary";
            builder = builder.header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            );
            let mut head = format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{}\"",
                text(&file["field"])
            );
            if let Some(name) = file["name"].as_str() {
                let _ = write!(head, "; filename=\"{name}\"");
            }
            if let Some(kind) = file["type"].as_str() {
                let _ = write!(head, "\r\nContent-Type: {kind}");
            }
            head.push_str("\r\n\r\n");
            body = head.into_bytes();
            body.extend(STANDARD.decode(text(&file["content"])).unwrap());
            body.extend(format!("\r\n--{BOUNDARY}--\r\n").into_bytes());
        } else if let Some(raw) = request.get("raw") {
            builder = builder.header("content-type", "application/json");
            body = text(raw).as_bytes().to_vec();
        } else if let Some(value) = request.get("body") {
            builder = builder.header("content-type", "application/json");
            body = value.to_string().into_bytes();
        }
        self.request(builder.body(Body::from(body)).unwrap()).await
    }

    async fn ok(&self, request: Value) -> Value {
        let (status, reply) = self.send(&request).await;
        assert_eq!(status, StatusCode::OK, "{request} {reply}");
        assert_eq!(reply["success"], true, "{request} {reply}");
        reply["data"].clone()
    }

    /// 令牌对应的登录与资源身份是否都仍然有效；两者必须一致。
    async fn alive(&self, tokens: &(String, String)) -> bool {
        let current = json!({"method": "GET", "path": "/user/current"});
        let status = self.send_with(&tokens.0, &current).await.0;
        let resource = self.service.verify_resource_token(Some(&tokens.1)).await;
        assert_eq!(status == StatusCode::OK, resource.is_ok(), "{status}");
        if status != StatusCode::OK {
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        resource.is_ok()
    }

    /// 等到收到 `count` 条广播，取出全部。
    async fn take_notices(&self, count: usize) -> Vec<Value> {
        for _ in 0..500 {
            if self.notices.lock().unwrap().len() >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        std::mem::take(&mut *self.notices.lock().unwrap())
    }
}

// ---------------------------------------------------------------------------
// 契约回放
// ---------------------------------------------------------------------------

/// 契约占位符与本次运行实际取值的对应。
#[derive(Default)]
struct Names {
    ids: HashMap<String, String>,
    codes: Vec<String>,
}

impl Names {
    /// `expected` 里的 `<id-N>`、`<code-N>` 与实际文本对应；同一编号处处是同一个值，不同编号的值不同。
    fn same_text(&mut self, expected: &str, actual: &str) -> bool {
        // Python 上传头像固定标为 image/ico，这里保存真实类型。
        if let Some(content) = expected.strip_prefix("data:image/ico;base64,") {
            let actual = actual.strip_prefix("data:image/").unwrap_or_default();
            return actual
                .split_once(";base64,")
                .is_some_and(|(kind, same)| ["png", "gif"].contains(&kind) && same == content);
        }
        let Some(start) = expected.find("<id-").or_else(|| expected.find("<code-")) else {
            return expected == actual;
        };
        let (prefix, rest) = expected.split_at(start);
        let (label, rest) = rest.split_once('>').unwrap();
        let Some(actual) = actual.strip_prefix(prefix) else {
            return false;
        };
        let value = if let Some(index) = label.strip_prefix("<code-") {
            let index: usize = index.parse().unwrap();
            self.codes.get(index - 1).cloned().unwrap_or_default()
        } else {
            let Some(value) = actual.get(..32) else {
                return false;
            };
            if !value.bytes().all(|byte| byte.is_ascii_hexdigit())
                || self
                    .ids
                    .iter()
                    .any(|(known, other)| known != label && other == value)
            {
                return false;
            }
            self.ids
                .entry(label.to_owned())
                .or_insert_with(|| value.to_owned())
                .clone()
        };
        !value.is_empty()
            && actual
                .strip_prefix(value.as_str())
                .is_some_and(|actual| self.same_text(rest, actual))
    }

    fn same(&mut self, expected: &Value, actual: &Value) -> bool {
        match (expected, actual) {
            (Value::String(expected), Value::String(actual)) => self.same_text(expected, actual),
            (Value::Number(expected), Value::Number(actual)) => {
                expected == actual || expected.as_f64() == actual.as_f64()
            }
            (Value::Array(expected), Value::Array(actual)) => {
                expected.len() == actual.len()
                    && expected.iter().zip(actual).all(|(e, a)| self.same(e, a))
            }
            (Value::Object(expected), Value::Object(actual)) => {
                expected.len() == actual.len()
                    && expected
                        .iter()
                        .all(|(key, e)| actual.get(key).is_some_and(|a| self.same(e, a)))
            }
            _ => expected == actual,
        }
    }
}

/// 替换参数里的 `{member:实例/发送者}`、`{user:实例/发送者}` 与 `{code:序号}`。
async fn resolve(harness: &Harness, names: &Names, value: &Value) -> Value {
    match value {
        Value::String(raw) => {
            let Some((prefix, rest)) = raw.split_once('{') else {
                return value.clone();
            };
            let Some(((kind, target), suffix)) = rest
                .split_once('}')
                .and_then(|(name, suffix)| Some((name.split_once(':')?, suffix)))
            else {
                return value.clone();
            };
            if kind == "code" {
                return json!(names.codes[target.parse::<usize>().unwrap() - 1]);
            }
            let (notification, sender) = target.split_once('/').unwrap();
            let rows = harness
                .rows(&format!(
                    "SELECT id, user_id FROM channelauthorization WHERE notification_id = '{notification}' \
                     AND sender_id = '{sender}'"
                ))
                .await;
            let found = &rows[0][if kind == "member" { "id" } else { "user_id" }];
            if prefix.is_empty() && suffix.is_empty() {
                return found.clone();
            }
            let found = found.as_str().map_or(found.to_string(), str::to_owned);
            json!(format!("{prefix}{found}{suffix}"))
        }
        Value::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                out.push(Box::pin(resolve(harness, names, item)).await);
            }
            Value::Array(out)
        }
        Value::Object(fields) => {
            let mut out = Map::new();
            for (key, item) in fields {
                out.insert(key.clone(), Box::pin(resolve(harness, names, item)).await);
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

fn member_json(member: &Member) -> Value {
    json!({
        "id": member.id, "notification_id": member.notification_id, "channel": member.channel,
        "sender_id": member.sender_id, "display_name": member.display_name, "status": member.status,
        "role": member.role, "scopes": member.scopes, "user_id": member.user_id,
        "user_identity": member.user_identity, "linked_user_id": member.linked_user_id,
        "created_at": member.created_at, "updated_at": member.updated_at, "origin": member.origin,
        "reviewed_by": member.reviewed_by,
    })
}

fn principal_json(principal: &Principal) -> Value {
    let user = &principal.user;
    assert!(user.hashed_password.is_none() && user.otp_secret.is_none());
    json!({
        "id": user.id, "name": user.name, "account_type": user.account_type, "email": user.email,
        "is_active": user.is_active, "is_superuser": user.is_superuser, "avatar": user.avatar,
        "is_otp": user.is_otp, "permissions": user.permissions, "settings": user.settings,
        "notification_identity": user.notification_identity, "authorization_id": principal.member_id,
    })
}

fn change(value: &Value) -> MemberChange {
    MemberChange {
        status: text(&value["status"]).to_owned(),
        role: text(&value["role"]).to_owned(),
        scopes: list(&value["scopes"])
            .iter()
            .map(|scope| text(scope).to_owned())
            .collect(),
    }
}

/// 执行一次授权服务调用，结果写成契约格式。
async fn call(harness: &Harness, op: &str, args: &[Value]) -> Value {
    let service = harness.authorization();
    let arg = |index: usize| args.get(index).and_then(Value::as_str).unwrap_or_default();
    let capability = |index: usize| args.get(index).and_then(Value::as_str);
    let result = match op {
        "request" => service
            .request(arg(0), arg(1), arg(2), arg(3))
            .await
            .map(|member| member_json(&member)),
        "bind" => service
            .bind(arg(0), arg(1), arg(2), arg(3), arg(4))
            .await
            .map(|member| member_json(&member)),
        "update" => service
            .update(arg(0), &change(&args[1]), args[2].as_i64().unwrap())
            .await
            .map(|member| member_json(&member)),
        "find" => service
            .find(arg(0), arg(1), arg(2))
            .await
            .map(|found| found.map_or(Value::Null, |member| member_json(&member))),
        "principal" => service
            .principal(arg(0), capability(1))
            .await
            .map(|principal| principal_json(&principal)),
        "resolve" => service
            .resolve(arg(0), arg(1), arg(2), capability(3))
            .await
            .map(|principal| principal_json(&principal)),
        "authorize_operation" => service
            .authorize_operation(arg(0), arg(1))
            .await
            .map(|principal| principal_json(&principal)),
        "is_admin" => Ok(json!(
            service.is_admin(arg(0), arg(1), arg(2)).await.unwrap()
        )),
        "delivery" => Ok(json!(service.delivery(arg(0)).await.unwrap())),
        "memory_owner" => service
            .memory_owner(arg(0), arg(1), arg(2))
            .await
            .map(Value::from),
        "create_binding" => service
            .create_binding(args[0].as_i64().unwrap())
            .await
            .map(|binding| json!([binding.code, binding.expires_at])),
        _ => panic!("未知操作 {op}"),
    };
    match result {
        Ok(value) => json!({ "value": value }),
        Err(AuthorizationError::Denied(message)) => {
            json!({"error": "PermissionError", "message": message})
        }
        Err(AuthorizationError::Invalid(message)) => {
            json!({"error": "ValueError", "message": message})
        }
        Err(error) => panic!("{op}：{error}"),
    }
}

/// 读取一个数据表；密码哈希换成校验通过的原文。
async fn section(
    harness: &Harness,
    name: &str,
    sql: &str,
    password: Option<&str>,
    known: &mut HashMap<String, String>,
) -> Value {
    let mut rows = harness.rows(sql).await;
    if name == "users" {
        for row in &mut rows {
            let row = row.as_object_mut().unwrap();
            let hashed = row.shift_remove("hashed_password").unwrap();
            let label = hashed.as_str().map(|hashed| {
                known
                    .entry(hashed.to_owned())
                    .or_insert_with(|| {
                        let same = password.is_some_and(|plain| verify_password(plain, hashed));
                        if same { password.unwrap() } else { "?" }.to_owned()
                    })
                    .clone()
            });
            row.insert("password".to_owned(), json!(label));
        }
    }
    Value::Array(rows)
}

/// 重算过的订阅身份键按官方版的算法核对，契约里是旧算法（工单 #120）；种子写的 `key-…` 仍与契约比较。
async fn official_identities(harness: &Harness, expected: &mut Value, actual: &mut Value) {
    let rows = harness
        .rows(
            "SELECT owner_identity, username, type, media_source, media_id, season, episode_group, \
             music_type FROM subscribe ORDER BY id",
        )
        .await;
    let (expected, actual) = (
        expected.as_array_mut().unwrap(),
        actual.as_array_mut().unwrap(),
    );
    for ((expected, actual), row) in expected.iter_mut().zip(actual).zip(&rows) {
        let old = &mut expected["identity_key"];
        if old.as_str().is_none_or(|key| key.starts_with("key-")) {
            continue;
        }
        let official = mp_subscribe::repository::identity_key(row.as_object().unwrap());
        assert_eq!(actual["identity_key"], json!(official), "{row}");
        *old = json!(official);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replies_match_python() {
    let contract = contract("api");
    let harness = Harness::new("user_http").await;
    let mut failures = Vec::new();
    let (mut requests, mut calls) = (0, 0);
    let mut known = HashMap::from([(SEED_HASH.to_owned(), "seed".to_owned())]);
    for scenario in list(&contract["scenarios"]) {
        harness
            .reset(list(&scenario["users"]), &scenario["channels"])
            .await;
        let mut names = Names::default();
        let mut state: HashMap<&str, Value> = HashMap::new();
        for (index, step) in list(&scenario["steps"]).iter().enumerate() {
            harness.clock.advance(SignedDuration::from_secs(1));
            let mut password = None;
            let mut result = None;
            if let Some(request) = step.get("http") {
                requests += 1;
                let request = resolve(&harness, &names, request).await;
                password = request["body"]["password"].as_str().map(str::to_owned);
                let (status, reply) = harness.send(&request).await;
                names
                    .codes
                    .extend(reply["data"]["code"].as_str().map(str::to_owned));
                result = Some(json!({"status": status.as_u16(), "json": reply}));
            } else if let Some(invocation) = step.get("call") {
                calls += 1;
                let args = resolve(&harness, &names, &invocation["args"]).await;
                let op = text(&invocation["op"]);
                let value = call(&harness, op, list(&args)).await;
                if op == "create_binding" {
                    names
                        .codes
                        .extend(value["value"][0].as_str().map(str::to_owned));
                }
                result = Some(value);
            } else if let Some(sql) = step.get("sql") {
                harness.execute(text(sql)).await;
            } else if let Some(seconds) = step.get("advance") {
                let seconds = SignedDuration::from_secs_f64(seconds.as_f64().unwrap());
                harness.clock.advance(seconds);
            } else if let Some(channels) = step.get("channels") {
                harness.set_channels(channels).await;
            }
            let mut problem = |what: &str, expected: &Value, actual: &Value| {
                failures.push(format!(
                    "[{} #{index}] {what}\n  步骤 {}\n  Python {expected}\n  Rust   {actual}",
                    text(&scenario["name"]),
                    step.get("http")
                        .or(step.get("call"))
                        .unwrap_or(&Value::Null)
                ));
            };
            if let Some(actual) = result
                && !names.same(&step["result"], &actual)
            {
                problem("结果", &step["result"], &actual);
            }
            let expected = list(&step["sent"]);
            let sent = harness.take_notices(expected.len()).await;
            let matched = expected.len() == sent.len()
                && expected.iter().zip(&sent).all(|(expected, sent)| {
                    [
                        "channel",
                        "source",
                        "userid",
                        "title",
                        "text",
                        "private_delivery",
                    ]
                    .iter()
                    .all(|field| expected[field] == sent[field])
                });
            if !matched {
                problem("私发", &step["sent"], &json!(sent));
            }
            for (name, sql) in SECTIONS {
                if let Some(changed) = step["changes"].get(name) {
                    state.insert(name, changed.clone());
                }
                let mut actual =
                    section(&harness, name, sql, password.as_deref(), &mut known).await;
                let mut expected = state[name].clone();
                if name == "subscribes" {
                    official_identities(&harness, &mut expected, &mut actual).await;
                }
                if !names.same(&expected, &actual) {
                    problem(name, &expected, &actual);
                }
            }
        }
    }
    // 审批结果只私发，不写消息历史（`save_history=False`）。
    assert!(harness.rows("SELECT id FROM message").await.is_empty());
    assert_eq!(json!(requests), contract["meta"]["requests"]);
    assert_eq!(json!(calls), contract["meta"]["calls"]);
    assert!(
        failures.is_empty(),
        "{} 处不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// 能力、渠道与操作清单同 Python。
#[test]
fn rules_match_python() {
    let schema = contract("schema");
    assert_eq!(json!(rules::SCOPES), schema["scopes"]);
    let channels: Map<String, Value> = rules::CHANNELS
        .iter()
        .map(|(kind, name, _)| ((*kind).to_owned(), json!(name)))
        .collect();
    assert_eq!(Value::Object(channels), schema["channels"]);
    let scoped = schema["operation_scopes"].as_object().unwrap();
    for (operation, scope) in scoped {
        assert_eq!(rules::operation_scope(operation), scope.as_str());
    }
    for operation in list(&schema["public_operations"]) {
        assert!(rules::is_public_operation(text(operation)), "{operation}");
        assert_eq!(rules::operation_scope(text(operation)), None);
    }
    let source = include_str!("../../mp-authorization/src/rules.rs");
    let listed = source.matches('"').count() / 2;
    // 清单里没有多余的操作：能力 3 + 4、状态 3、角色 2、渠道 3 × 3、映射结果 3。
    let public = list(&schema["public_operations"]).len();
    assert_eq!(listed, 3 + 4 + 3 + 2 + 9 + 3 + scoped.len() + public);
}

// ---------------------------------------------------------------------------
// 权限
// ---------------------------------------------------------------------------

/// 普通用户与只有管理权限的用户都不能改别人的资料、头像或配置，也不能给自己提权。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn users_cannot_elevate_or_touch_others() {
    let h = Harness::seeded("user_elevate").await;
    let users = "SELECT id, name, is_active, is_superuser, permissions, avatar, settings, email FROM \"user\" ORDER BY id";
    let before = h.rows(users).await;
    let config = "SELECT key, value FROM systemconfig ORDER BY key";
    let system = h.rows(config).await;
    let file = json!({"field": "file", "name": "a.gif", "type": "image/gif", "content": GIF});
    for user in [2, 3] {
        for request in [
            json!({"method": "GET", "path": "/user/"}),
            json!({"method": "GET", "path": "/user/admin"}),
            json!({"method": "POST", "path": "/user/", "body": {"name": "evil", "is_superuser": true}}),
            json!({"method": "PUT", "path": "/user/", "body": {"id": user, "name": "me", "is_superuser": true}}),
            json!({"method": "PUT", "path": "/user/", "body": {"id": 1, "name": "admin", "is_active": false}}),
            json!({"method": "DELETE", "path": "/user/id/1"}),
            json!({"method": "DELETE", "path": "/user/name/admin"}),
            json!({"method": "POST", "path": "/user/avatar/1", "file": file}),
            json!({"method": "GET", "path": "/authorization/"}),
            json!({"method": "PUT", "path": "/authorization/any", "body": {"status": "approved", "role": "admin"}}),
            json!({"method": "POST", "path": "/authorization/", "body": {"notification_id": "tg-a", "sender_id": "9", "status": "approved"}}),
        ] {
            let mut request = request;
            request["user"] = json!(user);
            let (status, reply) = h.send(&request).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{request} {reply}");
        }
        for field in [
            "is_superuser",
            "is_active",
            "is_otp",
            "permissions",
            "name",
            "id",
            "account_type",
            "hashed_password",
            "otp_secret",
            "notification_identity",
        ] {
            let mut body = json!({"email": "changed@example.com"});
            body[field] = json!(1);
            let request =
                json!({"user": user, "method": "PUT", "path": "/user/current", "body": body});
            let (status, reply) = h.send(&request).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field} {reply}");
            assert_eq!(reply["data"][0]["error_type"], "extra_forbidden", "{field}");
        }
    }
    assert_eq!(h.rows(users).await, before);

    // 个人设置与个人配置里的同名键只是本人的数据，不会成为权限或系统配置。
    let settings = json!({"is_superuser": true, "permissions": {"admin": true, "manage": true}});
    h.ok(json!({"user": 3, "method": "PUT", "path": "/user/current", "body": {"settings": settings}}))
        .await;
    for key in [
        "Notifications",
        "Downloaders",
        "UserPermissions",
        "is_superuser",
        "permissions",
        "SUPERUSER",
    ] {
        let path = format!("/user/config/{key}");
        h.ok(json!({"user": 3, "method": "POST", "path": path, "body": [{"id": "x", "enabled": true}]}))
            .await;
        for other in [1, 2] {
            let data = h
                .ok(json!({"user": other, "method": "GET", "path": path}))
                .await;
            assert_eq!(data["value"], Value::Null, "{key}");
        }
    }
    assert_eq!(h.rows(config).await, system);
    let user = h.user(3).await.unwrap();
    assert!(!user.is_superuser);
    assert_eq!(user.permissions, Some(json!({"search": true})));
    let (status, _) = h
        .send(&json!({"user": 3, "method": "GET", "path": "/user/"}))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// 两个管理员同时停用、降级或删除对方，或同时处理自己：始终留下一个可用的超级管理员。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_changes_keep_one_superuser() {
    let h = Harness::seeded("user_last").await;
    let demote = |id: i64| json!({"method": "PUT", "path": "/user/", "body": {"id": id, "name": format!("admin{id}")}});
    let disable = |id: i64| {
        json!({"method": "PUT", "path": "/user/",
            "body": {"id": id, "name": format!("admin{id}"), "is_superuser": true, "is_active": false}})
    };
    let remove = |id: i64| json!({"method": "DELETE", "path": format!("/user/id/{id}")});
    let by_name = |id: i64| json!({"method": "DELETE", "path": format!("/user/name/admin{id}")});
    let actions: [&dyn Fn(i64) -> Value; 4] = [&demote, &disable, &remove, &by_name];
    for (first, second) in (0..4).flat_map(|a| (a..4).map(move |b| (a, b))) {
        for crossed in [true, false] {
            h.execute(
                "DELETE FROM \"user\"; \
                 INSERT INTO \"user\" (id, name, account_type, hashed_password, is_active, is_superuser, is_otp, \
                 permissions, notification_identity) OVERRIDING SYSTEM VALUE \
                 SELECT n, 'admin' || n, 'local', '', TRUE, TRUE, FALSE, '{}', 'identity-' || n \
                 FROM generate_series(1, 2) n",
            )
            .await;
            let (one, two) = (h.tokens(1).await.0, h.tokens(2).await.0);
            let targets = if crossed { (2, 1) } else { (1, 2) };
            let (left, right) = (actions[first](targets.0), actions[second](targets.1));
            let (left, right) = tokio::join!(h.send_with(&one, &left), h.send_with(&two, &right));
            let done = [&left, &right]
                .iter()
                .filter(|(_, reply)| reply["success"] == true)
                .count();
            // 先完成的一方让另一方失去权限或成为最后一个，不会两边都成功。
            assert_eq!(done, 1, "{first} {second} {left:?} {right:?}");
            let left: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM \"user\" WHERE is_active AND is_superuser",
            )
            .fetch_one(&h.pool)
            .await
            .unwrap();
            assert_eq!(left, 1);
        }
    }
}

// ---------------------------------------------------------------------------
// 令牌
// ---------------------------------------------------------------------------

/// 改密码、停用、降级、改名、删除与删除后重建都让此前签发的登录令牌与资源令牌立即失效；改资料不影响。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn issued_tokens_end_with_the_change() {
    let h = Harness::seeded("user_tokens").await;
    let admin = |body: Value| json!({"user": 1, "method": "PUT", "path": "/user/", "body": body});
    let own =
        |body: Value| json!({"user": 3, "method": "PUT", "path": "/user/current", "body": body});

    let first = h.tokens(3).await;
    assert!(h.alive(&first).await);
    h.ok(own(
        json!({"email": "new@example.com", "settings": {}, "password": ""}),
    ))
    .await;
    h.ok(admin(
        json!({"id": 3, "name": "user", "permissions": {"manage": true}}),
    ))
    .await;
    assert!(h.alive(&first).await, "改资料与权限不应退出登录");

    h.ok(own(json!({"password": NEW_PASSWORD}))).await;
    assert!(!h.alive(&first).await, "本人改密码");
    let second = h.tokens(3).await;
    assert!(h.alive(&second).await);
    h.ok(admin(
        json!({"id": 3, "name": "user", "password": NEW_PASSWORD}),
    ))
    .await;
    assert!(!h.alive(&second).await, "管理员重设密码，即使内容相同");

    let third = h.tokens(3).await;
    h.ok(admin(
        json!({"id": 3, "name": "user", "is_superuser": true}),
    ))
    .await;
    assert!(!h.alive(&third).await, "升为管理员");
    let elevated = h.tokens(3).await;
    h.ok(admin(json!({"id": 3, "name": "user"}))).await;
    assert!(!h.alive(&elevated).await, "降级");
    let named = h.tokens(3).await;
    h.ok(admin(json!({"id": 3, "name": "renamed"}))).await;
    assert!(!h.alive(&named).await, "改名");
    let active = h.tokens(3).await;
    h.ok(admin(
        json!({"id": 3, "name": "renamed", "is_active": false}),
    ))
    .await;
    assert!(!h.alive(&active).await, "停用");
    h.ok(admin(json!({"id": 3, "name": "renamed"}))).await;
    let last = h.tokens(3).await;
    assert!(h.alive(&last).await);
    h.ok(json!({"user": 1, "method": "DELETE", "path": "/user/id/3"}))
        .await;
    assert!(!h.alive(&last).await, "删除");
    // 同编号、同名重建的账号不继承旧令牌。
    h.execute(
        "INSERT INTO \"user\" (id, name, account_type, is_active, is_superuser, is_otp, notification_identity) \
         OVERRIDING SYSTEM VALUE VALUES (3, 'renamed', 'local', TRUE, FALSE, FALSE, 'another')",
    )
    .await;
    assert!(!h.alive(&last).await, "重建");

    // 没有凭据指纹（Python 版签发）或指纹不对的令牌都不接受。
    let user = h.user(1).await.unwrap();
    let current = json!({"method": "GET", "path": "/user/current"});
    for (credential, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(String::new()), StatusCode::UNAUTHORIZED),
        (Some("x".repeat(22)), StatusCode::UNAUTHORIZED),
        (Some(h.service.credential(&user)), StatusCode::OK),
    ] {
        let claims = TokenClaims {
            credential,
            ..TokenClaims::new(1, "admin", true, 1)
        };
        let token = create_access_token(&h.service.token_config(), &claims, unix_now()).unwrap();
        assert_eq!(h.send_with(&token, &current).await.0, expected);
    }
}

/// 改密码后浏览器带着的旧资源 Cookie 会换新；已打开的系统消息流随之结束。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resource_cookie_and_streams_follow_the_password() {
    let h = Harness::seeded("user_stream").await;
    let (_, resource) = h.tokens(1).await;
    let name = h.service.cookie_name();
    let request = Request::get("/api/v1/system/message")
        .header("cookie", format!("{name}={resource}"))
        .body(Body::empty())
        .unwrap();
    let mut stream = h.app.clone().oneshot(request).await.unwrap().into_body();
    assert!(stream.frame().await.unwrap().is_ok());
    h.ok(json!({"user": 1, "method": "PUT", "path": "/user/current", "body": {"password": NEW_PASSWORD}}))
        .await;
    let ended = tokio::time::timeout(Duration::from_mins(1), stream.frame())
        .await
        .expect("改密码后消息流应当结束");
    assert!(ended.is_none());

    let user = h.user(1).await.unwrap();
    let payload = h.service.login_payload(&user, 1);
    let renewed = h
        .service
        .resource_cookie(Some(&resource), &payload, false)
        .expect("旧资源令牌不能沿用");
    let renewed = renewed
        .split_once('=')
        .unwrap()
        .1
        .split(';')
        .next()
        .unwrap();
    assert!(h.service.verify_resource_token(Some(renewed)).await.is_ok());
    assert!(
        h.service
            .resource_cookie(Some(renewed), &payload, false)
            .is_none(),
        "有效的资源令牌应当沿用"
    );
}

// ---------------------------------------------------------------------------
// 头像与脱敏
// ---------------------------------------------------------------------------

/// 头像按内容识别并限制大小，三个入口规则一致；拒绝时不改动资料。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn avatars_are_checked_by_content() {
    let h = Harness::seeded("user_avatar").await;
    let gif = STANDARD.decode(GIF).unwrap();
    let upload = |content: &[u8], kind: &str| {
        json!({"user": 3, "method": "POST", "path": "/user/avatar/3", "file":
            {"field": "file", "name": "a.png", "type": kind, "content": STANDARD.encode(content)}})
    };
    // 声明的类型不可信，保存真实类型。
    h.ok(upload(&gif, "text/html")).await;
    let saved = format!("data:image/gif;base64,{GIF}");
    assert_eq!(h.user(3).await.unwrap().avatar.as_deref(), Some(&*saved));

    let mut large = gif.clone();
    large.resize(800 * 1024 + 1, 0);
    let mut huge = gif;
    huge.resize(3 * 1024 * 1024, 0);
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg' onload='alert(1)'/>".to_vec();
    for (content, message) in [
        (&large, "头像图片不能超过 800 KB"),
        (&huge, "头像图片不能超过 800 KB"),
        (&svg, "头像仅支持 JPG、PNG、GIF、WEBP 图片"),
        (&Vec::new(), "头像仅支持 JPG、PNG、GIF、WEBP 图片"),
    ] {
        let (status, reply) = h.send(&upload(content, "image/png")).await;
        assert_eq!(
            (status, &reply["message"]),
            (StatusCode::OK, &json!(message))
        );
        assert_eq!(reply["success"], false);
    }
    let url = format!("data:image/png;base64,{}", STANDARD.encode(&svg));
    for avatar in [url.as_str(), "javascript:alert(1)"] {
        let own = json!({"user": 3, "method": "PUT", "path": "/user/current", "body": {"avatar": avatar, "email": "x"}});
        assert_eq!(h.send(&own).await.0, StatusCode::BAD_REQUEST);
        for request in [
            json!({"user": 1, "method": "PUT", "path": "/user/", "body": {"id": 3, "name": "user", "avatar": avatar}}),
            json!({"user": 1, "method": "POST", "path": "/user/", "body": {"name": "other", "avatar": avatar}}),
        ] {
            let (status, reply) = h.send(&request).await;
            assert_eq!((status, &reply["success"]), (StatusCode::OK, &json!(false)));
        }
    }
    let user = h.user(3).await.unwrap();
    assert_eq!(user.avatar.as_deref(), Some(&*saved));
    assert_eq!(user.email.as_deref(), Some("user@example.com"));

    // Python 版保存的旧头像原样提交时保留。
    h.execute("UPDATE \"user\" SET avatar = 'data:image/ico;base64,AAAA' WHERE id = 3")
        .await;
    let body = json!({"avatar": "data:image/ico;base64,AAAA", "email": "kept@example.com"});
    let reply = h
        .ok(json!({"user": 3, "method": "PUT", "path": "/user/current", "body": body}))
        .await;
    assert_eq!(reply["avatar"], "data:image/ico;base64,AAAA");
}

/// 响应、日志与事件里没有密码、哈希、OTP 密钥与关联码；关联码只在生成它的响应里出现一次。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_are_never_exposed() {
    use std::fmt::Write as _;
    const OTP: &str = "OTPSECRETSYNTHETIC";
    const TYPED: &str = "Typed-secret-1";
    let h = Harness::seeded("user_secret").await;
    // 语句文本会进 sqlx 的调试日志，密钥用参数传。
    sqlx::query("UPDATE \"user\" SET otp_secret = $1")
        .bind(OTP)
        .execute(&h.pool)
        .await
        .unwrap();
    let mut replies = String::new();
    let mut requests = vec![
        json!({"user": 1, "method": "POST", "path": "/user/", "body": {"name": "new", "password": TYPED}}),
        json!({"user": 1, "method": "POST", "path": "/user/", "body": {"name": 1, "password": TYPED, "email": [TYPED]}}),
        json!({"user": 1, "method": "PUT", "path": "/user/", "body": {"id": 2, "name": "manager", "password": TYPED}}),
        json!({"user": 1, "method": "PUT", "path": "/user/", "body": {"id": 2, "name": "user", "password": TYPED}}),
        json!({"user": 1, "method": "PUT", "path": "/user/", "body": {"id": "x", "password": TYPED}}),
        json!({"user": 3, "method": "PUT", "path": "/user/current", "body": {"password": TYPED, "extra": TYPED}}),
        json!({"user": 3, "method": "PUT", "path": "/user/current", "body": {"password": TYPED}}),
        json!({"user": 1, "method": "GET", "path": "/user/"}),
        json!({"user": 1, "method": "GET", "path": "/user/new"}),
        json!({"user": 3, "method": "GET", "path": "/user/current"}),
    ];
    let binding = h
        .ok(json!({"user": 3, "method": "POST", "path": "/authorization/binding"}))
        .await;
    let code = text(&binding["code"]).to_owned();
    let service = h.authorization();
    let member = service
        .bind("Telegram", "机器人A", "42", "小明", &code)
        .await
        .unwrap();
    let _ = write!(replies, "{member:?}");
    let reused = service
        .bind("Telegram", "机器人A", "42", "小明", &code)
        .await
        .unwrap_err();
    let _ = write!(replies, "{reused:?} {reused}");
    let approve = json!({"status": "approved"});
    requests.push(json!({"user": 1, "method": "PUT", "path": format!("/authorization/{}", member.id), "body": approve}));
    requests.push(json!({"user": 1, "method": "GET", "path": "/authorization/"}));
    for request in &requests {
        replies.push_str(&h.send(request).await.1.to_string());
    }
    let principal = service.principal(&member.id, None).await.unwrap();
    let _ = write!(replies, "{principal:?} {:?}", h.user(3).await);
    let notices = json!(h.take_notices(1).await).to_string();
    assert!(notices.contains("已授权"), "{notices}");
    let stored = json!(h.rows("SELECT * FROM channelbinding").await).to_string();
    let logged = logs().0.lock().unwrap().clone();
    assert!(logged.contains("渠道成员授权已更新"), "日志没有收集到");
    for secret in [TYPED, PASSWORD, OTP, "$2b$", code.as_str()] {
        for (place, content) in [
            ("响应", &replies),
            ("事件", &notices),
            ("日志", &logged),
            ("关联码表", &stored),
        ] {
            assert!(!content.contains(secret), "{place}里有 {secret}");
        }
    }
    // 生成后还没有使用的关联码，库里也只有摘要。
    let pending = service.create_binding(3).await.unwrap();
    assert!(!format!("{pending:?}").contains(&pending.code));
    let stored = json!(h.rows("SELECT * FROM channelbinding").await).to_string();
    assert!(!stored.contains(&pending.code));
}

// ---------------------------------------------------------------------------
// 联动
// ---------------------------------------------------------------------------

/// 通知按用户名读取个人设置：自助修改后立即按新绑定投递，改名后跟随新用户名，删除后不再投递给本人。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notification_binding_follows_the_account() {
    let h = Harness::seeded("user_notice").await;
    let targets = async |username: &str| {
        let message = Message {
            username: json!(username),
            title: Some("订阅完成".into()),
            mtype: Some("订阅".into()),
            ..Message::default()
        };
        h.messages
            .post_message(message, RenderContext::default())
            .await;
        let notices = h.take_notices(1).await;
        json!(
            notices
                .iter()
                .map(|n| n["targets"].clone())
                .collect::<Vec<_>>()
        )
        .to_string()
    };
    h.execute(
        "INSERT INTO systemconfig (key, value) VALUES ('NotificationSwitchs', '[{\"type\": \"订阅\", \"action\": \"user\"}]')",
    )
    .await;
    assert!(targets("user").await.contains("300"));
    h.ok(json!({"user": 3, "method": "PUT", "path": "/user/current", "body": {"settings": {"telegram_userid": "301"}}}))
        .await;
    assert!(targets("user").await.contains("301"));
    let body = json!({"id": 3, "name": "renamed", "settings": {"telegram_userid": "302"}});
    h.ok(json!({"user": 1, "method": "PUT", "path": "/user/", "body": body}))
        .await;
    assert!(targets("renamed").await.contains("302"));
    h.ok(json!({"user": 1, "method": "DELETE", "path": "/user/name/renamed"}))
        .await;
    assert!(!targets("renamed").await.contains("302"));
}

/// 审批、停用与渠道改动立即影响之后的判断；渠道管理员身份不能用来登录网页管理授权。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reviews_take_effect_immediately() {
    let h = Harness::seeded("user_review").await;
    let service = h.authorization();
    let member = service
        .request("Telegram", "机器人A", "42", "小明")
        .await
        .unwrap();
    let path = format!("/authorization/{}", member.id);
    let review = async |body: Value| {
        h.ok(json!({"user": 1, "method": "PUT", "path": path, "body": body}))
            .await;
        service
            .authorize_operation(&member.id, "subscription.add")
            .await
            .is_ok()
    };
    assert!(service.principal(&member.id, None).await.is_err());
    assert!(review(json!({"status": "approved"})).await);
    assert!(!review(json!({"status": "approved", "scopes": ["search"]})).await);
    assert!(review(json!({"status": "approved", "role": "admin"})).await);
    assert!(service.is_admin("Telegram", "机器人A", "42").await.unwrap());

    // 渠道成员的内部账号不能登录；即使有人签出了它的令牌、又把它改成超级管理员，也不能管理授权或生成关联码。
    h.execute(&format!(
        "UPDATE \"user\" SET is_superuser = TRUE WHERE id = {}",
        member.user_id
    ))
    .await;
    let account = h.user(member.user_id).await.unwrap();
    assert!(h.service.token_response(&account).is_err());
    let claims = h.service.token_claims(&account, 1);
    let forged = create_access_token(&h.service.token_config(), &claims, unix_now()).unwrap();
    for request in [
        json!({"method": "GET", "path": "/authorization/"}),
        json!({"method": "PUT", "path": path, "body": {"status": "approved"}}),
        json!({"method": "POST", "path": "/authorization/binding"}),
    ] {
        let status = h.send_with(&forged, &request).await.0;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{request}");
    }
    assert!(!review(json!({"status": "disabled", "role": "admin"})).await);
    assert!(!service.is_admin("Telegram", "机器人A", "42").await.unwrap());
}
