//! 只读接口的契约测试（工单 #28）：
//!
//! - (a) 路由契约：每条登记的路由都在 `contracts/openapi/routes.json` 里，方法、路径、查询参数
//!   （名称、必填、类型、范围）、鉴权依赖、集合语义与响应类型一致；再在真实路由上验证鉴权行为
//!   （无凭据 401、普通用户访问管理接口 403）。
//! - (b) 响应契约：临时库上按 Python 全新安装的初始数据播种，逐个调用已实现的 GET 接口，响应体按
//!   `openapi.json` 的 200 响应 JSON Schema 校验。
//! - (c) 覆盖清单：`docs/api-coverage.json` 必须与登记表一致（`MOVIEPILOT_UPDATE_COVERAGE=1` 时重写），
//!   `scripts/check_contracts.py` 另行校验清单内的路由都在 `routes.json` 里。
//!
//! (b) 与鉴权行为需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-plugin/tests/support/doubles.rs"]
mod doubles;
#[path = "../../mp-site-access/tests/support/mod.rs"]
mod fakes;
#[path = "../../mp-plugin/tests/support/host.rs"]
mod host;
#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use mp_api::media::MediaCatalog;
use mp_api::query::Kind;
use mp_api::recognize::{BoxFuture, MediaRecognizer, MetaQuery};
use mp_api::registry::{Guard, RouteSpec};
use mp_api::response::CollectionMode;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_plugin::PluginStore;
use mp_plugin::runtime::{PluginRuntime, RuntimeParts};
use mp_recognize::{PersonGroup, SearchSources};
use serde_json::{Map, Value, json};
use support::TestDb;
use tower::ServiceExt;

/// 合成的闭源资源包接口：认证站点、站点目录为空，任意站点都有一个分类。
#[derive(Debug)]
struct StubSites;

impl mp_resource::service::SitesApi for StubSites {
    fn auth_level(
        &self,
    ) -> mp_resource::transport::BoxFuture<'_, Result<i64, mp_sitebridge::BridgeError>> {
        Box::pin(async { Ok(2) })
    }
    fn authsites(
        &self,
    ) -> mp_resource::transport::BoxFuture<'_, Result<Value, mp_sitebridge::BridgeError>> {
        Box::pin(async { Ok(json!({})) })
    }
    fn indexsites(
        &self,
    ) -> mp_resource::transport::BoxFuture<'_, Result<Value, mp_sitebridge::BridgeError>> {
        Box::pin(async { Ok(json!({})) })
    }
    fn indexer<'a>(
        &'a self,
        _domain: &'a str,
    ) -> mp_resource::transport::BoxFuture<'a, Result<Value, mp_sitebridge::BridgeError>> {
        Box::pin(async {
            Ok(json!({"category": {"movie": [{"id": 1, "cat": "Movies", "desc": "电影"}]}}))
        })
    }
    fn indexers(
        &self,
    ) -> mp_resource::transport::BoxFuture<'_, Result<Vec<Value>, mp_sitebridge::BridgeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn check<'a>(
        &'a self,
        _domain: &'a str,
    ) -> mp_resource::transport::BoxFuture<'a, Result<(bool, String), mp_sitebridge::BridgeError>>
    {
        Box::pin(async { Ok((false, String::new())) })
    }
    fn check_user<'a>(
        &'a self,
        _site: Option<&'a str>,
        _params: Option<Value>,
    ) -> mp_resource::transport::BoxFuture<'a, Result<(bool, String), mp_sitebridge::BridgeError>>
    {
        Box::pin(async { Ok((false, String::new())) })
    }
}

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

fn openapi() -> &'static Value {
    static DOC: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    DOC.get_or_init(|| load_json("contracts/openapi/openapi.json"))
}

fn routes_json() -> &'static Value {
    static DOC: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    DOC.get_or_init(|| load_json("contracts/openapi/routes.json"))
}

fn full_path(spec: &RouteSpec) -> String {
    spec.full_path("/api/v1")
}

fn route_entry(spec: &RouteSpec) -> Option<&'static Value> {
    let path = full_path(spec);
    routes_json()["routes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["method"] == spec.method.as_str() && r["path"] == path.as_str())
}

fn operation(spec: &RouteSpec) -> &'static Value {
    &openapi()["paths"][full_path(spec)][spec.method.as_str().to_lowercase()]
}

/// 声明查询参数的操作。不在 `OpenAPI` 中的兼容入口（`include_in_schema=False`）没有参数记录，取同一端点函数的公开
/// 操作：参数由函数签名决定，两者相同。
fn documented_operation(spec: &RouteSpec, entry: &Value) -> &'static Value {
    let shared = routes_json()["routes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["endpoint"] == entry["endpoint"] && r["in_openapi"] == true);
    match shared {
        Some(shared) if entry["in_openapi"] == false => {
            let method = shared["method"].as_str().unwrap().to_lowercase();
            &openapi()["paths"][shared["path"].as_str().unwrap()][method]
        }
        _ => operation(spec),
    }
}

// ---------------------------------------------------------------------------
// (a) 路由契约
// ---------------------------------------------------------------------------

/// `anyOf` 中非 `null` 的分支。
fn non_null_schema(schema: &Value) -> &Value {
    schema["anyOf"]
        .as_array()
        .and_then(|options| options.iter().find(|o| o["type"] != "null"))
        .unwrap_or(schema)
}

