//! 认证接口的端到端测试：真实 PostgreSQL 临时库 + 完整路由（`tower::oneshot`）。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

// 每个用例按真实使用顺序串起一整段流程，拆开反而要重复建库与登录。
#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use http_body_util::BodyExt;
use mp_api::extract::{
    ApiKeyAuth, ApiTokenAuth, CurrentActiveManageUser, CurrentActiveSuperuser,
    CurrentDownloadViewer, McpAccess, ResourceToken,
};
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_auth::token::{self, Purpose};
use mp_config::{Environment, PyValue, Settings};
use serde_json::{Value, json};
use support::TestDb;
use tower::ServiceExt;

const API_KEY: &str = "test-api-key-0123456789";
const PASSWORD: &str = "Passw0rd!";

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("mp-api-auth-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        Self(root)
    }

    fn app_env(&self) -> String {
        std::fs::read_to_string(self.0.join("config/app.env")).unwrap_or_default()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Harness {
    _db: TestDb,
    sandbox: Sandbox,
    app: Router,
    state: AppState,
    service: Arc<AuthService>,
}

impl Harness {
    async fn new(label: &str, init: &[(&str, &str)]) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = Sandbox::new();
        let root = sandbox.0.display().to_string();
        let env = Environment::new([
            ("CONFIG_DIR".to_owned(), format!("{root}/config")),
            (
                "MOVIEPILOT_SECRETS_DIR".to_owned(),
                format!("{root}/secrets"),
            ),
            ("HOME".to_owned(), root.clone()),
        ]);
        let mut values = vec![(
            "APP_DOMAIN".to_owned(),
            PyValue::str("https://mp.example.com"),
        )];
        values.extend(
            init.iter()
                .map(|(k, v)| ((*k).to_owned(), PyValue::str(*v))),
        );
        let settings = Settings::load_with(env, values).unwrap();
        let service = Arc::new(AuthService::new(pool, Arc::new(RwLock::new(settings))));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(service.clone());
        Self {
            _db: db,
            sandbox,
            app: mp_api::router(state.clone()),
            state,
            service,
        }
    }

    async fn send(&self, request: Request<Body>) -> Reply {
        send(&self.app, request).await
    }

    async fn get(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        let mut builder = Request::get(path);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        self.send(builder.body(Body::empty()).unwrap()).await
    }

    async fn post_json(&self, path: &str, body: &Value, headers: &[(&str, &str)]) -> Reply {
        let mut builder = Request::post(path).header("content-type", "application/json");
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        self.send(builder.body(Body::from(body.to_string())).unwrap())
            .await
    }

    async fn login(&self, username: &str, password: &str, otp: Option<&str>) -> Reply {
        let mut fields = vec![("username", username), ("password", password)];
        if let Some(otp) = otp {
            fields.push(("otp_password", otp));
        }
        self.send(multipart("/api/v1/login/access-token", &fields))
            .await
    }

    async fn initialize(&self, username: &str) -> Reply {
        self.post_json(
            "/api/v1/login/initialization",
            &json!({
                "username": username,
                "password": PASSWORD,
                "confirm_password": PASSWORD,
                "api_key": API_KEY,
            }),
            &[],
        )
        .await
    }

    async fn bearer(&self) -> String {
        let reply = self.login("admin", PASSWORD, None).await;
        assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
        format!("Bearer {}", reply.body["access_token"].as_str().unwrap())
    }
}

#[derive(Debug)]
struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    Reply {
        status,
        headers,
        body,
    }
}

fn multipart(path: &str, fields: &[(&str, &str)]) -> Request<Body> {
    let boundary = "----mpboundary7MA4YWxkTrZu0gW";
    let mut body = String::new();
    for (name, value) in fields {
        let _ = write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        );
    }
    let _ = write!(body, "--{boundary}--\r\n");
    Request::post(path)
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap()
}

fn now() -> f64 {
    token::unix_now()
}

/// 取当前窗口的 OTP 验证码。服务端只接受当前 30 秒窗口，且登录先校验口令再校验验证码：口令校验空闲时要
/// 1 秒多，机器忙时要 4 到 5 秒，期间跨窗口就会得到 401。窗口剩余不足 15 秒时先等到下一窗口。
async fn fresh_otp_code(secret: &str) -> String {
    let remaining = 30.0 - now().rem_euclid(30.0);
    if remaining < 15.0 {
        tokio::time::sleep(std::time::Duration::from_secs_f64(remaining + 0.1)).await;
    }
    #[allow(clippy::cast_possible_truncation)]
    mp_auth::otp::code_at(secret, now() as i64).unwrap()
}

