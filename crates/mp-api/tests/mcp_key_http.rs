//! 个人 MCP API 密钥管理接口（工单 #95）。
//!
//! `contracts/mcp/keys.json` 由 `scripts/export_mcp_contract.py` 在 Python 版上导出：每个场景依次执行接口请求与准备数据的
//! SQL，逐步比较状态码、响应头、正文与 `mcpapikey` 表。另外验证密钥明文只出现一次、并发创建不超过上限、吊销立即生效。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod database;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use database::TestDb;
use http_body_util::BodyExt;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_auth::token::{create_access_token, unix_now};
use mp_config::{Environment, Settings};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use tower::ServiceExt;

const HEADERS: [&str; 8] = [
    "cache-control",
    "pragma",
    "vary",
    "www-authenticate",
    "x-total-count",
    "x-result-count",
    "x-page",
    "x-page-size",
];
/// 时间比较的容差（秒）。
const TOLERANCE: f64 = 60.0;

fn contract() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../contracts/mcp/keys.json");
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

struct Harness {
    app: Router,
    service: Arc<AuthService>,
    pool: PgPool,
    _db: TestDb,
    _temp: TempDir,
}

impl Harness {
    async fn new(label: &str) -> Self {
        let temp = TempDir::new(label);
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let env = Environment::new([
            ("CONFIG_DIR".to_owned(), temp.0.display().to_string()),
            ("MOVIEPILOT_SECRETS_DIR".to_owned(), "false".to_owned()),
        ]);
        let settings = Settings::load_with(env, Vec::new()).unwrap();
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        Self {
            app: mp_api::router(state),
            service,
            pool,
            _db: db,
            _temp: temp,
        }
    }

    async fn execute(&self, sql: &str) {
        sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
            .execute(&self.pool)
            .await
            .unwrap_or_else(|error| panic!("{sql}：{error}"));
    }

    async fn reset(&self, users: &[Value]) {
        self.execute("TRUNCATE \"user\", mcpapikey RESTART IDENTITY CASCADE")
            .await;
        for user in users {
            sqlx::query(
                "INSERT INTO \"user\" (id, name, account_type, is_active, is_superuser, avatar, is_otp, permissions, \
                 settings, hashed_password, notification_identity) OVERRIDING SYSTEM VALUE \
                 SELECT id, name, account_type, is_active, is_superuser, '', FALSE, '{}', '{}', 'seed-hash', \
                 ($1::json)->>'identity' FROM json_populate_record(NULL::\"user\", $1::json)",
            )
            .bind(user.to_string())
            .execute(&self.pool)
            .await
            .unwrap();
        }
    }

    async fn token(&self, id: i64) -> String {
        let user = mp_auth::store::user_by_id(&self.pool, id).await.unwrap();
        // 直接签发：渠道成员不能网页登录，但契约也核对他们带着令牌时的回应。
        let claims = self
            .service
            .token_claims(&user.expect("账号不存在"), self.service.auth_level());
        create_access_token(&self.service.token_config(), &claims, unix_now()).unwrap()
    }

    async fn request(&self, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, headers, body)
    }

    async fn send(
        &self,
        user: i64,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> (StatusCode, HeaderMap, Value) {
        let token = self.token(user).await;
        let mut builder = Request::builder()
            .method(method)
            .uri(format!("/api/v1{path}"))
            .header("authorization", format!("Bearer {token}"));
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let body = Body::from(body.unwrap_or_default());
        self.request(builder.body(body).unwrap()).await
    }

    async fn rows(&self) -> Vec<Value> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT row_to_json(t)::text FROM (SELECT key_id, user_id, owner, name, key_prefix, secret_digest, \
             read_only, scopes, operations, created_at, expires_at, last_used_at FROM mcpapikey ORDER BY id) t",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap();
        rows.iter()
            .map(|row| serde_json::from_str(row).unwrap())
            .collect()
    }
}

/// 契约里的占位符与本次运行实际取值的对应。
#[derive(Default)]
struct Names {
    /// 契约编号（被拒绝的创建也占号）对应的密钥编号。
    keys: BTreeMap<String, String>,
    digests: HashMap<String, String>,
}

impl Names {
    /// 记下新创建的密钥。
    fn learn(&mut self, expected: &Value, body: &Value) {
        let Some(secret) = body["data"]["secret"].as_str() else {
            return;
        };
        let id = text(&body["data"]["key_id"]).to_owned();
        assert_eq!(secret.len(), 84, "密钥长度");
        assert_eq!(mp_auth::mcpkey::parse_key_id(secret).as_ref(), Some(&id));
        assert_eq!(
            body["data"]["key_prefix"],
            format!("mpm_{}...", &id[..8]),
            "展示前缀"
        );
        assert!(self.keys.values().all(|known| *known != id));
        let number = text(&expected["data"]["key_id"]);
        let number = number
            .trim_matches(|c: char| !c.is_ascii_digit())
            .to_owned();
        self.keys.insert(number.clone(), id);
        self.digests.insert(
            format!("<digest-{number}>"),
            mp_auth::mcpkey::secret_digest(secret),
        );
    }