/// 枚举引用组件：固定成员（`enum`），或可扩展来源（`examples` 列出内置成员）。
fn enum_members(schema: &Value, members: &[&str]) -> bool {
    let component = schema["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("#/components/schemas/"))
        .map_or(&Value::Null, |name| {
            &openapi()["components"]["schemas"][name]
        });
    component["enum"] == json!(members) || component["examples"] == json!(members)
}

/// 参数类型与 openapi 里的约束是否一致。
fn kind_matches(kind: Kind, schema: &Value) -> bool {
    match kind {
        Kind::Int { ge, le } => {
            schema["type"] == "integer"
                && schema["minimum"].as_i64() == ge
                && schema["maximum"].as_i64() == le
        }
        Kind::Bool => schema["type"] == "boolean",
        Kind::Str => {
            schema["type"] == "string"
                && schema.get("const").is_none()
                && schema.get("maxLength").is_none()
        }
        Kind::BoundedStr { max_length } => {
            schema["type"] == "string"
                && schema["maxLength"].as_u64() == u64::try_from(max_length).ok()
        }
        Kind::StrList => schema["type"] == "array" && schema["items"]["type"] == "string",
        Kind::Literal(allowed) => {
            allowed.len() == 1 && schema["const"] == allowed[0] || schema["enum"] == json!(allowed)
        }
        Kind::Enum { members, .. } | Kind::CheckedEnum { members, .. } => {
            enum_members(schema, members)
        }
        Kind::EnumList { members, .. } => {
            schema["type"] == "array" && enum_members(&schema["items"], members)
        }
        Kind::Trimmed { max_length, .. } => {
            schema["type"] == "string"
                && schema["minLength"] == 1
                && schema["maxLength"].as_u64() == u64::try_from(max_length).ok()
        }
        Kind::PositiveInt => {
            schema["type"] == "integer" && schema["exclusiveMinimum"].as_i64() == Some(0)
        }
        Kind::Matched(pattern) => schema["type"] == "string" && schema["pattern"] == pattern.source,
        Kind::DateTime => schema["type"] == "string" && schema["format"] == "date-time",
        Kind::Uuid => schema["type"] == "string" && schema["format"] == "uuid",
    }
}

#[test]
fn registered_routes_match_python_contract() {
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for spec in mp_api::routes::contract_specs() {
        let id = format!("{} {}", spec.method, full_path(spec));
        if !seen.insert(id.clone()) {
            problems.push(format!("{id}: 重复登记"));
        }
        let Some(entry) = route_entry(spec) else {
            problems.push(format!("{id}: routes.json 中没有这个操作"));
            continue;
        };
        // 鉴权依赖：去掉模块前缀与 `_async` 后缀后按集合比较。
        let python: BTreeSet<String> = entry["auth"]["guards"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| {
                let name = g.as_str().unwrap();
                let name = name.rsplit(':').next().unwrap();
                name.trim_end_matches("_async").to_owned()
            })
            .collect();
        let rust: BTreeSet<String> = spec
            .guard
            .python_names()
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        if python != rust {
            problems.push(format!("{id}: 鉴权依赖 Python {python:?} / Rust {rust:?}"));
        }
        // 集合语义。
        let collection = &entry["collection"];
        let (is_collection, optional) = match spec.collection {
            None => (false, false),
            Some(CollectionMode::Optional) => (true, true),
            Some(CollectionMode::Plain { .. }) => (true, false),
        };
        if collection["is_collection"] != is_collection
            || collection["optional_pagination"] != optional
        {
            problems.push(format!(
                "{id}: 集合语义 {collection} / Rust {:?}",
                spec.collection
            ));
        }
        // 响应类型：JSON、SSE（消息流、搜索与处理进度、日志）、二进制（存储文件下载、图片）、纯文本（CookieCloud
        // 服务说明）与 HTML（接口文档页）。
        let kind = entry["response"]["kind"].as_str().unwrap();
        let expected = match spec.path {
            // 契约按声明的媒体类型归类；日志在 `length=-1` 时是纯文本。
            "/system/message"
            | "/search/title/stream"
            | "/search/media/{media_id}/stream"
            | "/system/logging"
            | "/system/progress/{process_type}"
            | "/subscribe/{subscription_id}/logs" => "sse",
            "/storage/download"
            | "/storage/image"
            | "/system/img/{proxy}"
            | "/system/cache/image"
            | "/system/notification-image"
            | "/system/logging/download/{name}"
            | "/subscribe/{subscription_id}/logs/download"
            | "/plugin/file/{plugin_id}/{filepath:path}" => "binary",
            "/cookiecloud/" => "text",
            "/mcp" if spec.method == Method::DELETE => "empty",
            "/docs" | "/docs/oauth2-redirect" | "/redoc" => "html",
            _ => "json",
        };
        if kind != expected {
            problems.push(format!("{id}: 响应类型 {kind}"));
        }
        // 声明了路径参数的，必须全部声明且约束一致。
        let path_parameters: Vec<&Value> = operation(spec)["parameters"]
            .as_array()
            .map(|p| p.iter().filter(|p| p["in"] == "path").collect())
            .unwrap_or_default();
        if !spec.path_params.is_empty() {
            let same = path_parameters.len() == spec.path_params.len()
                && spec
                    .path_params
                    .iter()
                    .zip(&path_parameters)
                    .all(|(param, python)| {
                        python["name"] == param.name && kind_matches(param.kind, &python["schema"])
                    });
            if !same {
                problems.push(format!("{id}: 路径参数 {path_parameters:?}"));
            }
        }
        // 查询参数：名称、顺序、必填、类型与范围。
        let parameters: Vec<&Value> = documented_operation(spec, entry)["parameters"]
            .as_array()
            .map(|p| p.iter().filter(|p| p["in"] == "query").collect())
            .unwrap_or_default();
        let names: Vec<&str> = parameters
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        // 有意差异：文件列表多一个可选的 `case_sensitive`（官方 v3.3.10 新增），契约里没有。
        let query: Vec<_> = spec
            .query
            .iter()
            .filter(|p| !(spec.path == "/storage/list" && p.name == "case_sensitive"))
            .collect();
        let rust_names: Vec<&str> = query.iter().map(|p| p.name).collect();
        if names != rust_names {
            problems.push(format!(
                "{id}: 查询参数 Python {names:?} / Rust {rust_names:?}"
            ));
            continue;
        }
        for (param, python) in query.into_iter().zip(&parameters) {
            let required = python["required"].as_bool().unwrap_or(false);
            if required != param.required {
                problems.push(format!("{id}: 参数 {} 必填性不一致", param.name));
            }
            let schema = non_null_schema(&python["schema"]);
            // `str | int` 的参数按文本读取，取值与 Python 相同。
            let union = python["schema"]["anyOf"].as_array();
            let text = union.is_some_and(|kinds| kinds.contains(&json!({"type": "string"})));
            let ok = kind_matches(param.kind, schema) || matches!(param.kind, Kind::Str) && text;
            if !ok {
                problems.push(format!(
                    "{id}: 参数 {} 类型 {:?} 与 {schema}",
                    param.name, param.kind
                ));
            }
        }
    }
    // 契约之外的接口：确实登记了，也确实不在契约里。
    let known: BTreeSet<String> = mp_api::routes::contract_specs()
        .map(|spec| format!("{} {}", spec.method, spec.path))
        .collect();
    for id in mp_api::routes::BEYOND_CONTRACT {
        let spec = mp_api::routes::specs()
            .iter()
            .find(|spec| format!("{} {}", spec.method, spec.path) == **id);
        if known.contains(*id) || spec.is_none_or(|spec| route_entry(spec).is_some()) {
            problems.push(format!("{id}: 不该列在 BEYOND_CONTRACT"));
        }
    }
    assert!(
        problems.is_empty(),
        "路由契约不一致：\n{}",
        problems.join("\n")
    );
}

// ---------------------------------------------------------------------------
// (c) 覆盖清单
// ---------------------------------------------------------------------------

#[test]
fn coverage_file_is_current() {
    let routes = routes_json()["routes"].as_array().unwrap();
    let total = routes.len();
    let mut implemented: BTreeSet<String> = mp_api::routes::contract_specs()
        .map(|spec| format!("{} {}", spec.method, full_path(spec)))
        .collect();
    implemented.insert("GET /health/live".to_owned());
    implemented.insert("GET /health/ready".to_owned());
    let mut by_prefix: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for route in routes {
        let path = route["path"].as_str().unwrap();
        let prefix = path.strip_prefix("/api/v1/").map_or_else(
            || path.to_owned(),
            |rest| format!("/api/v1/{}", rest.split('/').next().unwrap_or_default()),
        );
        let entry = by_prefix.entry(prefix).or_default();
        entry.1 += 1;
        if implemented.contains(&format!("{} {path}", route["method"].as_str().unwrap())) {
            entry.0 += 1;
        }
    }
    let document = json!({
        "meta": {
            "generator": "crates/mp-api/tests/readonly_http.rs（MOVIEPILOT_UPDATE_COVERAGE=1 cargo test -p mp-api --test readonly_http coverage 重写）",
            "routes_source": "contracts/openapi/routes.json",
            "routes_sha": openapi()["x-moviepilot-export"]["git"]["sha"],
        },
        "summary": {
            "total": total,
            "implemented": implemented.len(),
            "by_prefix": by_prefix
                .iter()
                .map(|(prefix, (done, all))| (prefix.clone(), json!([done, all])))
                .collect::<serde_json::Map<_, _>>(),
        },
        "implemented": implemented,
    });
    let text = format!("{}\n", serde_json::to_string_pretty(&document).unwrap());
    let path = repo_file("docs/api-coverage.json");
    if std::env::var_os("MOVIEPILOT_UPDATE_COVERAGE").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &text).unwrap();
    }
    let current = std::fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(
        current, text,
        "docs/api-coverage.json 与登记表不一致，用 MOVIEPILOT_UPDATE_COVERAGE=1 重写"
    );
}

