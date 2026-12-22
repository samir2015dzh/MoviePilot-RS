//! 端到端测试共用的装配：完整路由器、真实数据库、契约里的账号与密钥。

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use http_body_util::BodyExt;
use mp_api::{AppState, Health};
use mp_auth::mcpkey::secret_digest;
use mp_auth::service::AuthService;
use mp_auth::token::unix_now;
use mp_config::{Environment, PyValue, Settings};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use tower::ServiceExt;
use tracing_subscriber::layer::{Context, SubscriberExt as _};

use crate::database::TestDb;

pub const API_KEY: &str = "contract-api-key-0123456789";

pub fn contract() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!("../../../../contracts/mcp/protocol.json")).unwrap()
    })
}

pub fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("应当是文本：{value}"))
}

/// 本进程的全部日志。
#[derive(Clone, Default)]
pub struct Logs(pub Arc<Mutex<String>>);

struct Fields<'a>(&'a mut String);

impl tracing::field::Visit for Fields<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        write!(self.0, "{}={value:?} ", field.name()).unwrap();
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Logs {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut logs = self.0.lock().unwrap();
        event.record(&mut Fields(&mut logs));
        logs.push('\n');
    }
}

pub fn logs() -> &'static Logs {
    static LOGS: OnceLock<Logs> = OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Logs::default();
        let subscriber = tracing_subscriber::registry().with(logs.clone());
        tracing::subscriber::set_global_default(subscriber).unwrap();
        logs
    })
}

/// 契约主体对应的固定合成密钥。
pub fn secret(principal: &str) -> String {
    let id = text(&contract()["principals"][principal]["key_id"]);
    format!("mpm_{id}.{}", "S".repeat(43))
}

/// 请求头、查询串与期望的状态码。
pub type Access<'a> = (&'a [(&'a str, &'a str)], &'a str, u16);

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
}

/// 本测试自己的目录，用完删除。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        Self(std::env::temp_dir().join(format!("mp-api-{label}-{}", std::process::id())))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Harness {
    app: Router,
    pub state: AppState,
    pub service: Arc<AuthService>,
    pub pool: PgPool,
    _db: TestDb,
    _temp: TempDir,
}

impl Harness {
    pub async fn new(label: &str, settings: &[(&str, PyValue)]) -> Self {
        logs();
        let temp = TempDir::new(label);
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let env = Environment::new([
            ("CONFIG_DIR".to_owned(), temp.0.display().to_string()),
            ("MOVIEPILOT_SECRETS_DIR".to_owned(), "false".to_owned()),
        ]);
        let mut values = vec![
            ("API_TOKEN".to_owned(), PyValue::str(API_KEY)),
            ("MCP_KNOWLEDGE_ENABLE".to_owned(), PyValue::Bool(false)),
        ];
        for (name, value) in settings {
            values.push(((*name).to_owned(), value.clone()));
        }
        let settings = Settings::load_with(env, values).unwrap();
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        let harness = Self {
            app: mp_api::router(state.clone()),
            state,
            service,
            pool,
            _db: db,
            _temp: temp,
        };
        harness.seed().await;
        harness
    }