    fn resolve(&self, path: &str) -> String {
        let mut path = path.to_owned();
        for (number, key) in &self.keys {
            path = path.replace(&format!("{{key:{number}}}"), key);
            path = path.replace(&format!("{{KEY:{number}}}"), &key.to_uppercase());
        }
        path.replace("{key:1}", "00000000-0000-4000-8000-000000000001")
    }

    fn same_text(&self, expected: &str, actual: &str) -> bool {
        if expected == actual {
            return true;
        }
        if let Some(number) = expected
            .strip_prefix("<key-")
            .and_then(|rest| rest.strip_suffix('>'))
        {
            return self.keys.get(number).is_some_and(|known| known == actual);
        }
        if let Some(digest) = self.digests.get(expected) {
            return digest == actual;
        }
        // 明文与前缀的形状在 `learn` 里核对。
        expected == "<prefix>" && actual.starts_with("mpm_") && actual.ends_with("...")
            || expected.starts_with("<secret-") && actual.starts_with("mpm_")
    }

    fn compare(&self, expected: &Value, actual: &Value, now: f64, at: &str) {
        match (expected, actual) {
            (Value::String(expected), Value::Number(actual)) if expected.starts_with("<now") => {
                let offset: f64 = expected[4..expected.len() - 1].parse().unwrap();
                let shift = actual.as_f64().unwrap() - now - offset;
                assert!(shift.abs() < TOLERANCE, "{at}：{expected} / {actual}");
            }
            (Value::String(expected), Value::String(actual)) => {
                assert!(
                    self.same_text(expected, actual),
                    "{at}：{expected} / {actual}"
                );
            }
            (Value::Array(expected), Value::Array(actual)) => {
                assert_eq!(
                    expected.len(),
                    actual.len(),
                    "{at}：{expected:?} / {actual:?}"
                );
                for (index, (e, a)) in expected.iter().zip(actual).enumerate() {
                    self.compare(e, a, now, &format!("{at}[{index}]"));
                }
            }
            (Value::Object(expected), Value::Object(actual)) => {
                let mut names: Vec<_> = expected.keys().collect();
                let mut found: Vec<_> = actual.keys().collect();
                names.sort();
                found.sort();
                assert_eq!(names, found, "{at}");
                for (key, e) in expected {
                    self.compare(e, &actual[key], now, &format!("{at}.{key}"));
                }
            }
            // 有意差异（工单 #120）：只含未知分类的密钥什么都不允许，Python 当成不限制。
            (Value::Null, Value::Array(actual)) if at.ends_with(".scopes") => {
                assert!(actual.is_empty(), "{at}");
            }
            _ => assert_eq!(expected, actual, "{at}"),
        }
    }
}

