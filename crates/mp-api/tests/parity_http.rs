//! 与 Python 接口描述的逐项核对（工单 #96），对照 `contracts/api_docs/requests.json`：
//!
//! - 没有凭据、凭据无效时的响应；普通用户访问管理接口一律 403；
//! - 按接口描述逐处改坏的路径参数、查询参数与请求体，校验结果（位置、文案、类型、次序）与 Python 相同；
//! - `docs/p8-acceptance.md` 的统计与未实现接口清单与登记表一致，每个未实现的接口都有归类，每个已实现的接口都有
//!   200 响应的核对出处。
//!
//! 方法、路径、参数声明、鉴权依赖、集合语义与响应类型由 `readonly_http.rs` 的 `registered_routes_match_python_contract` 核对。
//! 除清单外需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use http_body_util::BodyExt;
use mp_api::registry::Guard;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use serde_json::{Value, json};
use support::TestDb;
use tower::ServiceExt;

const API_KEY: &str = "test-api-key-0123456789";
const PASSWORD: &str = "Passw0rd!";

fn repo_file(path: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
}

fn load_json(path: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(repo_file(path)).unwrap()).unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

/// 登记的接口，`方法 路径` 的写法；路径参数按接口文档的写法不带 `:path`。
fn implemented() -> impl Iterator<Item = (String, Guard)> {
    mp_api::routes::specs().iter().map(|spec| {
        let path = spec.full_path("/api/v1").replace(":path}", "}");
        (format!("{} {path}", spec.method), spec.guard)
    })
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

struct Harness {
    _db: TestDb,
    root: PathBuf,
    app: Router,
    service: Arc<AuthService>,
    admin: String,
    resource: String,
    user: String,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Harness {
    /// 只装配认证服务：被拒绝的请求到不了处理函数。对外请求的代理指向关闭的端口，出错时也不会访问网络。
    async fn new(label: &str) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let root = std::env::temp_dir().join(format!("mp-api-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for name in ["config", "secrets"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let directory = |name: &str| root.join(name).display().to_string();
        let env = Environment::new([
            ("CONFIG_DIR".to_owned(), directory("config")),
            ("MOVIEPILOT_SECRETS_DIR".to_owned(), directory("secrets")),
            ("HOME".to_owned(), root.display().to_string()),
        ]);
        let proxy = ("PROXY_HOST".to_owned(), PyValue::str("http://127.0.0.1:1"));
        let settings = Settings::load_with(env, vec![proxy]).unwrap();
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        let app = mp_api::router(state);
        let body = json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": API_KEY});
        let request = Request::post("/api/v1/login/initialization")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        assert_eq!(send(&app, request).await.status, StatusCode::OK);
        sqlx::query(
            "INSERT INTO \"user\" (name, account_type, hashed_password, is_active, is_superuser, is_otp, \
             permissions, notification_identity) SELECT 'alice', 'local', hashed_password, true, false, \
             false, '{}', 'alice-identity' FROM \"user\" WHERE name = 'admin'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let (admin, resource) = login(&app, "admin").await;
        let (user, _) = login(&app, "alice").await;
        Self {
            _db: db,
            root,
            app,
            service,
            admin,
            resource,
            user,
        }
    }
}

/// 登录令牌与资源令牌的 Cookie。
async fn login(app: &Router, username: &str) -> (String, String) {
    let request = Request::post("/api/v1/login/access-token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "username={username}&password={PASSWORD}"
        )))
        .unwrap();
    let reply = send(app, request).await;
    assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
    let cookie = reply.headers["set-cookie"].to_str().unwrap();
    (
        format!("Bearer {}", text(&reply.body["access_token"])),
        cookie.split(';').next().unwrap().to_owned(),
    )
}

/// 与契约里的一条响应比较；相同时为 `None`。
fn difference(expected: &Value, reply: &Reply) -> Option<String> {
    let status = expected["status"].as_u64().unwrap();
    let wanted = if status == 422 {
        let issues: Vec<Value> = expected["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|issue| json!({"location": issue[0], "message": issue[1], "error_type": issue[2]}))
            .collect();
        json!({"success": false, "message": "请求参数不正确", "data": issues})
    } else {
        expected["body"].clone()
    };
    let challenge = reply.headers.get("www-authenticate");
    let challenge = challenge.map(|value| value.to_str().unwrap());
    if u64::from(reply.status.as_u16()) == status
        && reply.body == wanted
        && challenge == expected["www_authenticate"].as_str()
    {
        return None;
    }
    Some(format!(
        "Python {status} {wanted}\n    Rust {} {}",
        reply.status, reply.body
    ))
}

fn report(problems: &[String]) {
    assert!(
        problems.is_empty(),
        "{} 处与 Python 不同：\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// 同一个接口的契约；不写进接口文档的兼容入口没有记录。
fn entry<'a>(contract: &'a Value, id: &str) -> Option<&'a Value> {
    contract["operations"].get(id)
}

#[tokio::test]
async fn credentials_are_checked_like_python() {
    let contract = load_json("contracts/api_docs/requests.json");
    let h = Harness::new("parity_credentials").await;
    let mut problems = Vec::new();
    let mut checked = 0;
    for (id, guard) in implemented() {
        let Some(entry) = entry(&contract, &id) else {
            continue;
        };
        let (method, template) = id.split_once(' ').unwrap();
        let path: String = template
            .split('/')
            .map(|part| if part.starts_with('{') { "1" } else { part })
            .collect::<Vec<_>>()
            .join("/");
        let request = || Request::builder().method(method);
        let anonymous = request().uri(&path).body(Body::empty()).unwrap();
        let invalid = request()
            .uri(format!("{path}?token=invalid&apikey=invalid"))
            .header("authorization", "Bearer invalid")
            .header("x-api-key", "invalid")
            .header("cookie", "MoviePilot=invalid")
            .body(Body::empty())
            .unwrap();
        for (name, request) in [("anonymous", anonymous), ("invalid", invalid)] {
            let expected = &entry[name];
            // 插件资源依赖 Python 的插件运行时，这里没有结果；由 `plugin_contract.rs` 按契约核对。
            if expected.get("unavailable").is_some() {
                assert_eq!(guard, Guard::PluginFile);
                continue;
            }
            // Python 放行的，这里只核对登记为公开，不执行端点。
            if expected.is_null() {
                if guard != Guard::Public {
                    problems.push(format!("{id}: Python 不要求凭据"));
                }
                continue;
            }
            if let Some(found) = difference(expected, &send(&h.app, request).await) {
                problems.push(format!("{id} {name}: {found}"));
            }
            checked += 1;
        }
        // 权限不足。
        if matches!(
            guard,
            Guard::Superuser | Guard::Administrator | Guard::ManageUser | Guard::DownloadViewer
        ) {
            let request = request()
                .uri(&path)
                .header("authorization", &h.user)
                .body(Body::empty())
                .unwrap();
            let reply = send(&h.app, request).await;
            let expected = json!({"success": false, "message": "用户权限不足", "data": null});
            if reply.status != StatusCode::FORBIDDEN || reply.body != expected {
                problems.push(format!("{id}: 普通用户 {} {}", reply.status, reply.body));
            }
        }
    }
    report(&problems);
    assert!(checked > 500, "只核对了 {checked} 条");
}

/// 有意差异：`CookieCloud` 用户 KEY 按官方 v3.3.10 放宽为 1–128 个字母、数字、`-` 与 `_`。
fn relax_cookiecloud_key(case: &mut Value) {
    if case["issues"][0][1] != "String should have at least 5 characters" {
        return;
    }
    let (message, kind) = if case["json"]["uuid"] == "" {
        (
            "String should have at least 1 character",
            "string_too_short",
        )
    } else {
        (
            "String should match pattern '^[a-zA-Z0-9_-]+$'",
            "string_pattern_mismatch",
        )
    };
    case["issues"][0][1] = json!(message);
    case["issues"][0][2] = json!(kind);
}

#[tokio::test]
async fn invalid_requests_are_rejected_like_python() {
    let contract = load_json("contracts/api_docs/requests.json");
    let h = Harness::new("parity_requests").await;
    {
        let mut settings = h.service.settings_handle().write().unwrap();
        let mut values = settings.values().clone();
        values.cookiecloud_enable_local = Some(true);
        *settings = Settings::from_values(settings.environment().clone(), values);
    }
    let mut problems = Vec::new();
    let mut checked = 0;
    for (id, _) in implemented() {
        let Some(entry) = entry(&contract, &id) else {
            continue;
        };
        let (method, _) = id.split_once(' ').unwrap();
        // 按 Python 拒绝匿名请求的文案选择凭据。
        let (header, credential) = match entry["anonymous"]["body"]["message"].as_str() {
            Some("resource token not found") => ("cookie", h.resource.as_str()),
            Some("Not authenticated") => ("authorization", h.admin.as_str()),
            _ => ("x-api-key", API_KEY),
        };
        for case in entry["cases"].as_array().unwrap() {
            let mut request = Request::builder()
                .method(method)
                .uri(text(&case["path"]))
                .header(header, credential);
            let mut body = Body::empty();
            if let Some(value) = case.get("json") {
                request = request.header("content-type", "application/json");
                body = Body::from(value.to_string());
            } else if let Some(media) = case["content_type"].as_str() {
                request = request.header("content-type", media);
            }
            let reply = send(&h.app, request.body(body).unwrap()).await;
            let mut case = case.clone();
            relax_cookiecloud_key(&mut case);
            let case = &case;
            if let Some(found) = difference(case, &reply) {
                problems.push(format!(
                    "{id} {} {} {}:\n    {found}",
                    text(&case["name"]),
                    text(&case["path"]),
                    case.get("json").map(Value::to_string).unwrap_or_default()
                ));
            }
            checked += 1;
        }
    }
    report(&problems);
    assert!(checked > 2000, "只核对了 {checked} 条");
}

// ---------------------------------------------------------------------------
// 阶段验收清单
// ---------------------------------------------------------------------------

const ACCEPTANCE: &str = "docs/p8-acceptance.md";
const BEGIN: &str = "<!-- 自动生成：开始 -->\n";
const END: &str = "<!-- 自动生成：结束 -->";

/// 没有实现的一类接口。
struct Remaining {
    title: &'static str,
    reason: &'static str,
    /// 已裁定不移植；这些接口若被实现，测试报错。
    dropped: bool,
    operations: &'static [&'static str],
}

const REMAINING: &[Remaining] = &[
    Remaining {
        title: "所有者裁定不移植：GitHub 授权登录",
        reason: "2026-12-22 裁定；仍可在配置里填写 `GITHUB_TOKEN`",
        dropped: true,
        operations: &[
            "POST /api/v1/github/auth/manual",
            "POST /api/v1/github/auth/poll",
            "POST /api/v1/github/auth/start",
            "DELETE /api/v1/github/auth/token",
            "POST /api/v1/login/github-auth/manual",
            "POST /api/v1/login/github-auth/poll",
            "POST /api/v1/login/github-auth/start",
            "GET /api/v1/login/github-auth/status",
            "DELETE /api/v1/login/github-auth/token",
        ],
    },
    Remaining {
        title: "所有者裁定不移植：账号密码登录取 Cookie",
        reason: "2026-12-24 裁定（#118）去掉内置浏览器；Cookie 靠 CookieCloud 同步或手动更新",
        dropped: true,
        operations: &[
            "GET /api/v1/site/cookie/{site_id}",
            "POST /api/v1/site/cookie/{site_id}",
        ],
    },
    Remaining {
        title: "所有者裁定不移植：版本列表",
        reason: "2026-12-22 裁定",
        dropped: true,
        operations: &["GET /api/v1/system/versions"],
    },
    Remaining {
        title: "所有者裁定不移植：插件市场",
        reason: "2026-12-22 裁定不要插件市场，所有者在用的插件编进程序",
        dropped: true,
        operations: &[
            "GET /api/v1/plugin/history/{plugin_id}",
            "GET /api/v1/plugin/install/{plugin_id}",
            "POST /api/v1/plugin/instance/{instance_id}/purge",
            "DELETE /api/v1/plugin/instances/{plugin_id}/{instance_id}/default_target",
            "PUT /api/v1/plugin/instances/{plugin_id}/{instance_id}/default_target",
            "GET /api/v1/plugin/rating",
            "GET /api/v1/plugin/rating/{plugin_id}",
            "POST /api/v1/plugin/rating/{plugin_id}",
            "GET /api/v1/plugin/readme/{plugin_id}",
            "GET /api/v1/plugin/releases/{plugin_id}",
            "GET /api/v1/plugin/source/{plugin_id}",
            "POST /api/v1/plugin/source/{plugin_id}",
            "POST /api/v1/plugin/source/{plugin_id}/install",
            "GET /api/v1/plugin/source/{plugin_id}/options",
            "GET /api/v1/plugin/statistic",
            "DELETE /api/v1/plugin/{plugin_id}",
            "POST /api/v1/system/setting/PLUGIN_MARKET/sync-wiki",
        ],
    },
    Remaining {
        title: "工单 #95：MCP",
        reason: "同属 P8，合并后重新生成本清单",
        dropped: false,
        operations: &[
            "DELETE /api/v1/mcp",
            "POST /api/v1/mcp",
            "GET /api/v1/mcp/keys",
            "POST /api/v1/mcp/keys",
            "GET /api/v1/mcp/keys/users/{user_id}",
            "DELETE /api/v1/mcp/keys/users/{user_id}/{key_id}",
            "DELETE /api/v1/mcp/keys/{key_id}",
            "GET /api/v1/mcp/tools",
            "POST /api/v1/mcp/tools/call",
            "GET /api/v1/mcp/tools/{tool_name}",
            "GET /api/v1/mcp/tools/{tool_name}/schema",
        ],
    },
];

/// 200 响应没有契约回放、也不在 `readonly_http.rs` 的 GET 校验范围内的接口，以及核对它们的测试文件。
const CHECKED_BY_TEST: &[(&str, &str)] = &[
    ("DELETE /api/v1/mcp", "mcp_http.rs"),
    ("DELETE /api/v1/transfer/queue", "transfer_queue_http.rs"),
    ("GET /api/v1/system/message", "message_http.rs"),
    (
        "GET /api/v1/system/progress/{process_type}",
        "system_ops_http.rs",
    ),
    ("GET /health/live", "readonly_http.rs"),
    ("GET /health/ready", "readonly_http.rs"),
    ("POST /api/v1/auth/exchange", "auth_http.rs"),
    ("POST /api/v1/login/access-token", "readonly_http.rs"),
    ("POST /api/v1/login/initialization", "auth_http.rs"),
    ("POST /api/v1/mcp", "mcp_http.rs"),
    ("POST /api/v1/mfa/otp/disable", "readonly_http.rs"),
    ("POST /api/v1/mfa/otp/generate", "readonly_http.rs"),
    ("POST /api/v1/mfa/otp/verify", "readonly_http.rs"),
    (
        "POST /api/v1/mfa/passkey/authenticate/finish",
        "auth_http.rs",
    ),
    (
        "POST /api/v1/mfa/passkey/authenticate/start",
        "readonly_http.rs",
    ),
    ("POST /api/v1/mfa/passkey/delete", "auth_http.rs"),
    ("POST /api/v1/mfa/passkey/register/finish", "auth_http.rs"),
    (
        "POST /api/v1/mfa/passkey/register/start",
        "readonly_http.rs",
    ),
    ("POST /api/v1/system/update/check", "readonly_http.rs"),
    ("POST /api/v1/system/update/download", "readonly_http.rs"),
    ("POST /api/v1/system/update/install", "readonly_http.rs"),
];

/// 录制外部服务或内部步骤的契约，里面的路径不是本程序的接口。
const FOREIGN: &[&str] = &[
    "corpus",
    "douban",
    "emby",
    "fanart",
    "notify",
    "openapi",
    "qbittorrent",
    "site_userdata",
    "sitebridge",
    "tmdb",
    "torrent",
];

/// 从契约里找出有成功响应（200 或 307）的接口。请求写在 `request`、`http` 或对象本身，响应写在 `response`、`result`、
/// `reply`、`expected` 或对象本身；也有请求与响应分成等长的两列的。
struct Replayed<'a> {
    routes: &'a [(String, String)],
    found: BTreeSet<String>,
}

impl Replayed<'_> {
    fn operation(&self, value: &Value) -> Option<String> {
        let (method, path) = match value {
            Value::Object(_) => (
                value["method"].as_str().unwrap_or("GET"),
                value["path"].as_str().or(value["url"].as_str())?,
            ),
            Value::Array(items) => (items.first()?.as_str()?, items.get(1)?.as_str()?),
            _ => return None,
        };
        // 用例里的占位写成 `{名称:取值}`，取值可含斜杠。
        let path = match (path.find('{'), path.rfind('}')) {
            (Some(start), Some(end)) if start < end => {
                format!("{}1{}", &path[..start], &path[end + 1..])
            }
            _ => path.to_owned(),
        };
        let path = path.split('?').next()?;
        let matches = |template: &str, path: &str| {
            let (mut parts, mut names) = (path.split('/'), template.split('/'));
            loop {
                match (names.next(), parts.next()) {
                    (None, None) => return true,
                    (Some(name), Some(part)) if name.ends_with(":path}") => {
                        return !part.is_empty();
                    }
                    (Some(name), Some(part)) if name.starts_with('{') && !part.is_empty() => {}
                    (Some(name), Some(part)) if name == part => {}
                    _ => return false,
                }
            }
        };
        let prefixed = format!("/api/v1{path}");
        [path, &prefixed].iter().find_map(|path| {
            let mut routes = self.routes.iter();
            let found = routes.find(|(verb, template)| verb == method && matches(template, path));
            found.map(|(verb, template)| format!("{verb} {template}"))
        })
    }

    fn status(value: &Value) -> Option<u64> {
        let own = value["status"].as_u64().or(value["status_code"].as_u64());
        own.or_else(|| {
            let mut keys = ["response", "result", "reply", "expected"].iter();
            keys.find_map(|key| value.get(*key).and_then(Self::status))
        })
    }

    fn record(&mut self, request: &Value, response: &Value) {
        let request = ["request", "http", "step"]
            .iter()
            .find_map(|key| request.get(*key))
            .unwrap_or(request);
        if matches!(Self::status(response), Some(200 | 307)) {
            self.found.extend(self.operation(request));
        }
    }

    fn scan(&mut self, value: &Value) {
        match value {
            Value::Object(fields) => {
                self.record(value, value);
                for requests in ["requests", "steps", "exchanges"] {
                    for responses in ["responses", "results", "replies", "expected"] {
                        let columns = (value[requests].as_array(), value[responses].as_array());
                        if let (Some(requests), Some(responses)) = columns
                            && requests.len() == responses.len()
                        {
                            for (request, response) in requests.iter().zip(responses) {
                                self.record(request, response);
                            }
                        }
                    }
                }
                fields.values().for_each(|field| self.scan(field));
            }
            Value::Array(items) => items.iter().for_each(|item| self.scan(item)),
            _ => {}
        }
    }
}