// ---------------------------------------------------------------------------
// JSON Schema（openapi 子集）校验
// ---------------------------------------------------------------------------

fn resolve(schema: &Value) -> &Value {
    match schema["$ref"].as_str() {
        Some(reference) => {
            let name = reference.rsplit('/').next().unwrap();
            resolve(&openapi()["components"]["schemas"][name])
        }
        None => schema,
    }
}

fn validate(schema: &Value, value: &Value, path: &str, errors: &mut Vec<String>) {
    let schema = resolve(schema);
    if let Some(options) = schema["anyOf"].as_array().or(schema["oneOf"].as_array()) {
        // 任一分支通过即可；都不通过时报告错误最少的分支，便于定位。
        let best = options
            .iter()
            .map(|option| {
                let mut sub = Vec::new();
                validate(option, value, path, &mut sub);
                sub
            })
            // 顶层类型就不符的分支排在后面。
            .min_by_key(|sub| {
                let wrong_type = sub
                    .iter()
                    .any(|e| e.starts_with(&format!("{path}: 类型应为")));
                (wrong_type, sub.len())
            })
            .unwrap_or_default();
        errors.extend(best);
        return;
    }
    if let Some(all) = schema["allOf"].as_array() {
        for option in all {
            validate(option, value, path, errors);
        }
    }
    if let Some(constant) = schema.get("const")
        && constant != value
    {
        errors.push(format!("{path}: 应为常量 {constant}"));
    }
    if let Some(choices) = schema["enum"].as_array()
        && !choices.contains(value)
    {
        errors.push(format!("{path}: {value} 不在枚举内"));
    }
    let type_ok = match schema["type"].as_str() {
        None => true,
        Some("null") => value.is_null(),
        Some("boolean") => value.is_boolean(),
        Some("integer") => value.is_i64() || value.is_u64(),
        Some("number") => value.is_number(),
        Some("string") => value.is_string(),
        Some("array") => value.is_array(),
        Some("object") => value.is_object(),
        Some(other) => {
            errors.push(format!("{path}: 未支持的类型 {other}"));
            true
        }
    };
    if !type_ok {
        errors.push(format!("{path}: 类型应为 {}，实际 {value}", schema["type"]));
        return;
    }
    if let (Some(items), Some(values)) = (schema.get("items"), value.as_array()) {
        for (index, item) in values.iter().enumerate() {
            validate(items, item, &format!("{path}[{index}]"), errors);
        }
    }
    if let Some(object) = value.as_object() {
        let properties = schema["properties"].as_object();
        for required in schema["required"].as_array().into_iter().flatten() {
            if !object.contains_key(required.as_str().unwrap()) {
                errors.push(format!("{path}: 缺少必填字段 {required}"));
            }
        }
        for (key, item) in object {
            let sub_path = format!("{path}.{key}");
            if let Some(property) = properties.and_then(|p| p.get(key)) {
                validate(property, item, &sub_path, errors);
            } else {
                match schema.get("additionalProperties") {
                    Some(Value::Bool(false)) => errors.push(format!("{sub_path}: 不允许的字段")),
                    Some(extra @ Value::Object(_)) => validate(extra, item, &sub_path, errors),
                    _ => {}
                }
            }
        }
    }
}

fn response_schema(spec: &RouteSpec) -> Option<&'static Value> {
    operation(spec)["responses"]["200"]["content"]["application/json"].get("schema")
}

// ---------------------------------------------------------------------------
// 端到端
// ---------------------------------------------------------------------------

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("mp-api-ro-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        std::fs::create_dir_all(root.join("public")).unwrap();
        std::fs::create_dir_all(root.join("media/downloads")).unwrap();
        Self(root)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Harness {
    db: TestDb,
    sandbox: Sandbox,
    app: Router,
    admin: String,
    alice: String,
}

#[derive(Debug)]
struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    bytes: Vec<u8>,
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
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Reply {
        status,
        headers,
        bytes,
        body,
    }
}