// ---------------------------------------------------------------------------
// 首次初始化与密码登录
// ---------------------------------------------------------------------------

#[tokio::test]
async fn initialization_and_password_login() {
    let h = Harness::new("login", &[]).await;

    // 未初始化：未固定 SUPERUSER。
    let reply = h.get("/api/v1/login/initialization", &[]).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.body,
        json!({"success": true, "message": "", "data": {"initialized": false, "configured_username": null}})
    );

    // 校验错误：字段级问题按声明顺序；字段都合法时才比较两次密码。
    let reply = h
        .post_json(
            "/api/v1/login/initialization",
            &json!({"username": "  ", "password": "abcdef", "confirm_password": 1, "api_key": "short"}),
            &[],
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body["message"], "请求参数不正确");
    let issues: Vec<(Value, Value)> = reply.body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["location"].clone(), i["error_type"].clone()))
        .collect();
    assert_eq!(
        issues,
        vec![
            (json!(["body", "username"]), json!("string_too_short")),
            (json!(["body", "password"]), json!("value_error")),
            (json!(["body", "confirm_password"]), json!("string_type")),
            (json!(["body", "api_key"]), json!("string_too_short")),
        ]
    );
    assert_eq!(
        reply.body["data"][0]["message"],
        "String should have at least 1 character"
    );
    let reply = h
        .post_json(
            "/api/v1/login/initialization",
            &json!({"username": "admin", "password": PASSWORD, "confirm_password": "Other0rd!", "api_key": API_KEY}),
            &[],
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body["data"],
        json!([{"location": ["body"], "message": "Value error, 两次输入的密码不一致", "error_type": "value_error"}])
    );

    // 完成初始化：写回 SUPERUSER 与 API_TOKEN，第二次 409。
    let reply = h.initialize(" admin ").await;
    assert_eq!(
        reply.body,
        json!({"success": true, "message": "", "data": null})
    );
    let env = h.sandbox.app_env();
    assert!(
        env.contains("SUPERUSER='admin'") || env.contains("SUPERUSER=admin"),
        "{env}"
    );
    assert!(env.contains(API_KEY), "{env}");
    assert_eq!(h.service.settings().api_token.as_deref(), Some(API_KEY));
    let reply = h.initialize("admin").await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(
        reply.body,
        json!({"success": false, "message": "系统已经完成初始化", "data": null})
    );
    let reply = h.get("/api/v1/login/initialization", &[]).await;
    assert_eq!(
        reply.body["data"],
        json!({"initialized": true, "configured_username": null})
    );

    // 表单校验。
    let reply = h
        .send(multipart(
            "/api/v1/login/access-token",
            &[("username", ""), ("password", "x")],
        ))
        .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body["data"][0]["location"],
        json!(["body", "username"])
    );

    // 错误密码：401，无 WWW-Authenticate。
    let reply = h.login("admin", "wrong", None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.body,
        json!({"success": false, "message": "用户名或密码错误", "data": null})
    );
    assert!(reply.header("www-authenticate").is_none());

    // 成功：原样 Token + 资源 Cookie；urlencoded 表单同样可用。
    let reply = h.login("admin", PASSWORD, None).await;
    assert_eq!(reply.status, StatusCode::OK);
    let keys: Vec<&str> = reply
        .body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "access_token",
            "token_type",
            "super_user",
            "user_id",
            "user_name",
            "avatar",
            "level",
            "permissions"
        ]
    );
    assert_eq!(reply.body["token_type"], "bearer");
    assert_eq!(reply.body["super_user"], true);
    assert_eq!(reply.body["user_name"], "admin");
    assert_eq!(reply.body["level"], 1);
    assert_eq!(reply.body["permissions"], json!({}));
    let cookie = reply.header("set-cookie").unwrap().to_owned();
    assert!(
        cookie.starts_with("MoviePilot=") && cookie.ends_with("; HttpOnly; Path=/; SameSite=lax"),
        "{cookie}"
    );
    let access = reply.body["access_token"].as_str().unwrap().to_owned();
    let payload = token::decode_access_token(
        &h.service.token_config(),
        Some(&access),
        Purpose::Authentication,
        now(),
    )
    .unwrap();
    assert_eq!(payload.username.as_deref(), Some("admin"));

    let form = "username=admin&password=Passw0rd%21&grant_type=password";
    let reply = h
        .send(
            Request::post("/api/v1/login/access-token")
                .header("content-type", "application/x-www-form-urlencoded")
                .header("x-forwarded-proto", "https")
                .body(Body::from(form))
                .unwrap(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.header("set-cookie").unwrap().ends_with("; Secure"));
    let reply = h
        .send(
            Request::post("/api/v1/login/access-token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("username=admin&password=x&grant_type=code"))
                .unwrap(),
        )
        .await;
    assert_eq!(
        reply.body["data"][0]["error_type"],
        "string_pattern_mismatch"
    );

    // 受保护接口：JWT 刷新资源 Cookie，已有有效 Cookie 时不再下发。
    let bearer = format!("Bearer {access}");
    let reply = h
        .get("/api/v1/mfa/passkey/list", &[("authorization", &bearer)])
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.body,
        json!({"success": true, "message": "", "data": []})
    );
    assert_eq!(reply.header("x-total-count"), Some("0"));
    assert_eq!(reply.header("x-result-count"), Some("0"));
    assert!(reply.header("x-page").is_none());
    let resource_cookie = reply
        .header("set-cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let reply = h
        .get(
            "/api/v1/mfa/passkey/list?page=2&count=5",
            &[("authorization", &bearer), ("cookie", &resource_cookie)],
        )
        .await;
    assert!(reply.header("set-cookie").is_none());
    assert_eq!(reply.header("x-page"), Some("2"));
    assert_eq!(reply.header("x-page-size"), Some("5"));
    let reply = h
        .get(
            "/api/v1/mfa/passkey/list?count=201",
            &[("authorization", &bearer)],
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body["data"][0]["error_type"], "less_than_equal");

    // 认证失败的各种情形。
    let reply = h.get("/api/v1/mfa/passkey/list", &[]).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.body["message"], "Not authenticated");
    assert_eq!(reply.header("www-authenticate"), Some("Bearer"));
    let reply = h
        .get(
            "/api/v1/mfa/passkey/list",
            &[("authorization", "Bearer abc")],
        )
        .await;
    assert_eq!(reply.body["message"], "token校验不通过");
    assert!(reply.header("set-cookie").is_none());
    let reply = h
        .get("/api/v1/mfa/passkey/list", &[("x-api-key", "nope")])
        .await;
    assert_eq!(reply.body["message"], "apikey 校验不通过");
    let reply = h.get("/api/v1/mfa/passkey/list?token=nope", &[]).await;
    assert_eq!(reply.body["message"], "token 校验不通过");

    // 固定 API 凭据：请求头或查询参数，身份为超级管理员。
    let reply = h
        .get("/api/v1/mfa/passkey/list", &[("x-api-key", API_KEY)])
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.header("set-cookie").is_none());
    let reply = h
        .get(&format!("/api/v1/mfa/passkey/list?apikey={API_KEY}"), &[])
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let reply = h
        .get(&format!("/api/v1/mfa/passkey/list?token={API_KEY}"), &[])
        .await;
    assert_eq!(reply.status, StatusCode::OK);

    // 停用用户后令牌失效。
    sqlx::query("UPDATE \"user\" SET is_active = FALSE WHERE name = 'admin'")
        .execute(h.service.pool())
        .await
        .unwrap();
    let reply = h
        .get("/api/v1/mfa/passkey/list", &[("authorization", &bearer)])
        .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.body["message"], "用户不存在或已禁用");
    let reply = h
        .get("/api/v1/mfa/passkey/list", &[("x-api-key", API_KEY)])
        .await;
    assert_eq!(
        reply.body["message"],
        "SUPERUSER 对应用户不存在、未启用或非超级管理员"
    );
}