fn json_files(directory: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if !FOREIGN.contains(&path.file_name().unwrap().to_str().unwrap()) {
                json_files(&path, found);
            }
        } else if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            found.push(path);
        }
    }
}

/// Python 的全部接口：`方法 路径` → 路由记录。
fn python_routes() -> BTreeMap<String, Value> {
    let routes = load_json("contracts/openapi/routes.json")["routes"].take();
    let Value::Array(routes) = routes else {
        unreachable!()
    };
    let id = |route: &Value| format!("{} {}", text(&route["method"]), text(&route["path"]));
    routes
        .into_iter()
        .map(|route| (id(&route), route))
        .collect()
}

/// 每个已实现接口的 200 响应由什么核对。
struct Evidence {
    replayed: usize,
    schema: usize,
    by_test: Vec<(&'static str, &'static str)>,
}

/// 收集出处；找不到的写进 `problems`。
fn evidence(
    done: &BTreeSet<String>,
    python: &BTreeMap<String, Value>,
    problems: &mut Vec<String>,
) -> Evidence {
    let mut routes: Vec<(String, String)> = python
        .keys()
        .map(|id| id.split_once(' ').unwrap())
        .map(|(method, path)| (method.to_owned(), path.to_owned()))
        .collect();
    // 固定路径优先于带参数的路径。
    routes.sort_by_key(|(_, path)| path.matches('{').count());
    let mut replayed = Replayed {
        routes: &routes,
        found: BTreeSet::new(),
    };
    let mut files = Vec::new();
    json_files(&repo_file("contracts"), &mut files);
    for file in files {
        let content = std::fs::read_to_string(&file).unwrap();
        replayed.scan(&serde_json::from_str(&content).unwrap());
    }
    let mut result = Evidence {
        replayed: 0,
        schema: 0,
        by_test: Vec::new(),
    };
    for id in done {
        let listed = CHECKED_BY_TEST
            .iter()
            .find(|(operation, _)| operation == id);
        let resource = |spec: &&mp_api::registry::RouteSpec| {
            matches!(
                spec.guard,
                Guard::ResourceToken | Guard::ResourceSuperuser | Guard::PluginFile
            ) && *id == format!("{} {}", spec.method, spec.full_path("/api/v1"))
        };
        // `readonly_http.rs` 的 `responses_match_openapi_and_guards_hold` 按响应模型校验的接口。
        let by_schema = id.starts_with("GET /api/v1/")
            && python[id]["in_openapi"] == true
            && !mp_api::routes::specs().iter().any(|spec| resource(&spec));
        if let Some(listed) = listed {
            let path = listed.0.split_once(' ').unwrap().1;
            let path = path.trim_start_matches("/api/v1");
            let path = path.split('{').next().unwrap();
            let file = repo_file("crates/mp-api/tests").join(listed.1);
            let content = std::fs::read_to_string(&file).unwrap_or_default();
            if !content.contains(path) {
                problems.push(format!("{id}：{} 里没有这个接口", listed.1));
            }
            result.by_test.push(*listed);
        } else if replayed.found.contains(id) {
            result.replayed += 1;
        } else if by_schema {
            result.schema += 1;
        } else {
            problems.push(format!(
                "{id}：没有 200 响应的核对出处，补契约回放，或写测试并登记到 CHECKED_BY_TEST"
            ));
        }
    }
    result
}

