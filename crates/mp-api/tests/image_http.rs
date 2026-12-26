//! 工单 #91 的图片代理接口契约回放（3 个接口）。
//!
//! `contracts/image/api.json` 由 `scripts/export_image_contract.py` 在 Python 版上导出。域名解析与图片站换成替身，逐项比较
//! 状态码、响应头、正文、发出的请求与磁盘缓存。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-image/tests/common/mod.rs"]
mod common;
#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::Path;
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use common::{Lookup, Script, TempDir, contract, decode, list, strings, text};
use http_body_util::BodyExt;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_auth::store::UserRecord;
use mp_auth::token::{Purpose, TokenClaims, create_access_token, unix_now};
use mp_config::{Environment, PyValue, Settings};
use mp_image::ImageProxy;
use mp_image::notification::build_wechat_image_url;
use mp_image::transport::TransportResponse;
use mp_library::MediaServerRuntime;
use mp_mediaserver::emby::ClientDeps;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;
use tower::ServiceExt;

const TMDB: &str = "https://image.tmdb.org/t/p/w500/a.jpg";

struct Harness {
    _db: TestDb,
    sandbox: TempDir,
    env: Environment,
    pool: PgPool,
    service: Arc<AuthService>,
    contract: Value,
}

impl Harness {
    async fn new(label: &str) -> Self {
        let contract = contract("api");
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO \"user\" (id, name, account_type, hashed_password, is_active, is_superuser, is_otp, \
             permissions, notification_identity) OVERRIDING SYSTEM VALUE \
             VALUES (1, 'user', 'local', '', true, false, false, '{}', 'user')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let sandbox = TempDir::new();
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
        let fixed = [
            ("FRONTEND_PATH", PyValue::str(format!("{root}/public"))),
            (
                "RESOURCE_SECRET_KEY",
                PyValue::str(text(&contract["secret"])),
            ),
        ];
        let settings = Settings::load_with(
            env.clone(),
            fixed.map(|(key, value)| (key.to_owned(), value)).to_vec(),
        )
        .unwrap();
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        Self {
            _db: db,
            sandbox,
            env,
            pool,
            service,
            contract,
        }
    }

    /// 按场景配置装配一套新的接口，解析与传输用替身。
    async fn app(&self, config: &Value, cache: &Path, transport: &Script) -> Router {
        {
            let mut current = self.service.settings_handle().write().unwrap();
            let mut settings = current.values().clone();
            settings.security_image_domains = strings(&config["domains"]);
            text(&config["tmdb"]).clone_into(&mut settings.tmdb_image_domain);
            settings.image_proxy_allowed_private_ranges = strings(&config["ranges"]);
            settings.github_proxy = config["github_proxy"].as_str().map(str::to_owned);
            settings.proxy_host = config["proxy"].as_str().map(str::to_owned);
            settings.global_image_cache = config["global_cache"] == true;
            *current = Settings::from_values(self.env.clone(), settings);
        }
        sqlx::query("TRUNCATE site RESTART IDENTITY CASCADE")
            .execute(&self.pool)
            .await
            .unwrap();
        for (i, site) in list(&config["sites"]).iter().enumerate() {
            sqlx::query("INSERT INTO site (name, domain, url) VALUES ($1, $2, $3)")
                .bind(format!("site-{i}"))
                .bind(site["domain"].as_str())
                .bind(site["url"].as_str())
                .execute(&self.pool)
                .await
                .unwrap();
        }
        // 类型不是 Emby，运行时只保留配置，不会去连接。
        let servers: Vec<Value> = list(&config["servers"])
            .iter()
            .enumerate()
            .map(|(i, config)| {
                json!({"name": format!("server-{i}"), "type": "plex", "enabled": true, "config": config})
            })
            .chain([json!({"name": "off", "type": "plex", "enabled": false, "config": {"host": "http://lan.example"}})])
            .collect();
        let servers = MediaServerRuntime::assemble(
            Value::Array(servers),
            Arc::new(|| None),
            ClientDeps::default(),
        );
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&self.service));
        state.set_mediaserver(servers.await);
        state.set_images(Arc::new(ImageProxy::with_ports(
            cache,
            Arc::new(Lookup::new(&self.contract["dns"])),
            Arc::new(transport.clone()),
        )));
        mp_api::router(state)
    }

    fn token(&self, purpose: Purpose) -> String {
        let user = UserRecord {
            id: 1,
            name: "user".into(),
            hashed_password: Some(String::new()),
            notification_identity: "user".into(),
            ..UserRecord::default()
        };
        let claims = TokenClaims {
            purpose,
            ..self.service.token_claims(&user, 1)
        };
        create_access_token(&self.service.token_config(), &claims, unix_now()).unwrap()
    }

    fn cookie(&self, token: &str) -> String {
        format!("{}={token}", self.service.cookie_name())
    }
}