#[tokio::test]
async fn login_throttle_and_otp() {
    let h = Harness::new("otp", &[("SUPERUSER", "admin")]).await;
    let reply = h.get("/api/v1/login/initialization", &[]).await;
    assert_eq!(reply.body["data"]["configured_username"], "admin");
    let reply = h.initialize("someone").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.body["message"],
        "SUPERUSER 已由配置文件或环境变量固定，初始化用户名不能修改"
    );
    assert!(
        h.initialize("admin").await.body["success"]
            .as_bool()
            .unwrap()
    );
    let bearer = h.bearer().await;

    // OTP：生成、错误验证码、绑定。
    let reply = h
        .post_json(
            "/api/v1/mfa/otp/generate",
            &json!({}),
            &[("authorization", &bearer)],
        )
        .await;
    assert_eq!(reply.body["success"], true);
    let secret = reply.body["data"]["secret"].as_str().unwrap().to_owned();
    let uri = reply.body["data"]["uri"].as_str().unwrap().to_owned();
    assert!(
        uri.starts_with("otpauth://totp/MoviePilot%28admin%29:MoviePilot?secret=")
            && uri.contains(&secret),
        "{uri}"
    );
    let reply = h
        .post_json(
            "/api/v1/mfa/otp/verify",
            &json!({"uri": uri, "otpPassword": "000000x"}),
            &[("authorization", &bearer)],
        )
        .await;
    assert_eq!(
        reply.body,
        json!({"success": false, "message": "验证码错误", "data": null})
    );
    let reply = h
        .post_json(
            "/api/v1/mfa/otp/verify",
            &json!({"uri": uri}),
            &[("authorization", &bearer)],
        )
        .await;
    assert_eq!(
        reply.body["data"][0]["location"],
        json!(["body", "otpPassword"])
    );
    let code = fresh_otp_code(&secret).await;
    let reply = h
        .post_json(
            "/api/v1/mfa/otp/verify",
            &json!({"uri": uri, "otpPassword": code}),
            &[("authorization", &bearer)],
        )
        .await;
    assert_eq!(reply.body["success"], true);

    // 开启后：缺验证码返回 MFA 挑战（不计失败），带验证码登录成功。
    let reply = h.login("admin", PASSWORD, None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.header("x-mfa-required"), Some("true"));
    assert_eq!(
        reply.body,
        json!({"success": false, "message": "需要二次验证", "data": {"mfa_methods": ["otp"]}})
    );
    let code = fresh_otp_code(&secret).await;
    let reply = h.login("admin", PASSWORD, Some(&code)).await;
    assert_eq!(reply.status, StatusCode::OK);

    // 关闭 OTP 需要密码。
    let reply = h
        .post_json(
            "/api/v1/mfa/otp/disable",
            &json!({"password": "bad"}),
            &[("authorization", &bearer)],
        )
        .await;
    assert_eq!(reply.body["message"], "密码错误");
    let reply = h
        .post_json(
            "/api/v1/mfa/otp/disable",
            &json!({"password": PASSWORD}),
            &[("authorization", &bearer)],
        )
        .await;
    assert_eq!(reply.body["success"], true);
    assert_eq!(
        h.login("admin", PASSWORD, None).await.status,
        StatusCode::OK
    );

    // 限流：连续 5 次失败后锁定，锁定期内正确密码也被拒绝。
    for _ in 0..5 {
        assert_eq!(
            h.login("Admin ", "bad", None).await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    let reply = h.login("admin", PASSWORD, None).await;
    assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(reply.body["message"], "登录尝试过于频繁，请稍后重试");
    assert_eq!(reply.header("retry-after"), Some("30"));

    // 经本机反向代理时按 X-Forwarded-For 区分客户端（uvicorn proxy_headers 语义）。
    let via_proxy =
        |client: &str, password: &str| {
            let mut request = multipart(
                "/api/v1/login/access-token",
                &[("username", "admin"), ("password", password)],
            );
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([127, 0, 0, 1], 40000)),
            ));
            request
                .headers_mut()
                .insert("x-forwarded-for", client.parse().unwrap());
            request
        };
    assert_eq!(
        h.send(via_proxy("9.9.9.9", PASSWORD)).await.status,
        StatusCode::OK
    );
    for _ in 0..5 {
        assert_eq!(
            h.send(via_proxy("9.9.9.9", "bad")).await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        h.send(via_proxy("9.9.9.9", PASSWORD)).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        h.send(via_proxy("8.8.8.8", PASSWORD)).await.status,
        StatusCode::OK
    );
}