impl Harness {
    async fn new(label: &str) -> Self {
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
        let settings = Settings::load_with(
            env,
            vec![
                (
                    "FRONTEND_PATH".to_owned(),
                    PyValue::str(format!("{root}/public")),
                ),
                (
                    "GITHUB_TOKEN".to_owned(),
                    PyValue::str("test-token-abcdefghijklmnop"),
                ),
            ],
        )
        .unwrap();
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        // 全新安装没有配置通知渠道，消息服务不会联网。
        let clock = Arc::new(mp_runtime::clock::SystemClock);
        let messages = mp_api::messaging::compose(&state, &service, None, clock)
            .await
            .unwrap_or_else(|error| panic!("{}", error.message));
        state.set_messages(&service, messages);
        let bus = mp_runtime::event::EventBus::new();
        let clock = Arc::new(mp_runtime::clock::SystemClock);
        state.set_plugins(plugins(&pool, &bus).await);
        mp_api::interaction::compose(&state, &service, bus, clock)
            .unwrap_or_else(|error| panic!("{}", error.message));
        state.set_sites_api(Arc::new(StubSites));
        // 站点请求一律由替身应答，不访问网络。
        state.set_site_access(Arc::new(fakes::access(
            pool.clone(),
            Arc::default(),
            Arc::default(),
            Arc::default(),
            fakes::settings(&json!({"user_agent": "MoviePilot"})),
        )));
        state.set_recognizer(Arc::new(NoMedia));
        state.set_media_catalog(Arc::new(OneMedia));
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
        assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
        sqlx::query(
            "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, is_superuser, \
             is_otp, permissions, settings, notification_identity) \
             SELECT 'alice', 'local', NULL, hashed_password, true, false, false, \
             '{\"zzz\": 1, \"subscribe\": \"yes\", \"search\": 1}', NULL, 'a11ce000000000000000000000000001' \
             FROM \"user\" WHERE name = 'admin'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let admin = login(&app, "admin").await;
        let alice = login(&app, "alice").await;
        Self {
            db,
            sandbox,
            app,
            admin,
            alice,
        }
    }

    async fn get(&self, path: &str, auth: Option<&str>) -> Reply {
        let mut builder = Request::get(path);
        if let Some(auth) = auth {
            builder = builder.header("authorization", auth);
        }
        send(&self.app, builder.body(Body::empty()).unwrap()).await
    }

    async fn execute(&self, sql: &str) {
        let pool = self.db.pool().await;
        sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    /// 给 alice 开通搜索与订阅；她原来的权限值不是布尔真值，不算开通。
    async fn grant_search_and_subscribe(&self) {
        let sql = "UPDATE \"user\" SET permissions = '{\"search\": true, \"subscribe\": true}' WHERE name = 'alice'";
        self.execute(sql).await;
    }
}

/// 启用一个合成插件，让响应模型校验覆盖到有内容的表单、数据页与仪表盘。
async fn plugins(pool: &sqlx::PgPool, bus: &mp_runtime::event::EventBus) -> PluginRuntime {
    let host = host::TestHost::new(0);
    host.set_level(2);
    let runtime = PluginRuntime::new(RuntimeParts {
        registrations: doubles::registrations(),
        store: PluginStore::new(pool.clone()),
        bus: bus.clone(),
        host,
        log: None,
    });
    let config = Map::from_iter([("enabled".to_owned(), json!(true))]);
    let store = runtime.store();
    store.enable_host("Alpha").await.unwrap();
    store.save_config("Alpha", "Alpha", &config).await.unwrap();
    runtime.start().await;
    runtime
}

async fn login(app: &Router, username: &str) -> String {
    let body = format!("username={username}&password={PASSWORD}");
    let reply = send(
        app,
        Request::post("/api/v1/login/access-token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
    format!("Bearer {}", reply.body["access_token"].as_str().unwrap())
}

/// 用示例值填充路径参数。
fn sample_path(spec: &RouteSpec) -> String {
    let path = full_path(spec);
    let key = if spec.path.starts_with("/user/config") {
        "Dashboard"
    } else if spec.path.starts_with("/plugin/") {
        "speed"
    } else {
        "Storages"
    };
    let query = match spec.path {
        "/transfer/name" => "?path=/downloads/Unknown.2001.mkv&filetype=file",
        "/transfer/name/preview" => "?title=Unknown.2001.mkv",
        // 未登记的任务 ID：定时服务不存在时同样返回成功（Python `Scheduler.start` 返回假后照常回成功）。
        "/system/runscheduler" | "/system/runscheduler2" => "?jobid=missing-job",
        "/subscribe/media/{media_id}" | "/search/media/{media_id}" => "?media_source=themoviedb",
        "/media/search" | "/media/recognize" | "/media/recognize2" => "?title=x",
        "/media/recognize_file" | "/media/recognize_file2" => "?path=/downloads/x.mkv",
        "/system/ruletest" => "?title=x&rulegroup_name=x",
        "/media/seasons" => "?media_source=themoviedb&media_id=1",
        "/media/mapping" => "?media_source=douban&media_id=1",
        "/media/{media_id}" => "?media_source=themoviedb&type_name=tv",
        "/mediaserver/episodes" => "?itemid=1",
        "/mediaserver/latest" | "/mediaserver/library" | "/mediaserver/playing" => "?server=emby",
        _ => "",
    };
    path.replace("{username}", "alice")
        .replace("{plugin_id}", "Alpha")
        .replace("{tool_name}", "moviepilot_api_read")
        .replace("{key}", key)
        .replace("{job_id}", "missing-job")
        .replace("{setting_key}", "scrap-source")
        .replace("{task_id}", "missing-task")
        .replace("{site_id}", "1")
        .replace("{user_id}", "1")
        .replace("{site_url}", "example.org")
        .replace("{media_type}", "movie")
        .replace("{subscribe_id}", "1")
        .replace("{subid}", "1")
        .replace("{media_id}", "100")
        .replace("{tmdbid}", "100")
        .replace("{doubanid}", "100")
        .replace("{collection_id}", "100")
        .replace("{person_id}", "100")
        .replace("{type_name}", "movie")
        .replace("{season}", "1")
        .replace("{episode_group}", "group")
        .replace("{batch_id}", "batch-1")
        .replace("{subscription_id}", "2")
        .replace("{event_id}", "event-1")
        .replace("{mtype}", "%E7%94%B5%E8%A7%86%E5%89%A7")
        .replace("{domain}", "example.org")
        .replace("{torrent_hash}", "0123456789abcdef0123456789abcdef")
        + query
}

/// 识别不到任何媒体的识别服务（整理命名接口不联网）。
#[derive(Debug)]
struct NoMedia;

impl MediaRecognizer for NoMedia {
    fn parse_options(&self) -> Arc<mp_meta::ParseOptions> {
        mp_meta::ParseOptions::default_shared()
    }

    fn recognize_by_path<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<(mp_meta::MetaInfo, Option<mp_recognize::MediaInfo>), String>> {
        Box::pin(async move {
            let meta = mp_meta::parse_metainfo_path(path, None, &self.parse_options());
            Ok((meta, None))
        })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        _meta: &'a mut mp_meta::MetaInfo,
        _query: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<mp_recognize::MediaInfo>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        _tmdbid: Option<i64>,
        _season: i64,
        _episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { Vec::new() })
    }
}

/// 只认识一部合成剧集的媒体来源。
#[derive(Debug)]
struct OneMedia;

fn sample_media() -> mp_recognize::MediaInfo {
    let mut media = mp_recognize::MediaInfo::new();
    media.set("type", json!("电视剧"));
    media.set("title", json!("示例剧"));
    media.set("media_source", json!("themoviedb"));
    media.set("media_id", json!("100"));
    media.set("seasons", json!({"1": [1, 2]}));
    media.set(
        "episode_groups",
        json!([{"id": "group", "name": "分组", "type": 1}]),
    );
    media
}

impl MediaCatalog for OneMedia {
    fn search_medias<'a>(
        &'a self,
        _title: &'a str,
        _sources: SearchSources<'a>,
    ) -> BoxFuture<'a, Result<Vec<mp_recognize::MediaInfo>, String>> {
        Box::pin(async { Ok(vec![sample_media()]) })
    }

    fn search_persons<'a>(
        &'a self,
        _name: &'a str,
        _sources: SearchSources<'a>,
    ) -> BoxFuture<'a, Vec<PersonGroup>> {
        Box::pin(async { Vec::new() })
    }

    fn search_collections<'a>(
        &'a self,
        _name: &'a str,
        _sources: SearchSources<'a>,
    ) -> BoxFuture<'a, Vec<mp_recognize::MediaInfo>> {
        Box::pin(async { Vec::new() })
    }

    fn tmdb_seasons(&self, _tmdb_id: i64) -> BoxFuture<'_, Vec<Map<String, Value>>> {
        let season = json!({"season_number": 1, "name": "第 1 季", "vote_average": 8});
        Box::pin(async move { season.as_object().cloned().into_iter().collect() })
    }

    fn tmdb_group_seasons<'a>(&'a self, _group_id: &'a str) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { vec![json!({"order": 1, "name": "分组", "episodes": []})] })
    }

    fn recognize<'a>(
        &'a self,
        _media_source: &'a str,
        _media_id: &'a str,
        _mtype: mp_meta::MediaType,
        _cache: bool,
    ) -> BoxFuture<'a, Result<Option<mp_recognize::MediaInfo>, String>> {
        Box::pin(async { Ok(Some(sample_media())) })
    }

    fn obtain_images<'a>(&'a self, _media: &'a mut mp_recognize::MediaInfo) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    /// 没有来源模块的识别链：资料接口都是空结果；有结果时的响应由 `media_details_http.rs` 覆盖。
    fn chain(&self) -> Option<Arc<mp_recognize::RecognitionChain>> {
        let env = Environment::new([("CONFIG_DIR", std::env::temp_dir().display().to_string())]);
        let settings = Settings::load_with(env, Vec::new()).unwrap();
        let share = mp_recognize::ShareConfig::from_settings(&settings, "v2.0.0");
        Some(Arc::new(mp_recognize::RecognitionChain::new(
            None,
            None,
            Arc::new(mp_recognize::ShareClient::new(share)),
            mp_recognize::ChainSettings::from_settings(&settings),
            mp_meta::ParseOptions::default_shared(),
        )))
    }
}