fn uri(request: &Value) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    for (key, value) in request["query"].as_object().unwrap() {
        query.append_pair(key, text(value));
    }
    format!("{}?{}", text(&request["path"]), query.finish())
}

async fn send(app: &Router, uri: &str, headers: &[(&str, &str)]) -> Response {
    let mut request = Request::get(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Body::empty()).unwrap();
    app.clone().oneshot(request).await.unwrap()
}

async fn bytes(response: Response) -> Vec<u8> {
    let body = response.into_body().collect().await.unwrap();
    body.to_bytes().to_vec()
}

fn remote_reply(reply: &Value, samples: &Value) -> Option<TransportResponse> {
    let headers = |name: &str| {
        list(&reply["headers"])
            .iter()
            .filter(|h| h[0] == name)
            .map(|h| text(&h[1]).to_owned())
            .collect::<Vec<_>>()
    };
    (!reply.is_null()).then(|| TransportResponse {
        status: u16::try_from(reply["status"].as_u64().unwrap()).unwrap(),
        location: headers("location").pop(),
        set_cookie: headers("set-cookie"),
        body: samples
            .get(reply["body"].as_str().unwrap_or_default())
            .map(decode)
            .unwrap_or_default(),
    })
}

/// 磁盘缓存里的样本名。
fn cached(cache: &Path, samples: &Value) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(cache.join("images")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| {
            let content = std::fs::read(entry.unwrap().path()).unwrap();
            sample_name(samples, &content).unwrap_or_else(|| "<未知>".to_owned())
        })
        .collect();
    names.sort();
    names
}

fn sample_name(samples: &Value, content: &[u8]) -> Option<String> {
    let samples = samples.as_object().unwrap();
    let found = samples.iter().find(|(_, v)| decode(v) == content);
    found.map(|(name, _)| name.clone())
}

fn outbound(transport: &Script) -> Value {
    let mut requests = transport.requests.lock().unwrap();
    let requests = requests.drain(..).map(|r| {
        assert_eq!(r.user_agent, mp_config::NORMAL_USER_AGENT);
        json!({"url": r.url.as_str(), "proxy": r.proxy, "referer": r.referer, "timeout": r.timeout.as_secs(), "cookie": r.cookie})
    });
    requests.collect()
}

/// 期望的出站请求：地址统一成实际发出的写法，没有指定超时的是默认的 20 秒。
fn expected_outbound(requests: &Value) -> Value {
    let requests = list(requests).iter().map(|request| {
        let mut request = request.clone();
        let url = mp_http::Url::parse(text(&request["url"])).unwrap();
        request["url"] = json!(url.as_str());
        request["timeout"] = json!(request["timeout"].as_u64().unwrap_or(20));
        request
    });
    requests.collect()
}

/// 从列表里取走一个 `name`；没有时为假。
fn take(names: &mut Vec<Value>, name: &Value) -> bool {
    let found = names.iter().position(|item| item == name);
    found.map(|at| names.remove(at)).is_some()
}