// ---------------------------------------------------------------------------
// 通行密钥
// ---------------------------------------------------------------------------

fn passkey_fixture() -> Value {
    serde_json::from_str(include_str!("../../../contracts/auth/passkey.json")).unwrap()
}

#[tokio::test]
async fn passkey_register_authenticate_and_delete() {
    let h = Harness::new("passkey", &[]).await;
    assert!(
        h.initialize("admin").await.body["success"]
            .as_bool()
            .unwrap()
    );
    let bearer = h.bearer().await;
    let auth = [("authorization", bearer.as_str())];
    let fixture = passkey_fixture();
    let registration = &fixture["registration"]["cases"][0];
    let authentication = &fixture["authentication"]["cases"][0];
    assert_eq!(registration["id"], "none_es256");
    assert_eq!(authentication["id"], "ok_es256");

    // 没有通行密钥时不提供该登录方式。
    let reply = h.get("/api/v1/auth/providers", &[]).await;
    assert_eq!(
        reply.body,
        json!({"success": true, "message": "", "data": []})
    );
    assert_eq!(reply.header("x-total-count"), Some("0"));

    // 开始注册：选项来自当前配置的域名。
    let reply = h
        .post_json("/api/v1/mfa/passkey/register/start", &json!({}), &auth)
        .await;
    assert_eq!(reply.body["success"], true);
    assert_eq!(
        reply.body["data"]["options"]["rp"],
        json!({"name": "MoviePilot", "id": "mp.example.com"})
    );
    let stale = reply.body["data"]["transaction_token"]
        .as_str()
        .unwrap()
        .to_owned();

    // 完成注册：挑战值与夹具一致（直接写入挑战缓存）。
    let user_id = h.service.superuser_payload().await.unwrap().sub;
    let token = h.service.challenges().issue(
        registration["expected_challenge"]
            .as_str()
            .unwrap()
            .to_owned(),
        mp_auth::webauthn::ChallengePurpose::Registration,
        user_id,
    );
    let body = json!({"credential": registration["credential"], "transaction_token": token, "name": "测试密钥"});
    let reply = h
        .post_json("/api/v1/mfa/passkey/register/finish", &body, &auth)
        .await;
    assert_eq!(
        reply.body,
        json!({"success": true, "message": "通行密钥注册成功", "data": null})
    );
    // 同一事务令牌只能用一次；开始注册时的令牌对应别的挑战值，验证失败。
    let reply = h
        .post_json("/api/v1/mfa/passkey/register/finish", &body, &auth)
        .await;
    assert_eq!(reply.body["message"], "注册请求已失效，请重新发起注册");
    let body = json!({"credential": registration["credential"], "transaction_token": stale});
    let reply = h
        .post_json("/api/v1/mfa/passkey/register/finish", &body, &auth)
        .await;
    assert_eq!(
        reply.body["message"],
        "通行密钥注册验证失败，请重新发起注册后重试"
    );
    let reply = h
        .post_json(
            "/api/v1/mfa/passkey/register/finish",
            &json!({"credential": [], "transaction_token": 1}),
            &auth,
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body["data"].as_array().unwrap().len(), 2);

    // 列表。
    let reply = h.get("/api/v1/mfa/passkey/list", &auth).await;
    let items = reply.body["data"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item["name"], "测试密钥");
    assert_eq!(item["aaguid"], registration["output"]["aaguid"]);
    assert!(item["last_used_at"].is_null());
    let created = item["created_at"].as_str().unwrap();
    assert!(
        created.len() >= 19 && created.as_bytes()[10] == b'T' && !created.contains('+'),
        "{created}"
    );
    let passkey_id = item["id"].as_i64().unwrap();
    let stored: (String, String, Option<i32>) =
        sqlx::query_as("SELECT credential_id, public_key, sign_count FROM passkey WHERE id = $1")
            .bind(i32::try_from(passkey_id).unwrap())
            .fetch_one(h.service.pool())
            .await
            .unwrap();
    assert_eq!(
        stored.0,
        registration["output"]["credential_id"].as_str().unwrap()
    );
    assert_eq!(
        stored.1,
        registration["output"]["public_key"].as_str().unwrap()
    );
    assert_eq!(stored.2, Some(0));

    // 现在提供通行密钥登录；分页头。
    let reply = h.get("/api/v1/auth/providers?count=1", &[]).await;
    assert_eq!(reply.body["data"][0]["id"], "system:passkey");
    assert_eq!(reply.body["data"][0]["enabled"], true);
    assert_eq!(reply.header("x-page"), Some("1"));
    assert_eq!(reply.header("x-page-size"), Some("1"));
    let reply = h.get("/api/v1/auth/providers?page=2", &[]).await;
    assert_eq!(reply.body["data"], json!([]));
    assert_eq!(reply.header("x-total-count"), Some("1"));
    assert_eq!(reply.header("x-result-count"), Some("0"));

    // 开始认证。
    let reply = h
        .post_json(
            "/api/v1/mfa/passkey/authenticate/start",
            &json!({"username": "nobody"}),
            &[],
        )
        .await;
    assert_eq!(
        reply.body,
        json!({"success": false, "message": "认证失败", "data": null})
    );
    let reply = h
        .post_json(
            "/api/v1/mfa/passkey/authenticate/start",
            &json!({"username": "admin"}),
            &[],
        )
        .await;
    assert_eq!(
        reply.body["data"]["options"]["allowCredentials"][0]["id"],
        stored.0.as_str()
    );
    let reply = h
        .send(
            Request::post("/api/v1/mfa/passkey/authenticate/start")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);

    // 完成认证：夹具断言的签名计数为 5，库里设为 4。
    sqlx::query("UPDATE passkey SET sign_count = 4 WHERE id = $1")
        .bind(i32::try_from(passkey_id).unwrap())
        .execute(h.service.pool())
        .await
        .unwrap();
    let issue = |user: Option<i64>| {
        h.service.challenges().issue(
            authentication["expected_challenge"]
                .as_str()
                .unwrap()
                .to_owned(),
            mp_auth::webauthn::ChallengePurpose::Authentication,
            user,
        )
    };
    let reply = h
        .post_json(
            "/api/v1/mfa/passkey/authenticate/finish",
            &json!({"credential": authentication["credential"], "transaction_token": "missing"}),
            &[],
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.body["message"], "认证请求已失效");
    let reply = h
        .post_json(
            "/api/v1/mfa/passkey/authenticate/finish",
            &json!({"credential": authentication["credential"], "transaction_token": issue(Some(999))}),
            &[],
        )
        .await;
    assert_eq!(reply.body["message"], "认证失败");
    let reply = h
        .post_json(
            "/api/v1/mfa/passkey/authenticate/finish",
            &json!({"credential": authentication["credential"], "transaction_token": issue(None)}),
            &[],
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
    assert_eq!(reply.body["user_name"], "admin");
    assert!(
        reply
            .header("set-cookie")
            .unwrap()
            .starts_with("MoviePilot=")
    );
    let count: Option<i32> = sqlx::query_scalar("SELECT sign_count FROM passkey WHERE id = $1")
        .bind(i32::try_from(passkey_id).unwrap())
        .fetch_one(h.service.pool())
        .await
        .unwrap();
    assert_eq!(count, Some(5));
    // 重放：计数未增长。
    let reply = h
        .post_json(
            "/api/v1/mfa/passkey/authenticate/finish",
            &json!({"credential": authentication["credential"], "transaction_token": issue(None)}),
            &[],
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.body,
        json!({"success": false, "message": "认证失败", "data": null})
    );
    assert!(reply.header("www-authenticate").is_none());
    let reply = h.get("/api/v1/mfa/passkey/list", &auth).await;
    assert!(reply.body["data"][0]["last_used_at"].is_string());

    // 删除。
    let reply = h
        .post_json(
            "/api/v1/mfa/passkey/delete",
            &json!({"passkey_id": passkey_id, "password": "bad"}),
            &auth,
        )
        .await;
    assert_eq!(reply.body["message"], "密码错误");
    let reply = h
        .post_json(
            "/api/v1/mfa/passkey/delete",
            &json!({"passkey_id": "x", "password": "bad"}),
            &auth,
        )
        .await;
    assert_eq!(reply.body["data"][0]["error_type"], "int_parsing");
    let reply = h
        .post_json(
            "/api/v1/mfa/passkey/delete",
            &json!({"passkey_id": passkey_id.to_string(), "password": PASSWORD}),
            &auth,
        )
        .await;
    assert_eq!(
        reply.body,
        json!({"success": true, "message": "通行密钥已删除", "data": null})
    );
    let reply = h
        .post_json(
            "/api/v1/mfa/passkey/delete",
            &json!({"passkey_id": passkey_id, "password": PASSWORD}),
            &auth,
        )
        .await;
    assert_eq!(reply.body["message"], "通行密钥不存在或无权删除");

    // 插件票据：Rust 版没有插件，固定无效。
    let reply = h.post_json("/api/v1/auth/exchange", &json!({}), &[]).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let reply = h
        .post_json("/api/v1/auth/exchange", &json!({"ticket": "abc"}), &[])
        .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.body["message"], "认证票据无效或已过期");
    assert_eq!(reply.header("www-authenticate"), Some("Bearer"));
}