fn has_pg() -> bool {
    if std::env::var_os("MOVIEPILOT_TEST_PG_URL").is_none() {
        eprintln!("未设置 MOVIEPILOT_TEST_PG_URL，跳过需要数据库的用例");
        return false;
    }
    true
}

/// 普通用户能登录也不能用的接口：要有管理权限，或只给超级管理员（`mp_api` 的 `access.rs`）。
const MANAGED: &[&str] = &[
    "/history/transfer",
    "/site/auth",
    "/site/category/",
    "/site/domain/",
    "/site/statistic",
    "/site/test/",
    "/system/moduletest/",
    "/system/nettest",
    "/system/ruletest",
    "/transfer/name",
    "/transfer/queue",
];

#[tokio::test]
async fn responses_match_openapi_and_guards_hold() {
    if !has_pg() {
        return;
    }
    let h = Harness::new("ro_contract").await;
    h.grant_search_and_subscribe().await;
    // 单站接口在空库里回 404；放一个合成站点（主键 1），让响应模型校验覆盖到它们。
    h.execute(
        "INSERT INTO site (name, domain, url, pri, public, is_active) \
         VALUES ('示例站点', 'example.org', 'https://example.org/', 1, 0, true)",
    )
    .await;
    // 合成订阅与订阅历史，让响应模型校验覆盖到非空结果。
    for (table, column, value) in [
        ("subscribe", "state", "R"),
        ("subscribehistory", "year", "2024"),
    ] {
        h.execute(&format!(
            "INSERT INTO {table} (name, type, media_source, media_id, season, total_episode, \
             username, date, sites, {column}) VALUES ('示例剧', '电视剧', 'themoviedb', '100', 1, \
             12, 'admin', '2026-01-01 00:00:00', '[1]', '{value}')"
        ))
        .await;
    }
    // 普通用户只能看到全部任务都属于自己订阅的批次；放一个 alice 的批次，两种用户都有非空结果。
    for statement in [
        "INSERT INTO subscribe (name, type, media_source, media_id, season, username, state, \
         activity_key) VALUES ('示例剧二', '电视剧', 'themoviedb', '101', 1, 'alice', 'R', 'key-2')",
        "INSERT INTO subscribeactivity (activity_key, event_id, kind, source, status, started_at, \
         finished_at, counts, details, tracking) VALUES ('key-2', 'event-1', 'search', 'manual', \
         'empty', '2026-01-01T00:00:00.000+00:00', NULL, '{\"sites\": 1}', '{\"reason\": \"无\"}', '{}')",
        "INSERT INTO subscriptionsearchbatch (batch_id, source, state, priority, total_count, \
         finished_count, failed_count, cancelled_count, skipped_count, cancel_requested, created_at, \
         updated_at) VALUES ('batch-1', 'manual', 'running', 100, 1, 0, 0, 0, 0, 0, \
         '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
        "INSERT INTO subscriptionsearchtask (task_id, batch_id, subscription_id, source, priority, \
         position, state, phase, attempt_count, cancel_requested, created_at, updated_at) \
         SELECT 'task-1', 'batch-1', id, 'manual', 100, 0, 'running', 'searching', 1, 0, \
         '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00' FROM subscribe WHERE media_id = '101'",
    ] {
        h.execute(statement).await;
    }
    let mut problems = Vec::new();
    for spec in mp_api::routes::contract_specs() {
        // `GET /site/reset` 是清空站点的兼容入口（有副作用），由 `site_resource_http.rs` 的契约回放覆盖；
        // 事件流、订阅日志与插件资源用资源令牌，由 `search_http.rs`、`subscribe_activity_http.rs`、
        // `system_ops_http.rs` 与 `plugin_contract.rs` 覆盖；
        // `GET /site/cookiecloud` 与 `/cookiecloud/` 的响应不走信封或会启动任务，由 `cookiecloud_http.rs` 覆盖；
        // `GET /system/notification-image` 返回图片且只认签名地址，由 `image_http.rs` 覆盖；
        // `GET /openapi.json` 默认关闭，由 `api_docs_http.rs` 覆盖。
        if spec.method != Method::GET
            || matches!(
                spec.guard,
                Guard::ResourceToken | Guard::ResourceSuperuser | Guard::PluginFile
            )
            || spec.path == "/site/reset"
            || spec.path == "/site/cookiecloud"
            || spec.path == "/system/notification-image"
            || spec.path == "/openapi.json"
            || spec.root
        {
            continue;
        }
        let id = format!("GET {}", spec.path);
        let path = sample_path(spec);
        let with_token = if spec.query.iter().any(|p| p.name == "token" && p.required) {
            format!("{path}?token=moviepilot")
        } else {
            path.clone()
        };
        // 无凭据。
        let anonymous = h.get(&with_token, None).await;
        let expected = match spec.guard {
            Guard::Public => StatusCode::OK,
            _ => StatusCode::UNAUTHORIZED,
        };
        if anonymous.status != expected {
            problems.push(format!(
                "{id}: 无凭据应为 {expected}，实际 {}",
                anonymous.status
            ));
        }
        // 没有配置媒体服务器时这四个接口按 Python 回 404/502；响应体由 `mediaserver_http.rs` 的契约回放覆盖。
        let without_server = match spec.path {
            "/mediaserver/episodes" => Some(StatusCode::NOT_FOUND),
            "/mediaserver/latest" | "/mediaserver/library" | "/mediaserver/playing" => {
                Some(StatusCode::BAD_GATEWAY)
            }
            _ => None,
        };
        // 普通用户。
        let user = h.get(&with_token, Some(&h.alice)).await;
        let expected = match spec.guard {
            Guard::Superuser | Guard::Administrator | Guard::LocalSuperuser | Guard::ManageUser => {
                StatusCode::FORBIDDEN
            }
            // 网页登录令牌不能访问 MCP。
            Guard::ApiToken | Guard::Mcp => StatusCode::UNAUTHORIZED,
            _ if MANAGED.iter().any(|prefix| spec.path.starts_with(prefix)) => {
                StatusCode::FORBIDDEN
            }
            _ => without_server.unwrap_or(StatusCode::OK),
        };
        if user.status != expected {
            problems.push(format!(
                "{id}: 普通用户应为 {expected}，实际 {} {:?}",
                user.status, user.body
            ));
        }
        if expected == StatusCode::FORBIDDEN && user.body["message"] != "用户权限不足" {
            problems.push(format!("{id}: 403 文案 {:?}", user.body));
        }
        // 管理员（`API_TOKEN` 接口用 `?token=`，MCP 用 `?apikey=`）。
        let reply = if spec.guard == Guard::ApiToken {
            let separator = if path.contains('?') { '&' } else { '?' };
            h.get(&format!("{path}{separator}token={API_KEY}"), None)
                .await
        } else if spec.guard == Guard::Mcp {
            h.get(&format!("{path}?apikey={API_KEY}"), None).await
        } else {
            h.get(&with_token, Some(&h.admin)).await
        };
        // 空库里没有人工复核任务，单个查询按 Python 回 404；响应体由 `transfer_review_http.rs` 的契约回放覆盖。
        if spec.path == "/transfer/tasks/{task_id}/manual-review"
            && reply.status == StatusCode::NOT_FOUND
            && reply.body["message"] == "人工复核任务不存在"
        {
            continue;
        }
        if without_server == Some(reply.status) {
            continue;
        }
        if reply.status != StatusCode::OK {
            problems.push(format!("{id}: 管理员 {} {:?}", reply.status, reply.body));
            continue;
        }
        // 不在 openapi 中的兼容入口（`include_in_schema=False`）没有响应模型可校验。
        if route_entry(spec).is_some_and(|entry| entry["in_openapi"] == false) {
            continue;
        }
        let Some(schema) = response_schema(spec) else {
            problems.push(format!("{id}: openapi 没有 200 JSON 响应"));
            continue;
        };
        let mut errors = Vec::new();
        validate(schema, &reply.body, "$", &mut errors);
        problems.extend(errors.into_iter().map(|e| format!("{id}: {e}")));
        // 没有接入站点资源包时搜索按 Python 回失败信封，失败信封不带分页头；有结果时的响应头由 `search_http.rs` 覆盖。
        let failed_search = matches!(spec.path, "/search/title" | "/search/media/{media_id}")
            && reply.body["success"] == false;
        // 没有豆瓣模块时演员阵容为 `null`，不是列表。
        let no_list = failed_search
            || (spec.path == "/douban/credits/{doubanid}/{type_name}"
                && reply.body["data"].is_null());
        if spec.collection.is_some() && !no_list && reply.header("x-result-count").is_none() {
            problems.push(format!("{id}: 缺少 X-Result-Count"));
        }
    }
    assert!(
        problems.is_empty(),
        "响应契约不一致：\n{}",
        problems.join("\n")
    );
}