#[tokio::test(flavor = "multi_thread")]
async fn image_api_matches_python_contract() {
    let harness = Harness::new("image_http").await;
    let samples = &harness.contract["samples"];
    let cookie = harness.cookie(&harness.token(Purpose::Resource));
    let mut failures = Vec::new();
    let mut total = 0;
    for (i, scenario) in list(&harness.contract["scenarios"]).iter().enumerate() {
        let mut transport = Script::default();
        for (url, replies) in scenario["remote"].as_object().unwrap() {
            let url = mp_http::Url::parse(url).unwrap();
            for reply in list(replies) {
                transport = transport.on(url.as_str(), remote_reply(reply, samples));
            }
        }
        let cache = harness.sandbox.0.join(format!("cache-{i}"));
        let app = harness.app(&scenario["config"], &cache, &transport).await;
        // 有意差异：没有要求缓存的请求不写磁盘；记下 Python 因此多写的文件。
        let (mut before, mut unwritten) = (Vec::new(), Vec::new());
        for (index, reply) in list(&scenario["replies"]).iter().enumerate() {
            total += 1;
            let mut request = reply["request"].clone();
            if scenario["name"] == "磁盘缓存" && index == 0 {
                request["query"]["cache"] = json!("true");
            }
            let request = &request;
            let mut headers = vec![("cookie", cookie.as_str())];
            if let Some(tag) = request["if_none_match"].as_str() {
                headers.push(("if-none-match", tag));
            }
            let response = send(&app, &uri(request), &headers).await;
            let status = response.status().as_u16();
            let headers: Map<String, Value> = response
                .headers()
                .iter()
                .map(|(name, value)| (name.to_string(), json!(value.to_str().unwrap())))
                .collect();
            let body = bytes(response).await;
            let actual_body = match sample_name(samples, &body).filter(|_| !body.is_empty()) {
                Some(name) => json!({"sample": name}),
                None => json!({"text": String::from_utf8_lossy(&body)}),
            };
            let actual = json!({
                "status": status, "headers": headers, "body": actual_body,
                "outbound": outbound(&transport), "cached": cached(&cache, samples),
            });
            let mut expected = json!({
                "status": reply["status"], "headers": reply["headers"], "body": reply["body"],
                "outbound": expected_outbound(&reply["outbound"]), "cached": reply["cached"],
            });
            let mut wanted: Vec<Value> = list(&reply["cached"]).to_vec();
            let path = text(&request["path"]);
            let plain = path.contains("/system/img/") && request["query"].get("cache").is_none();
            let global = scenario["config"]["global_cache"] == true;
            let by_setting = path.ends_with("/system/cache/image")
                || path.ends_with("/system/notification-image");
            if plain || by_setting && !global {
                let mut known = before.clone();
                unwritten.extend(
                    wanted
                        .iter()
                        .filter(|name| !take(&mut known, name))
                        .cloned(),
                );
            }
            before.clone_from(&wanted);
            for name in &unwritten {
                take(&mut wanted, name);
            }
            expected["cached"] = json!(wanted);
            if scenario["name"] == "磁盘缓存" {
                // 首次请求已改为写缓存，之后只有要求缓存的请求使用它，其余不改动磁盘。
                expected["cached"] = json!(["jpeg"]);
            }
            // 有意差异：括号不配对的地址按不允许访问处理，Python 抛 ValueError 返回 500。
            if reply["status"] == 500 {
                assert_eq!(request["query"]["imgurl"], "https://[");
                expected["status"] = json!(200);
                expected["headers"] = json!({"content-length": "0"});
                expected["body"] = json!({"text": ""});
            }
            if !same(&expected, &actual) {
                failures.push(format!(
                    "{}#{index} {request}\n  期望 {expected}\n  实际 {actual}",
                    text(&scenario["name"])
                ));
            }
        }
    }
    assert_eq!(harness.contract["meta"]["items"], total);
    assert!(
        failures.is_empty(),
        "{total} 项中 {} 项不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// JSON 正文按内容比较，其长度不比较。
fn same(expected: &Value, actual: &Value) -> bool {
    let json = |v: &Value| -> Option<Value> {
        serde_json::from_str::<Value>(v["body"]["text"].as_str()?)
            .ok()
            .filter(Value::is_object)
    };
    let (Some(a), Some(b)) = (json(expected), json(actual)) else {
        return expected == actual;
    };
    let strip = |v: &Value| {
        let mut v = v.clone();
        v["body"] = Value::Null;
        v["headers"]
            .as_object_mut()
            .unwrap()
            .shift_remove("content-length");
        v
    };
    a == b && strip(expected) == strip(actual)
}

/// 图片代理与缓存接口只认资源令牌 Cookie；没有它时不解析域名，也不发请求。
#[tokio::test(flavor = "multi_thread")]
async fn proxy_endpoints_require_a_resource_token() {
    let harness = Harness::new("image_auth").await;
    let sample = decode(&harness.contract["samples"]["png"]);
    let transport = Script::default().on(TMDB, Some(common::found(sample)));
    let cache = harness.sandbox.0.join("cache");
    let config = &harness.contract["scenarios"][0]["config"];
    let app = harness.app(config, &cache, &transport).await;
    let resource = harness.token(Purpose::Resource);
    let access = harness.token(Purpose::Authentication);
    let paths = [
        format!("/api/v1/system/img/false?imgurl={TMDB}"),
        format!("/api/v1/system/cache/image?url={TMDB}"),
    ];
    for path in &paths {
        for headers in [
            None,
            Some(("cookie", harness.cookie(&access))),
            Some(("cookie", harness.cookie(&format!("{resource}x")))),
            Some(("authorization", format!("Bearer {access}"))),
            Some(("authorization", format!("Bearer {resource}"))),
        ] {
            let headers: Vec<_> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
            let response = send(&app, path, &headers).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
        // 参数校验在鉴权之后。
        let bare = path.split('?').next().unwrap();
        let response = send(&app, bare, &[]).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{bare}");
    }
    assert!(transport.urls().is_empty());
    let cookie = harness.cookie(&resource);
    for path in &paths {
        let response = send(&app, path, &[("cookie", &cookie)]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    }
}

/// 通知图片不需要登录，但签名只换来抓取资格，内网地址照样拒绝；错误里不带地址。
#[tokio::test(flavor = "multi_thread")]
async fn notification_images_need_a_signature_and_a_safe_address() {
    let harness = Harness::new("image_notify").await;
    let sample = decode(&harness.contract["samples"]["jpeg"]);
    let poster = "https://img1.doubanio.com/view/photo/p1.jpg";
    let transport = Script::default().on(poster, Some(common::found(sample.clone())));
    let cache = harness.sandbox.0.join("cache");
    let config = &harness.contract["scenarios"][0]["config"];
    let app = harness.app(config, &cache, &transport).await;
    let secret = text(&harness.contract["secret"]);
    let build = |url: &str, secret: &str| {
        let url = build_wechat_image_url(url, "https://mp.example", "/api/v1", secret);
        url.replace("https://mp.example", "")
    };
    let response = send(&app, &build(poster, secret), &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(bytes(response).await, sample);
    for (path, status) in [
        (build(poster, "another-secret"), 404),
        (
            format!("/api/v1/system/notification-image?url={poster}"),
            404,
        ),
    ] {
        let response = send(&app, &path, &[]).await;
        assert_eq!(response.status().as_u16(), status, "{path}");
        let body = String::from_utf8(bytes(response).await).unwrap();
        assert!(!body.contains("doubanio"), "{body}");
    }
    assert_eq!(transport.urls().len(), 1);
}

/// 经真实连接返回的 304 不带长度，之后连接仍可复用。
#[tokio::test(flavor = "multi_thread")]
async fn not_modified_over_a_real_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let harness = Harness::new("image_304").await;
    let sample = decode(&harness.contract["samples"]["png"]);
    let transport = Script::default().on(TMDB, Some(common::found(sample)));
    let cache = harness.sandbox.0.join("cache");
    let config = &harness.contract["scenarios"][0]["config"];
    let app = harness.app(config, &cache, &transport).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let cookie = harness.cookie(&harness.token(Purpose::Resource));
    let path = format!("/api/v1/system/cache/image?url={TMDB}");
    let request = |close: &str| {
        format!(
            "GET {path} HTTP/1.1\r\nhost: localhost\r\ncookie: {cookie}\r\n\
             if-none-match: abb352fc970f944aa23ef3c6ba4383d7\r\n{close}\r\n"
        )
    };
    let both = format!("{}{}", request(""), request("connection: close\r\n"));
    stream.write_all(both.as_bytes()).await.unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    assert_eq!(reply.matches("HTTP/1.1 304").count(), 2, "{reply}");
    assert!(reply.ends_with("\r\n\r\n"));
    assert!(!reply.contains("content-length") && !reply.contains("transfer-encoding"));
}