// ---------------------------------------------------------------------------
// 可复用提取器（#28 起的业务接口使用）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reusable_extractors() {
    let h = Harness::new("extract", &[]).await;
    assert!(
        h.initialize("admin").await.body["success"]
            .as_bool()
            .unwrap()
    );
    let pool = h.service.pool().clone();
    // 普通用户：只有订阅权限。
    let hashed = mp_auth::password::get_password_hash(PASSWORD).unwrap();
    let user = mp_auth::store::create_user(
        &pool,
        &mp_auth::store::NewUser {
            name: "viewer",
            email: "viewer@example.com",
            hashed_password: &hashed,
            is_superuser: false,
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE \"user\" SET permissions = '{\"subscribe\": true}'::json WHERE id = $1")
        .bind(i32::try_from(user.id).unwrap())
        .execute(&pool)
        .await
        .unwrap();

    let app = Router::new()
        .route(
            "/super",
            get(|CurrentActiveSuperuser(u): CurrentActiveSuperuser| async move { u.name }),
        )
        .route(
            "/manage",
            get(|CurrentActiveManageUser(u): CurrentActiveManageUser| async move { u.name }),
        )
        .route(
            "/download",
            get(|CurrentDownloadViewer(u): CurrentDownloadViewer| async move { u.name }),
        )
        .route(
            "/resource",
            get(|ResourceToken(p): ResourceToken| async move { p.username.unwrap_or_default() }),
        )
        .route("/apikey", get(|ApiKeyAuth(k): ApiKeyAuth| async move { k }))
        .route(
            "/apitoken",
            get(|ApiTokenAuth(k): ApiTokenAuth| async move { k }),
        )
        .route(
            "/mcp",
            get(|McpAccess(p): McpAccess| async move {
                format!(
                    "{:?}:{}:{}",
                    p.mode,
                    p.is_admin(),
                    serde_json::Value::Object(p.effective_permissions())
                )
            }),
        )
        .layer(axum::middleware::from_fn(
            mp_api::extract::response_header_layer,
        ))
        .with_state(h.state.clone());
    let call = |path: &str, headers: &[(&str, &str)]| {
        let mut builder = Request::get(path);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let request = builder.body(Body::empty()).unwrap();
        let app = app.clone();
        async move { send(&app, request).await }
    };

    let reply = h.login("viewer", PASSWORD, None).await;
    let viewer = format!("Bearer {}", reply.body["access_token"].as_str().unwrap());
    let viewer_cookie = reply
        .header("set-cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let admin = h.bearer().await;

    assert_eq!(
        call("/super", &[("authorization", &viewer)]).await.status,
        StatusCode::FORBIDDEN
    );
    let reply = call("/manage", &[("authorization", &viewer)]).await;
    assert_eq!(
        reply.body,
        json!({"success": false, "message": "用户权限不足", "data": null})
    );
    assert_eq!(
        call("/download", &[("authorization", &viewer)]).await.body,
        json!("viewer")
    );
    assert_eq!(
        call("/super", &[("authorization", &admin)]).await.body,
        json!("admin")
    );
    assert_eq!(
        call("/manage", &[("x-api-key", API_KEY)]).await.body,
        json!("admin")
    );

    // 资源令牌只认 Cookie，认证令牌不能冒充。
    assert_eq!(
        call("/resource", &[("cookie", &viewer_cookie)]).await.body,
        json!("viewer")
    );
    let reply = call("/resource", &[("authorization", &viewer)]).await;
    assert_eq!(reply.body["message"], "resource token not found");
    let wrong = format!("MoviePilot={}", viewer.trim_start_matches("Bearer "));
    assert_eq!(
        call("/resource", &[("cookie", &wrong)]).await.body["message"],
        "token校验不通过"
    );

    assert_eq!(
        call(&format!("/apikey?apikey={API_KEY}"), &[]).await.body,
        json!(API_KEY)
    );
    assert_eq!(
        call(&format!("/apikey?token={API_KEY}"), &[]).await.body["message"],
        "apikey 校验不通过"
    );
    assert_eq!(
        call(&format!("/apitoken?token={API_KEY}"), &[]).await.body,
        json!(API_KEY)
    );

    // MCP：全局密钥、个人密钥、来源校验与禁止缓存头。
    let reply = call("/mcp", &[("x-api-key", API_KEY)]).await;
    assert!(
        reply
            .body
            .as_str()
            .unwrap()
            .starts_with("AdminIntegration:true")
    );
    assert_eq!(reply.header("cache-control"), Some("no-store, private"));
    let reply = call("/mcp", &[("authorization", &admin)]).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.body["message"],
        "MCP 入口仅接受全局 API 密钥或个人 MCP API 密钥"
    );
    assert_eq!(reply.header("cache-control"), Some("no-store, private"));
    let reply = call(
        "/mcp",
        &[
            ("x-api-key", API_KEY),
            ("origin", "https://evil.example.com"),
            ("host", "mp.local"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.body["message"], "MCP 请求来源不受信任");
    let reply = call(
        "/mcp",
        &[
            ("x-api-key", API_KEY),
            ("origin", "https://mp.example.com"),
            ("host", "mp.local"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);

    let key_id = "0f8e2a4c-1b3d-4e5f-8a9b-0c1d2e3f4a5b";
    let personal = format!("mpm_{key_id}.{}", "A".repeat(43));
    let owner: String =
        sqlx::query_scalar("SELECT notification_identity FROM \"user\" WHERE id = $1")
            .bind(i32::try_from(user.id).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO mcpapikey (key_id, user_id, owner, name, key_prefix, secret_digest, read_only, \
         scopes, created_at, expires_at, last_used_at, operations) \
         VALUES ($1, $2, $3, 'k', 'mpm_0f8e', $4, TRUE, NULL, $5, NULL, NULL, NULL)",
    )
    .bind(key_id)
    .bind(i32::try_from(user.id).unwrap())
    .bind(&owner)
    .bind(mp_auth::mcpkey::secret_digest(&personal))
    .bind(now())
    .execute(&pool)
    .await
    .unwrap();
    let reply = call("/mcp", &[("authorization", &format!("Bearer {personal}"))]).await;
    assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
    let text = reply.body.as_str().unwrap();
    assert!(text.starts_with("UserKey:false:"), "{text}");
    assert!(
        text.contains("\"subscribe\":true") && text.contains("\"manage\":false"),
        "{text}"
    );
    let touched: Option<f64> =
        sqlx::query_scalar("SELECT last_used_at FROM mcpapikey WHERE key_id = $1")
            .bind(key_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(touched.is_some());
    let reply = call(&format!("/mcp?apikey={personal}"), &[]).await;
    assert_eq!(
        reply.body["message"],
        "个人 MCP API 密钥仅支持通过请求头传递，不能放入 URL 查询参数"
    );
    let forged = format!("mpm_{key_id}.{}", "B".repeat(43));
    let reply = call("/mcp", &[("x-api-key", &forged)]).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.body["message"], "个人 MCP API 密钥无效或已吊销");
    assert_eq!(reply.header("www-authenticate"), Some("Bearer"));
    let reply = call("/mcp", &[]).await;
    assert_eq!(reply.body["message"], "apikey 校验不通过");

    // 认证服务未注入时 503。
    let empty = mp_api::router(AppState::new(Arc::new(Health::default()), "/api/v1"));
    let reply = send(
        &empty,
        Request::get("/api/v1/auth/providers")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.body["message"], "认证服务尚未初始化");
}

// ---------------------------------------------------------------------------
// 启动补全 SUPERUSER
// ---------------------------------------------------------------------------

#[tokio::test]
async fn backfill_superuser_from_database() {
    let h = Harness::new("backfill", &[]).await;
    h.service.backfill_superuser().await.unwrap();
    assert_eq!(h.service.settings().superuser, "");
    assert!(
        h.initialize("root").await.body["success"]
            .as_bool()
            .unwrap()
    );
    // 模拟旧版本：配置里没有 SUPERUSER。
    h.service
        .settings_handle()
        .write()
        .unwrap()
        .update_setting("SUPERUSER", &PyValue::str(""));
    assert_eq!(h.service.settings().superuser, "");
    h.service.backfill_superuser().await.unwrap();
    assert_eq!(h.service.settings().superuser, "root");
    assert!(h.sandbox.app_env().contains("root"));
}