/// 清单里自动生成的部分。
fn acceptance_text(problems: &mut Vec<String>) -> String {
    let python = python_routes();
    let mut done: BTreeSet<String> = mp_api::routes::specs()
        .iter()
        .map(|spec| format!("{} {}", spec.method, spec.full_path("/api/v1")))
        .collect();
    done.extend(["GET /health/live", "GET /health/ready"].map(str::to_owned));

    let mut classified = BTreeSet::new();
    let mut summary = String::new();
    let mut details = String::new();
    for group in REMAINING {
        let mut left = 0;
        let mut rows = String::new();
        for id in group.operations {
            if !python.contains_key(*id) {
                problems.push(format!("{id}：Python 没有这个接口"));
            }
            if !classified.insert((*id).to_owned()) {
                problems.push(format!("{id}：重复归类"));
            }
            if done.contains(*id) {
                if group.dropped {
                    problems.push(format!("{id}：已裁定不移植，却登记了路由"));
                }
                continue;
            }
            left += 1;
            let _ = writeln!(rows, "- `{id}`");
        }
        if left > 0 {
            let _ = writeln!(summary, "| {} | {left} |", group.title);
            let _ = write!(
                details,
                "\n### {}（{left}）\n\n{}。\n\n{rows}",
                group.title, group.reason
            );
        }
    }
    for id in python.keys() {
        if !done.contains(id) && !classified.contains(id) {
            problems.push(format!("{id}：没有实现，也没有归类"));
        }
    }

    let evidence = evidence(&done, &python, problems);
    let requests = load_json("contracts/api_docs/requests.json");
    let covered: Vec<&Value> = implemented()
        .filter_map(|(id, _)| requests["operations"].get(&id))
        .collect();
    let refused = |name: &str| {
        covered
            .iter()
            .filter(|entry| !entry[name].is_null())
            .count()
    };
    let cases: usize = covered
        .iter()
        .map(|entry| entry["cases"].as_array().unwrap().len())
        .sum();
    let mut output = format!(
        "## 接口数\n\n| 项目 | 接口 |\n|---|---|\n| Python 全部 | {} |\n| 已实现 | {} |\n{summary}",
        python.len(),
        done.len()
    );
    let _ = write!(
        output,
        "\n## 核对内容\n\n| 核对项 | 范围 | 测试 |\n|---|---|---|\n\
         | 方法、路径、鉴权依赖、集合与分页、响应类型、路径参数、查询参数 | 全部 {} 个登记的接口 | `readonly_http.rs` |\n\
         | 没有凭据与凭据无效时的响应 | {} 个与 {} 个接口 | `parity_http.rs` |\n\
         | 改坏的参数与请求体的校验结果（位置、文案、类型、次序） | {} 个接口的 {cases} 条请求 | `parity_http.rs` |\n\
         | 200 响应：回放 Python 录制的契约 | {} 个 | 各模块的测试 |\n\
         | 200 响应：按 Python 的响应模型校验 | {} 个 | `readonly_http.rs` |\n\
         | 200 响应：下表单独列出 | {} 个 | 见下表 |\n\
         | 接口文档 | 只列已实现的接口，描述与 Python 相同 | `api_docs_http.rs` |\n\n\
         单独核对 200 响应的接口：\n\n| 接口 | 测试 |\n|---|---|\n",
        done.len() - 2,
        refused("anonymous"),
        refused("invalid"),
        covered
            .iter()
            .filter(|entry| entry["cases"] != json!([]))
            .count(),
        evidence.replayed,
        evidence.schema,
        evidence.by_test.len(),
    );
    for (id, file) in evidence.by_test {
        let _ = writeln!(output, "| `{id}` | `{file}` |");
    }
    let _ = write!(output, "\n## 没有实现的接口\n{details}");
    output
}

#[test]
fn acceptance_file_is_current() {
    let mut problems = Vec::new();
    let expected = acceptance_text(&mut problems);
    assert!(
        problems.is_empty(),
        "阶段验收清单有遗漏：\n{}",
        problems.join("\n")
    );
    let path = repo_file(ACCEPTANCE);
    let current = std::fs::read_to_string(&path).unwrap();
    let (before, rest) = current.split_once(BEGIN).unwrap();
    let (generated, after) = rest.split_once(END).unwrap();
    if std::env::var_os("MOVIEPILOT_UPDATE_COVERAGE").is_some() {
        std::fs::write(&path, format!("{before}{BEGIN}{expected}{END}{after}")).unwrap();
        return;
    }
    assert_eq!(
        generated, expected,
        "{ACCEPTANCE} 与登记表不一致：运行 scripts/update_api_docs.sh 重新生成"
    );
}