/// 没有契约回放的登录、多因素认证与站点资源更新接口：200 响应符合 Python 声明的模型。
#[tokio::test]
async fn write_responses_match_openapi() {
    if !has_pg() {
        return;
    }
    let h = Harness::new("ro_write_contract").await;
    let calls = [
        ("POST", "/mfa/otp/generate", json!({})),
        (
            "POST",
            "/mfa/otp/verify",
            json!({"uri": "otpauth://totp/a?secret=JBSWY3DPEHPK3PXP", "otpPassword": "x"}),
        ),
        ("POST", "/mfa/otp/disable", json!({"password": "wrong"})),
        ("POST", "/mfa/passkey/register/start", json!({})),
        (
            "POST",
            "/mfa/passkey/authenticate/start",
            json!({"username": "admin"}),
        ),
        ("POST", "/system/update/check", json!({})),
        (
            "POST",
            "/system/update/download",
            json!({"target": "resources"}),
        ),
        ("POST", "/system/update/install", Value::Null),
    ];
    let mut problems = Vec::new();
    for (method, path, body) in calls {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/v1{path}"))
            .header("authorization", &h.admin)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let reply = send(&h.app, request).await;
        if reply.status != StatusCode::OK {
            problems.push(format!("{path}: {} {}", reply.status, reply.body));
            continue;
        }
        let spec = mp_api::routes::specs()
            .iter()
            .find(|spec| spec.method.as_str() == method && spec.path == path)
            .unwrap();
        let mut errors = Vec::new();
        validate(
            response_schema(spec).unwrap(),
            &reply.body,
            "$",
            &mut errors,
        );
        problems.extend(errors.iter().map(|error| format!("{path}: {error}")));
    }
    // 登录成功的令牌模型。
    let form = Request::post("/api/v1/login/access-token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!("username=alice&password={PASSWORD}")))
        .unwrap();
    let reply = send(&h.app, form).await;
    let spec = mp_api::routes::contract_specs()
        .find(|spec| spec.path == "/login/access-token")
        .unwrap();
    validate(
        response_schema(spec).unwrap(),
        &reply.body,
        "$",
        &mut problems,
    );
    assert!(
        problems.is_empty(),
        "响应契约不一致：\n{}",
        problems.join("\n")
    );
}

#[tokio::test]
async fn envelope_pagination_and_errors() {
    if !has_pg() {
        return;
    }
    let h = Harness::new("ro_behaviour").await;
    h.grant_search_and_subscribe().await;
    let admin = Some(h.admin.as_str());

    // 用户列表：普通列表语义，`X-Total-Count` 为数据库总数，窗口在库里取。
    let reply = h.get("/api/v1/user/?page=2&count=1", admin).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("x-total-count"), Some("2"));
    assert_eq!(reply.header("x-result-count"), Some("1"));
    assert_eq!(reply.header("x-page"), Some("2"));
    assert_eq!(reply.header("x-page-size"), Some("1"));
    assert_eq!(
        reply.body["data"][0],
        json!({"name": "alice", "email": null, "is_active": true, "is_superuser": false, "avatar": null,
               "is_otp": false, "permissions": {"search": true, "subscribe": true}, "settings": {}, "id": 2})
    );
    let reply = h.get("/api/v1/user/", admin).await;
    assert_eq!(reply.body["data"].as_array().unwrap().len(), 2);
    assert_eq!(reply.header("x-page"), None);

    // 兼容分页：请求带 page/count 时切片，总数为切片前条数。
    // 模块按包目录名排序（Python 前端冒烟时录得的顺序）。
    let reply = h.get("/api/v1/system/module-catalog", admin).await;
    let ids: Vec<&str> = reply.body["data"]["modules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "DoubanModule",
            "EmbyModule",
            "FanartModule",
            "FileManagerModule",
            "FilterModule",
            "IndexerModule",
            "PostgreSQLModule",
            "QbittorrentModule",
            "TelegramModule",
            "TheMovieDbModule",
            "WechatModule",
            "WechatClawBotModule",
        ]
    );
    let reply = h.get("/api/v1/media/source?count=1&page=2", admin).await;
    assert_eq!(reply.header("x-total-count"), Some("2"));
    assert_eq!(reply.header("x-result-count"), Some("1"));
    assert_eq!(reply.body["data"][0]["media_source"], "douban");
    let reply = h.get("/api/v1/media/source?page=1", admin).await;
    assert_eq!(reply.header("x-page-size"), Some("50"));

    // 鉴权先于参数校验；参数问题按声明顺序列出。
    let reply = h.get("/api/v1/system/settings/catalog?limit=0", None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.header("www-authenticate"), Some("Bearer"));
    let reply = h
        .get("/api/v1/system/settings/catalog?limit=0&offset=x", admin)
        .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        json!({"success": false, "message": "请求参数不正确", "data": [
            {"location": ["query", "offset"], "message": "Input should be a valid integer, unable to parse string as an integer", "error_type": "int_parsing"},
            {"location": ["query", "limit"], "message": "Input should be greater than or equal to 1", "error_type": "greater_than_equal"},
        ]})
    );
    let reply = h.get("/api/v1/system/global", None).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body["data"][0]["error_type"], "missing");
    let reply = h.get("/api/v1/system/global?token=nope", None).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.body["message"], "Forbidden");
    let reply = h.get("/api/v1/history/transfer?origin=x", admin).await;
    assert_eq!(
        reply.body["data"][0]["message"],
        "Input should be 'external'"
    );

    // 404、405、末尾斜杠重定向。
    let reply = h.get("/api/v1/no/such/route", None).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.body,
        json!({"success": false, "message": "Not Found", "data": null})
    );
    let reply = h.get("/api/v1/user", admin).await;
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        reply.header("location"),
        Some("http://localhost/api/v1/user/")
    );
    let reply = send(
        &h.app,
        Request::post("/api/v1/system/ping")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.header("allow"), Some("GET"));
    assert_eq!(reply.body["message"], "Method Not Allowed");
    let reply = send(
        &h.app,
        Request::head("/api/v1/system/ping")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);

    // 用户详情：本人或管理员。
    let alice = Some(h.alice.as_str());
    assert_eq!(
        h.get("/api/v1/user/admin", alice).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.get("/api/v1/user/alice", alice).await.status,
        StatusCode::OK
    );
    let reply = h.get("/api/v1/user/nobody", admin).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.body["message"], "用户不存在");

    // pydantic 浮点格式。
    h.execute(
        "INSERT INTO userconfig (username, key, value) VALUES \
         ('admin', 'Dashboard', '{\"a\": 0.00001, \"b\": 1e16, \"c\": 2.5e-7, \"d\": 3.0, \"中\": [1, 1e-5]}')",
    )
    .await;
    let reply = h.get("/api/v1/user/config/Dashboard", admin).await;
    assert_eq!(
        String::from_utf8(reply.bytes).unwrap(),
        r#"{"success":true,"message":"","data":{"value":{"a":0.00001,"b":1e+16,"c":2.5e-7,"d":3.0,"中":[1,0.00001]}}}"#
    );

    // 系统设置：存储补 ID、公开投影、设置合同查询。
    let reply = h.get("/api/v1/system/setting/Storages", admin).await;
    assert_eq!(
        reply.body["data"]["value"],
        json!([{"type": "local", "name": "本地", "config": {}, "id": "local"}])
    );
    let reply = h.get("/api/v1/system/setting/public/Storages", alice).await;
    assert_eq!(
        reply.body["data"]["value"],
        json!([{"id": "local", "name": "本地", "type": "local"}])
    );
    let reply = h
        .get("/api/v1/system/setting/public/Downloaders", alice)
        .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    let reply = h.get("/api/v1/system/setting/CONFIG_PATH", admin).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let reply = h
        .get("/api/v1/system/settings?setting_key=SCRAP_SOURCE", admin)
        .await;
    let item = &reply.body["data"]["settings"][0];
    assert_eq!(item["setting_key"], "SCRAP_SOURCE");
    assert_eq!(item["value"], "themoviedb");
    assert_eq!(item["definition"]["persistence"], "app.env");
    assert!(item["revision"].as_str().unwrap().starts_with("sha256:"));
    let reply = h.get("/api/v1/system/settings?group=nope", admin).await;
    assert_eq!(reply.body["success"], false);
    let reply = h.get("/api/v1/system/env", admin).await;
    assert_eq!(reply.body["data"]["GITHUB_TOKEN"], Value::Null);
    assert!(reply.body["data"].get("SECRET_KEY").is_none());
    let reply = h.get("/api/v1/github/auth/status", admin).await;
    assert_eq!(reply.body["data"]["masked_token"], "test…mnop");
    assert_eq!(reply.body["data"]["source"], "manual");

    // 目录与存储用量：本地目录存在时按文件系统统计。
    let downloads = h.sandbox.0.join("media/downloads").display().to_string();
    h.execute(&format!(
        "INSERT INTO systemconfig (key, value) VALUES ('Directories', \
         '[{{\"name\": \"下载\", \"storage\": \"local\", \"download_path\": \"{downloads}\", \"priority\": \"2\"}}]')"
    ))
    .await;
    let reply = h
        .get("/api/v1/storage/directories?directory_type=download", admin)
        .await;
    let dir = &reply.body["data"][0];
    assert_eq!(dir["priority"], 2);
    assert_eq!(dir["monitor_mode"], "fast");
    assert_eq!(dir["notify"], true);
    let reply = h
        .get("/api/v1/storage/directories?storage_type=x", admin)
        .await;
    assert_eq!(reply.body["message"], "storage_type 无效");
    let reply = send(
        &h.app,
        Request::post("/api/v1/storage/manage")
            .header("authorization", &h.admin)
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"params": {}, "target": "local", "action": "usage"}"#,
            ))
            .unwrap(),
    )
    .await;
    assert!(reply.body["data"]["total"].as_f64().unwrap() > 0.0);
    let reply = h.get("/api/v1/dashboard/storage", admin).await;
    assert!(reply.body["data"]["total_storage"].as_f64().unwrap() > 0.0);

    // 规则组：语法解析与订阅引用。
    h.execute(
        "INSERT INTO systemconfig (key, value) VALUES \
         ('UserFilterRuleGroups', '[{\"name\": \"g1\", \"rule_string\": \"CNSUB & 4K > HDR\"}, {\"name\": \"g2\", \"rule_string\": \"A B\"}]'), \
         ('CustomFilterRules', '[{\"id\": \"CNSUB\", \"name\": \"中字\", \"include\": \"中字\"}]'), \
         ('SearchFilterRuleGroups', '[\"g1\"]')",
    )
    .await;
    let reply = h.get("/api/v1/rule/groups", alice).await;
    let groups = &reply.body["data"]["rule_groups"];
    assert_eq!(groups[0]["syntax_valid"], true);
    assert_eq!(groups[0]["levels"][1]["expression"], "HDR");
    assert_eq!(groups[0]["usage"]["used_in_global_search"], true);
    assert_eq!(groups[1]["syntax_valid"], false);
    let reply = h.get("/api/v1/rule/custom", alice).await;
    assert_eq!(
        reply.body["data"]["rules"][0],
        json!({"id": "CNSUB", "name": "中字", "include": "中字", "source": "custom", "referenced_by_rule_groups": ["g1"]})
    );

    // 模块开关与媒体来源联动。
    h.execute("INSERT INTO systemconfig (key, value) VALUES ('Downloaders', '[{\"type\": \"qbittorrent\", \"enabled\": false}]')").await;
    let reply = h.get("/api/v1/system/module-catalog", admin).await;
    let qb = reply.body["data"]["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "QbittorrentModule")
        .unwrap()
        .clone();
    assert_eq!(
        (qb["enabled"].clone(), qb["active"].clone()),
        (json!(false), json!(false))
    );

    // SSE 心跳。
    let response = h
        .app
        .clone()
        .oneshot(
            Request::get("/api/v1/system/message")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[test]
fn schema_validator_rejects_mismatches() {
    let schema = json!({"$ref": "#/components/schemas/Response_List_User__"});
    let mut errors = Vec::new();
    validate(
        &schema,
        &json!({"success": true, "message": "", "data": [{"name": 1, "is_active": "yes"}]}),
        "$",
        &mut errors,
    );
    assert!(
        errors.iter().any(|e| e.contains("$.data[0].name")),
        "{errors:?}"
    );
    assert!(errors.iter().any(|e| e.contains("is_active")), "{errors:?}");
    let mut errors = Vec::new();
    validate(
        &json!({"$ref": "#/components/schemas/Response_DashboardMemoryInfo_"}),
        &json!({"success": true, "data": {"total": 1}}),
        "$",
        &mut errors,
    );
    assert!(
        errors.iter().any(|e| e.contains("缺少必填字段")),
        "{errors:?}"
    );
}