async fn seed(harness: &Harness, given: &Value, now: f64) {
    let time = |name: &str| given[name].as_f64().map(|offset| now + offset);
    sqlx::query(
        "INSERT INTO mcpapikey (key_id, user_id, owner, name, key_prefix, secret_digest, read_only, scopes, \
         operations, created_at, expires_at, last_used_at) VALUES ($1, $2, $3, 'seed', 'mpm_seed...', 'seed', \
         FALSE, $4, $5, $6, $7, $8)",
    )
    .bind(text(&given["key_id"]))
    .bind(i32::try_from(given["user_id"].as_i64().unwrap()).unwrap())
    .bind(text(&given["owner"]))
    .bind(given["scopes"].as_str())
    .bind(given["operations"].as_str())
    .bind(now - 100.0)
    .bind(time("expires_at"))
    .bind(time("last_used_at"))
    .execute(&harness.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn key_management_matches_python() {
    if std::env::var_os("MOVIEPILOT_TEST_PG_URL").is_none() {
        return;
    }
    let harness = Harness::new("mcp_keys").await;
    let contract = contract();
    let mut requests = 0;
    for scenario in list(&contract["scenarios"]) {
        harness.reset(list(&contract["users"])).await;
        let mut names = Names::default();
        let mut rows = json!([]);
        // 导出时跳过了令牌核对；停用账号与渠道成员实际在核对令牌时就是 401，两版相同。
        let refused = [4, 5];
        for (index, step) in list(&scenario["steps"]).iter().enumerate() {
            let at = format!("{} #{index}", text(&scenario["name"]));
            let now = unix_now();
            if let Some(given) = step.get("http") {
                requests += 1;
                let user = given["user"].as_i64().unwrap();
                let body = given
                    .get("raw")
                    .map(|raw| text(raw).as_bytes().to_vec())
                    .or_else(|| given.get("body").map(|body| body.to_string().into_bytes()));
                let path = names.resolve(text(&given["path"]));
                let (status, headers, body) = harness
                    .send(user, text(&given["method"]), &path, body)
                    .await;
                let expected = &step["result"];
                let at = format!("{at} {given}");
                if refused.contains(&user) {
                    assert_eq!(status, StatusCode::UNAUTHORIZED, "{at} {body}");
                } else {
                    assert_eq!(status.as_u16(), expected["status"], "{at} {body}");
                    names.learn(&expected["json"], &body);
                    names.compare(&expected["json"], &body, now, &at);
                    for name in HEADERS {
                        let actual = headers.get(name).map(|value| value.to_str().unwrap());
                        assert_eq!(expected["headers"][name].as_str(), actual, "{at} {name}");
                    }
                }
            } else if let Some(sql) = step.get("sql") {
                harness.execute(text(sql)).await;
            } else {
                seed(&harness, &step["seed"], now).await;
            }
            if let Some(changed) = step.get("rows") {
                rows = changed.clone();
            }
            let actual = Value::Array(harness.rows().await);
            // 行里的时间相对各自写入的时刻，只核对没有随场景推移的部分。
            names.compare(&rows, &actual, now, &at);
        }
    }
    assert_eq!(requests, contract["meta"]["requests"]);
}

async fn create(harness: &Harness, user: i64, body: Value) -> (StatusCode, HeaderMap, Value) {
    let body = Some(body.to_string().into_bytes());
    harness.send(user, "POST", "/mcp/keys", body).await
}

#[tokio::test]
async fn secret_is_shown_once_and_only_digest_is_stored() {
    if std::env::var_os("MOVIEPILOT_TEST_PG_URL").is_none() {
        return;
    }
    let harness = Harness::new("mcp_secret").await;
    harness.reset(list(&contract()["users"])).await;
    let (status, headers, body) = create(&harness, 2, json!({"name": "一次"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["cache-control"], "no-store, private");
    let secret = text(&body["data"]["secret"]).to_owned();
    let random = secret.split_once('.').unwrap().1.to_owned();
    for (user, path) in [(2, "/mcp/keys"), (1, "/mcp/keys/users/2")] {
        let (_, _, listed) = harness.send(user, "GET", path, None).await;
        assert_eq!(list(&listed["data"]).len(), 1);
        let listed = listed.to_string();
        assert!(!listed.contains(&random));
        assert!(!listed.contains(&mp_auth::mcpkey::secret_digest(&secret)));
    }
    let stored = json!(harness.rows().await).to_string();
    assert!(!stored.contains(&random), "库里不能有明文");
    assert!(stored.contains(&mp_auth::mcpkey::secret_digest(&secret)));

    // 密钥能用于认证，吊销后立即失效；密钥本身不能管理密钥。
    assert!(harness.service.authenticate_mcp_key(&secret).await.is_ok());
    for header in ["authorization", "x-api-key"] {
        let value = if header == "authorization" {
            format!("Bearer {secret}")
        } else {
            secret.clone()
        };
        for (method, path) in [("GET", "/mcp/keys"), ("POST", "/mcp/keys")] {
            let request = Request::builder()
                .method(method)
                .uri(format!("/api/v1{path}"))
                .header(header, &value)
                .body(Body::empty())
                .unwrap();
            let status = harness.request(request).await.0;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{header} {method}");
        }
    }
    let key_id = text(&body["data"]["key_id"]);
    let path = format!("/mcp/keys/{key_id}");
    assert_eq!(harness.send(3, "DELETE", &path, None).await.0, 404);
    assert!(harness.service.authenticate_mcp_key(&secret).await.is_ok());
    assert_eq!(harness.send(2, "DELETE", &path, None).await.0, 200);
    assert!(harness.service.authenticate_mcp_key(&secret).await.is_err());
}

#[tokio::test]
async fn concurrent_creation_respects_the_limit() {
    if std::env::var_os("MOVIEPILOT_TEST_PG_URL").is_none() {
        return;
    }
    let harness = Harness::new("mcp_limit").await;
    harness.reset(list(&contract()["users"])).await;
    let attempts = (0..26).map(|index| create(&harness, 2, json!({"name": format!("k{index}")})));
    let results = futures_util::future::join_all(attempts).await;
    let created = results.iter().filter(|(status, ..)| *status == 200).count();
    let refused = results.iter().filter(|(status, ..)| *status == 409).count();
    assert_eq!((created, refused), (20, 6));
    assert_eq!(harness.rows().await.len(), 20);
}