    async fn seed(&self) {
        for user in contract()["users"].as_object().unwrap().values() {
            sqlx::query(
                "INSERT INTO \"user\" (id, name, account_type, is_active, is_superuser, avatar, is_otp, permissions, \
                 settings, hashed_password, notification_identity) OVERRIDING SYSTEM VALUE \
                 SELECT id, name, 'local', is_active, is_superuser, '', FALSE, permissions, '{}', 'seed-hash', \
                 notification_identity FROM json_populate_record(NULL::\"user\", $1::json)",
            )
            .bind(user.to_string())
            .execute(&self.pool)
            .await
            .unwrap();
        }
        for (name, key) in contract()["principals"].as_object().unwrap() {
            if key.is_null() {
                continue;
            }
            let user = &contract()["users"][text(&key["user"])];
            let list = |field: &str| {
                let items = key[field].as_array()?;
                Some(items.iter().map(text).collect::<Vec<_>>().join(","))
            };
            sqlx::query(
                "INSERT INTO mcpapikey (key_id, user_id, owner, name, key_prefix, secret_digest, read_only, scopes, \
                 operations, created_at) VALUES ($1, $2, $3, $4, 'mpm_', $5, $6, $7, $8, $9)",
            )
            .bind(text(&key["key_id"]))
            .bind(i32::try_from(user["id"].as_i64().unwrap()).unwrap())
            .bind(text(&user["notification_identity"]))
            .bind(name)
            .bind(secret_digest(&secret(name)))
            .bind(key["read_only"].as_bool().unwrap())
            .bind(list("scopes"))
            .bind(list("operations"))
            .bind(unix_now() - 100.0)
            .execute(&self.pool)
            .await
            .unwrap();
        }
        for (id, name) in [(1, "admin"), (2, "用户"), (3, "full")] {
            self.execute(&format!(
                "INSERT INTO subscribe (id, name, type, media_source, media_id, season, total_episode, username, \
                 date, sites, state) OVERRIDING SYSTEM VALUE VALUES ({id}, '示例剧{id}', '电视剧', 'themoviedb', \
                 '10{id}', 1, 12, '{name}', '2026-01-01 00:00:00', '[1]', 'R')"
            ))
            .await;
        }
    }

    pub async fn execute(&self, sql: &str) {
        sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
            .execute(&self.pool)
            .await
            .unwrap_or_else(|error| panic!("{sql}：{error}"));
    }

    pub async fn count(&self, table: &str) -> i64 {
        let sql = AssertSqlSafe(format!("SELECT count(*) FROM {table}"));
        sqlx::query_scalar(sql).fetch_one(&self.pool).await.unwrap()
    }

    pub async fn request(
        &self,
        headers: &[(&str, &str)],
        method: &str,
        path: &str,
        body: Option<String>,
    ) -> Reply {
        let mut builder = Request::builder()
            .method(method)
            .uri(format!("/api/v1{path}"));
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let request = builder.body(Body::from(body.unwrap_or_default())).unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Reply {
            status,
            headers,
            body,
        }
    }

    /// 按契约里的主体发送；管理员集成用全局密钥，个人密钥用 Bearer。
    pub async fn send(
        &self,
        principal: &str,
        method: &str,
        path: &str,
        body: Option<String>,
    ) -> Reply {
        let header = if principal == "integration" {
            ("x-api-key", API_KEY.to_owned())
        } else {
            ("authorization", format!("Bearer {}", secret(principal)))
        };
        self.request(&[(header.0, &header.1)], method, path, body)
            .await
    }

    pub async fn rpc(&self, principal: &str, method: &str, params: Value) -> Value {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let reply = self
            .send(principal, "POST", "/mcp", Some(body.to_string()))
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        reply.body
    }

    pub async fn call(&self, principal: &str, tool: &str, arguments: Value) -> Value {
        let params = json!({"name": tool, "arguments": arguments});
        let body = self.rpc(principal, "tools/call", params).await;
        let text = text(&body["result"]["content"][0]["text"]);
        serde_json::from_str(text).unwrap_or_else(|_| text.into())
    }

    pub async fn read(&self, principal: &str, arguments: Value) -> Value {
        self.call(principal, "moviepilot_api_read", arguments).await
    }
}

pub fn enabled() -> bool {
    std::env::var_os("MOVIEPILOT_TEST_PG_URL").is_some()
}

pub fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).map(|value| value.to_str().unwrap())
}

pub fn raw_body(request: &Value) -> Option<String> {
    request
        .get("raw")
        .map(|raw| text(raw).to_owned())
        .or_else(|| request.get("body").map(Value::to_string))
}

pub fn check_cache_headers(reply: &Reply, at: &str) {
    for (name, value) in [
        ("cache-control", "no-store, private"),
        ("pragma", "no-cache"),
        ("vary", "Authorization, X-API-KEY"),
    ] {
        assert_eq!(header(&reply.headers, name), Some(value), "{at} {name}");
    }
}
