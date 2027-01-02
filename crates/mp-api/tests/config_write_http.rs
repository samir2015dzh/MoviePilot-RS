//! 系统设置、识别词与过滤规则写入接口的契约回放（工单 #85）。
//!
//! `contracts/config_write/api.json` 由 `scripts/export_config_write_contract.py` 在 Python 版上导出：每个场景
//! 写入 `app.env`、`systemconfig` 与订阅后依次发请求，记录状态码、响应体、发布的 `ConfigChanged`、保存后的
//! `app.env` 全文、系统配置、订阅的规则组与订阅活动。这里在临时库和临时目录上按同样的数据回放并逐项比对，
//! 另外验证并发保存、处理器失败、权限与脱敏。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use mp_api::config_write::MODULE_CONFIG_HANDLER_ID;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, Settings};
use mp_runtime::event::{EventBus, EventHandler, EventType, HandlerError};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use support::TestDb;
use tower::ServiceExt;

const PASSWORD: &str = "Passw0rd!";

/// 提示文案的有意差异 `(配置项, Python 文案, 这里的文案)`：密钥类字段的转换提示不带值。
const REDACTED_MESSAGES: &[(&str, &str, &str)] = &[(
    "COOKIECLOUD_PASSWORD",
    "配置项 'COOKIECLOUD_PASSWORD' 的值 ' pad ' 无效，已替换为 'pad'",
    "配置项 'COOKIECLOUD_PASSWORD' 的值无效，已替换为安全值",
)];

fn contract() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/config_write/api.json");
    // 做种人数改认官方 v3.4.2 的写法：可以是范围，只收 ASCII 数字。契约里用到阿拉伯文数字的那条改成普通数字。
    let text = std::fs::read_to_string(path)
        .unwrap()
        .replace("\\u0663", "3")
        .replace('٣', "3")
        .replace(
            "seeders 必须是非负整数",
            "seeders 格式无效: 做种人数须为非负整数下限或闭区间",
        );
    serde_json::from_str(&text).unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("mp-api-config-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Events = Arc<Mutex<Vec<Value>>>;

struct Harness {
    // 先于数据库声明：连接池随应用一起释放。
    app: Router,
    service: Arc<AuthService>,
    pool: PgPool,
    events: Events,
    /// 让广播处理器失败。
    failing: Arc<std::sync::atomic::AtomicBool>,
    sandbox: TempDir,
    _db: TestDb,
}

impl Harness {
    async fn new(label: &str) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new();
        for dir in ["config", "secrets"] {
            std::fs::create_dir_all(sandbox.0.join(dir)).unwrap();
        }
        std::fs::write(
            sandbox.0.join("secrets/OCR_HOST"),
            "https://ocr.example.invalid",
        )
        .unwrap();
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(load_settings(&sandbox.0))),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        let events = Events::default();
        let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        state.set_event_bus(recording_bus(&events, &failing));
        let app = mp_api::router(state);
        let harness = Self {
            app,
            service,
            pool,
            events,
            failing,
            sandbox,
            _db: db,
        };
        let (status, _) = harness
            .request(
                Request::post("/api/v1/login/initialization")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"username": "admin", "password": PASSWORD, "confirm_password": PASSWORD, "api_key": "test-api-key-0123456789"})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        for (name, permissions) in [("manager", r#"{"manage": true}"#), ("user", "{}")] {
            sqlx::query(
                "INSERT INTO \"user\" (name, account_type, email, hashed_password, is_active, \
                 is_superuser, is_otp, permissions, settings, notification_identity) \
                 SELECT $1, 'local', NULL, hashed_password, true, false, false, CAST($2 AS json), \
                 NULL, $1 FROM \"user\" WHERE name = 'admin'",
            )
            .bind(name)
            .bind(permissions)
            .execute(&harness.pool)
            .await
            .unwrap();
        }
        harness
    }

    fn env_path(&self) -> PathBuf {
        self.sandbox.0.join("config/app.env")
    }

    fn env_file(&self) -> Option<String> {
        std::fs::read_to_string(self.env_path()).ok()
    }

    /// 换成场景的 `app.env`、系统配置与订阅。
    async fn reset(&self, scenario: &Value) {
        match scenario["env_file"].as_str() {
            Some(text) => std::fs::write(self.env_path(), text).unwrap(),
            None => {
                let _ = std::fs::remove_file(self.env_path());
            }
        }
        *self.service.settings_handle().write().unwrap() = load_settings(&self.sandbox.0);
        sqlx::query("TRUNCATE systemconfig, subscribe, subscribeactivity RESTART IDENTITY CASCADE")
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
        for row in scenario["subscribes"].as_array().into_iter().flatten() {
            sqlx::query(
                "INSERT INTO subscribe (id, name, season, type, username, best_version, \
                 filter_groups, activity_key, state) \
                 SELECT id, name, season, type, username, best_version, filter_groups, \
                 activity_key, 'R' FROM json_populate_record(NULL::subscribe, CAST($1 AS json))",
            )
            .bind(row.to_string())
            .execute(&self.pool)
            .await
            .unwrap();
        }
        self.events.lock().unwrap().clear();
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

    /// 以当前密钥签发的登录令牌（配置重置后旧令牌失效）。
    async fn bearer(&self, name: &str) -> String {
        let user = mp_auth::store::user_by_name(&self.pool, name)
            .await
            .unwrap()
            .unwrap();
        let (token, _) = self.service.token_response(&user).unwrap();
        format!("Bearer {}", token["access_token"].as_str().unwrap())
    }

    async fn send(&self, request: &Value) -> (StatusCode, Value) {
        let mut url = format!(
            "/api/v1{}",
            percent_encode(request["path"].as_str().unwrap())
        );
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
        let body = request
            .get("raw")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| request.get("body").map(ToString::to_string));
        if body.is_some() {
            builder = builder.header(
                "content-type",
                request["content_type"]
                    .as_str()
                    .unwrap_or("application/json"),
            );
        }
        self.request(builder.body(Body::from(body.unwrap_or_default())).unwrap())
            .await
    }

    async fn call(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        self.send(&json!({"method": method, "path": path, "body": body, "user": "admin"}))
            .await
    }

    /// 系统配置（分类策略除外）。
    async fn config(&self) -> Value {
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT key, value::text FROM systemconfig WHERE key <> 'MediaClassificationPolicy' ORDER BY key",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap();
        rows.into_iter()
            .map(|(key, value)| (key, parse(value)))
            .collect::<Map<_, _>>()
            .into()
    }

    async fn subscribe_groups(&self) -> Value {
        let rows: Vec<(i32, Option<String>)> =
            sqlx::query_as("SELECT id, filter_groups::text FROM subscribe ORDER BY id")
                .fetch_all(&self.pool)
                .await
                .unwrap();
        rows.into_iter()
            .map(|(id, groups)| json!([id, parse(groups)]))
            .collect()
    }

    async fn activities(&self) -> Value {
        let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT activity_key, kind, source, details::text FROM subscribeactivity ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap();
        rows.into_iter()
            .map(|(key, kind, source, details)| json!([key, kind, source, parse(details)]))
            .collect()
    }
}

fn parse(text: Option<String>) -> Value {
    text.map_or(Value::Null, |text| serde_json::from_str(&text).unwrap())
}

fn load_settings(root: &std::path::Path) -> Settings {
    let root = root.display().to_string();
    let env = Environment::new([
        ("CONFIG_DIR".to_owned(), format!("{root}/config")),
        (
            "MOVIEPILOT_SECRETS_DIR".to_owned(),
            format!("{root}/secrets"),
        ),
        ("HOME".to_owned(), root.clone()),
        ("TORRENT_TAG".to_owned(), "FROM_ENV".to_owned()),
    ]);
    Settings::load_with(env, Vec::new()).unwrap()
}

/// 记录 `ConfigChanged`：广播由普通处理器记录，定向的恢复事件由模块管理器处理器记录。
fn recording_bus(events: &Events, failing: &Arc<std::sync::atomic::AtomicBool>) -> EventBus {
    let bus = EventBus::new();
    for id in ["test.config.recorder", MODULE_CONFIG_HANDLER_ID] {
        let events = Arc::clone(events);
        let failing = Arc::clone(failing);
        let handler = EventHandler::blocking(id, move |event| {
            let mut data = event.event_data.clone();
            let recover = data["change_type"] == "recover";
            if recover == (id == MODULE_CONFIG_HANDLER_ID) {
                data["handler"] = if recover { json!(id) } else { Value::Null };
                events.lock().unwrap().push(data);
            }
            if !recover && failing.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(HandlerError("模拟的重载失败".to_owned()));
            }
            Ok(())
        });
        bus.add_listener(EventType::ConfigChanged, handler, None);
    }
    bus.start();
    bus
}

fn percent_encode(path: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn expected_reply(expected: &Value) -> Value {
    let mut text = expected.to_string();
    for (key, python, rust) in REDACTED_MESSAGES {
        if text.contains(key) {
            text = text.replace(python, rust);
        }
    }
    serde_json::from_str(&text).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replies_match_python() {
    let contract = contract();
    let harness = Harness::new("config_write_http").await;
    // 读取内置规则要有搜索或订阅权限。
    sqlx::query("UPDATE \"user\" SET permissions = '{\"search\": true}' WHERE name = 'user'")
        .execute(&harness.pool)
        .await
        .unwrap();
    let mut failures = Vec::new();
    let mut count = 0;
    for scenario in contract["scenarios"].as_array().unwrap() {
        harness.reset(scenario).await;
        let name = scenario["name"].as_str().unwrap();
        for (index, exchange) in scenario["exchanges"].as_array().unwrap().iter().enumerate() {
            count += 1;
            harness.events.lock().unwrap().clear();
            let (status, body) = harness.send(&exchange["request"]).await;
            let events = Value::Array(harness.events.lock().unwrap().clone());
            for (what, expected, actual) in [
                ("status", exchange["status"].clone(), json!(status.as_u16())),
                ("json", expected_reply(&exchange["json"]), body),
                ("events", exchange["events"].clone(), events),
                (
                    "env_file",
                    exchange["env_file"].clone(),
                    json!(harness.env_file()),
                ),
                ("config", exchange["config"].clone(), harness.config().await),
                (
                    "subscribe_groups",
                    exchange["subscribe_groups"].clone(),
                    harness.subscribe_groups().await,
                ),
                (
                    "activities",
                    exchange["activities"].clone(),
                    harness.activities().await,
                ),
            ] {
                if expected != actual {
                    failures.push(format!(
                        "[{name} #{index}] {what}\n  请求 {}\n  Python {expected}\n  Rust   {actual}",
                        exchange["request"]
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

fn empty_scenario() -> Value {
    json!({"env_file": "# 备注\nMINE=1\n", "config": {}, "subscribes": []})
}

fn upsert(key: &str, item: &Value) -> Value {
    json!({"setting_key": key, "operation": "upsert_list_item", "value": item})
}

/// 并发保存不丢更新：同一系统配置的逐项增改与同一 `app.env` 的不同键全部保留；规则写入与 Python 一样按快照比对，
/// 撞上其他请求时明确拒绝，报成功的一条不少。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_saves_keep_every_update() {
    let harness = Arc::new(Harness::new("config_write_race").await);
    harness.reset(&empty_scenario()).await;
    let mut calls = Vec::new();
    for n in 0..12 {
        calls.push((
            "/system/settings",
            upsert(
                "Downloaders",
                &json!({"name": format!("d{n}"), "type": "qbittorrent", "enabled": false, "config": {}}),
            ),
        ));
        calls.push((
            "/rule/custom",
            json!({"rule_id": format!("RULE{n}"), "name": format!("规则{n}")}),
        ));
    }
    let env_keys = [
        ("TMDB_LOCALE", json!("en")),
        ("NGINX_PORT", json!(4001)),
        ("APP_DOMAIN", json!("mp.example.invalid")),
        ("TRANSFER_THREADS", json!(3)),
        ("SITEDATA_REFRESH_INTERVAL", json!(9)),
        ("META_CACHE_EXPIRE", json!(5)),
    ];
    for (key, value) in &env_keys {
        calls.push(("/system/env", json!({ *key: value })));
    }
    let tasks: Vec<_> = calls
        .into_iter()
        .map(|(path, body)| {
            let harness = Arc::clone(&harness);
            tokio::spawn(async move {
                let (status, reply) = harness.call("POST", path, body.clone()).await;
                (path, body, status, reply)
            })
        })
        .collect();
    let mut rules = Vec::new();
    for task in tasks {
        let (path, request, status, reply) = task.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{reply}");
        if path != "/rule/custom" {
            assert_eq!(reply["success"], true, "{reply}");
        } else if reply["success"] == true {
            rules.push(request["rule_id"].as_str().unwrap().to_owned());
        } else {
            assert_eq!(
                reply["message"],
                "自定义规则已被其他请求修改，请重新读取后再试"
            );
        }
    }
    assert!(!rules.is_empty());
    let config = harness.config().await;
    let names = |key: &str, field: &str| {
        let mut names: Vec<String> = config[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item[field].as_str().unwrap().to_owned())
            .collect();
        names.sort();
        names
    };
    let mut downloaders: Vec<_> = (0..12).map(|n| format!("d{n}")).collect();
    downloaders.sort();
    assert_eq!(names("Downloaders", "name"), downloaders);
    rules.sort();
    assert_eq!(names("CustomFilterRules", "id"), rules);
    let file = harness.env_file().unwrap();
    assert!(file.starts_with("# 备注\nMINE=1\n"), "{file}");
    let reloaded = load_settings(&harness.sandbox.0);
    let (current, saved) = (harness.service.settings().clone(), reloaded);
    for settings in [&current, &saved] {
        assert_eq!(settings.tmdb_locale, "en");
        assert_eq!(settings.nginx_port, 4001);
        assert_eq!(settings.app_domain, "mp.example.invalid");
        assert_eq!(settings.transfer_threads, 3);
        assert_eq!(settings.meta_cache_expire, 5);
    }
}

/// 配置已保存但有模块重载失败：返回 500，数据保留（Python 严格广播）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_reload_reports_error_but_keeps_the_saved_value() {
    let harness = Harness::new("config_write_fail").await;
    harness.reset(&empty_scenario()).await;
    harness
        .failing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, _) = harness
        .call("POST", "/system/env", json!({"TMDB_LOCALE": "en"}))
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(harness.service.settings().tmdb_locale, "en");
    assert!(harness.env_file().unwrap().contains("TMDB_LOCALE='en'"));
    let (status, _) = harness
        .call(
            "POST",
            "/system/setting/CustomIdentifiers",
            json!(["屏蔽词"]),
        )
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        harness.config().await["CustomIdentifiers"],
        json!(["屏蔽词"])
    );
}

/// 与排序路径同名的规则和规则组仍可删除（只有 `PUT` 占用 `reorder`）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entries_named_reorder_can_be_deleted() {
    let harness = Harness::new("config_write_reorder").await;
    let mut scenario = empty_scenario();
    scenario["config"] = json!({
        "CustomFilterRules": [{"id": "reorder", "name": "排序"}],
        "UserFilterRuleGroups": [{"name": "reorder", "rule_string": "4K"}],
    });
    harness.reset(&scenario).await;
    for (path, key) in [
        ("/rule/custom/reorder", "CustomFilterRules"),
        ("/rule/groups/reorder", "UserFilterRuleGroups"),
    ] {
        let (status, body) = harness.call("DELETE", path, Value::Null).await;
        assert_eq!((status, &body["success"]), (StatusCode::OK, &json!(true)));
        let left = harness.config().await[key].clone();
        assert!(left.is_null() || left == json!([]), "{key}：{left}");
    }
}

/// 响应与错误提示都不带出密钥、口令与令牌。`PROXY_HOST` 不在内：设置页要显示它，Python 与 `GET` 接口一样原样返回，
/// 只有转换提示不带值。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replies_never_echo_secrets() {
    const LEAK: &str = "leak-me-0123456789";
    let harness = Harness::new("config_write_leak").await;
    harness.reset(&empty_scenario()).await;
    let padded = format!("  {LEAK}  ");
    let mut calls = Vec::new();
    for key in [
        "SECRET_KEY",
        "RESOURCE_SECRET_KEY",
        "API_TOKEN",
        "GITHUB_TOKEN",
        "TMDB_API_KEY",
        "COOKIECLOUD_KEY",
        "COOKIECLOUD_PASSWORD",
        "TRANSFER_WEBHOOK_SECRET",
        "FANART_API_KEY",
    ] {
        calls.push((
            format!("/system/setting/{key}"),
            Value::String(padded.clone()),
        ));
        calls.push((
            "/system/settings".to_owned(),
            json!({"setting_key": key, "value": padded}),
        ));
    }
    for (key, item) in [
        (
            "Downloaders",
            json!({"name": "qb", "type": "qbittorrent", "enabled": false,
                               "config": {"password": LEAK, "username": "u", "apikey": LEAK}}),
        ),
        (
            "MediaServers",
            json!({"name": "e", "type": "emby", "enabled": false,
                                "config": {"apikey": LEAK, "host": "http://127.0.0.1:1"}}),
        ),
        (
            "Storages",
            json!({"name": "s", "type": "alist", "config": {"token": LEAK, "password": LEAK, "cookie": LEAK}}),
        ),
    ] {
        calls.push(("/system/settings".to_owned(), upsert(key, &item)));
        calls.push((
            "/system/settings".to_owned(),
            json!({"setting_key": key, "value": [item]}),
        ));
    }
    for (path, body) in calls {
        let (_, reply) = harness.call("POST", &path, body.clone()).await;
        assert!(!reply.is_null(), "{path}");
        assert!(
            !reply.to_string().contains(LEAK),
            "{path} {}：{reply}",
            body["setting_key"]
        );
    }
}

/// 内置浏览器去掉以后（#118），它的设置只是不用：读得到、写得进，保存别的设置时原样留在 `app.env` 里，退回旧版还能用。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unused_browser_settings_are_kept() {
    let harness = Harness::new("config_write_browser").await;
    let kept = [
        ("BROWSER_EMULATION", json!("flaresolverr")),
        ("CLOAKBROWSER_HUMANIZE", json!(false)),
        ("CLOAKBROWSER_HUMAN_PRESET", json!("careful")),
        ("CLOAKBROWSER_MAX_CONCURRENCY", json!(2)),
        ("CLOAKBROWSER_QUEUE_TIMEOUT", json!(61)),
        ("CLOAKBROWSER_OPERATION_TIMEOUT", json!(121)),
        ("CLOAKBROWSER_CLOSE_TIMEOUT", json!(6)),
    ];
    // 后两行不是设置项，只有旧镜像的入口脚本会读。
    let original = "BROWSER_EMULATION='flaresolverr'\nCLOAKBROWSER_HUMANIZE='false'\n\
        CLOAKBROWSER_HUMAN_PRESET='careful'\nCLOAKBROWSER_MAX_CONCURRENCY='2'\n\
        CLOAKBROWSER_QUEUE_TIMEOUT='61'\nCLOAKBROWSER_OPERATION_TIMEOUT='121'\n\
        CLOAKBROWSER_CLOSE_TIMEOUT='6'\nCLOAKBROWSER_BINARY_PATH='/x/chrome'\n\
        CLOAKBROWSER_CACHE_DIR='/config/.browser'\n";
    let mut scenario = empty_scenario();
    scenario["env_file"] = json!(original);
    harness.reset(&scenario).await;
    let read = async || {
        let (status, reply) = harness.call("GET", "/system/env", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        reply["data"].clone()
    };

    // 页面不再提交 `BROWSER_EMULATION`，保存站点设置不会动它。
    let page = json!({"FLARESOLVERR_URL": "http://solver.example:8191", "TMDB_LOCALE": "en"});
    let (status, reply) = harness.call("POST", "/system/env", page).await;
    assert_eq!((status, &reply["success"]), (StatusCode::OK, &json!(true)));
    let text = harness.env_file().unwrap();
    for line in original.lines() {
        assert!(text.lines().any(|kept| kept == line), "{line}：\n{text}");
    }
    assert!(
        text.contains("FLARESOLVERR_URL='http://solver.example:8191'"),
        "{text}"
    );
    let shown = read().await;
    for (key, value) in &kept {
        assert_eq!(&shown[*key], value, "{key}");
    }

    // 仍然能改。
    let change = json!({"BROWSER_EMULATION": "cloakbrowser", "CLOAKBROWSER_MAX_CONCURRENCY": 4});
    let (status, reply) = harness.call("POST", "/system/env", change).await;
    assert_eq!((status, &reply["success"]), (StatusCode::OK, &json!(true)));
    let shown = read().await;
    assert_eq!(shown["BROWSER_EMULATION"], "cloakbrowser");
    assert_eq!(shown["CLOAKBROWSER_MAX_CONCURRENCY"], 4);
    assert_eq!(shown["CLOAKBROWSER_QUEUE_TIMEOUT"], 61);
}

/// 普通用户与管理用户都写不了系统配置和规则，请求也不留下任何改动。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_superusers_can_write() {
    let harness = Harness::new("config_write_guard").await;
    let mut scenario = empty_scenario();
    scenario["config"] = json!({
        "CustomFilterRules": [{"id": "A", "name": "甲"}],
        "UserFilterRuleGroups": [{"name": "组", "rule_string": "4K"}],
    });
    harness.reset(&scenario).await;
    let before = (harness.env_file(), harness.config().await);
    let writes = [
        ("POST", "/system/env", json!({"PORT": 1})),
        ("POST", "/system/setting/PORT", json!(1)),
        (
            "POST",
            "/system/settings",
            json!({"setting_key": "PORT", "value": 1}),
        ),
        ("POST", "/system/identifiers", json!({"identifiers": ["x"]})),
        ("GET", "/system/identifiers", Value::Null),
        (
            "POST",
            "/rule/custom",
            json!({"rule_id": "B", "name": "乙"}),
        ),
        ("PUT", "/rule/custom/reorder", json!({"rule_ids": ["A"]})),
        ("PUT", "/rule/custom/A", json!({"name": "改"})),
        ("DELETE", "/rule/custom/A", Value::Null),
        (
            "POST",
            "/rule/groups",
            json!({"name": "二", "rule_string": "4K"}),
        ),
        ("PUT", "/rule/groups/reorder", json!({"names": ["组"]})),
        ("PUT", "/rule/groups/组", json!({"rule_string": "4K"})),
        ("DELETE", "/rule/groups/组", Value::Null),
    ];
    for user in ["user", "manager"] {
        for (method, path, body) in &writes {
            let (status, _) = harness
                .send(&json!({"method": method, "path": path, "body": body, "user": user}))
                .await;
            assert!(
                matches!(status.as_u16(), 400 | 401 | 403),
                "{user} {method} {path}：{status}"
            );
        }
    }
    assert_eq!((harness.env_file(), harness.config().await), before);
    assert!(harness.events.lock().unwrap().is_empty());
}

/// 网页账号只能用开通的功能；没开通的接口在鉴权之后就被拒绝。
#[tokio::test]
async fn web_accounts_are_limited_to_their_features() {
    let harness = Harness::new("config_write_access").await;
    let status = async |permissions: Value, method: &str, path: &str, body: Value| {
        sqlx::query("UPDATE \"user\" SET permissions = CAST($1 AS json) WHERE name = 'user'")
            .bind(permissions.to_string())
            .execute(&harness.pool)
            .await
            .unwrap();
        let mut request = json!({"method": method, "path": path, "user": "user"});
        if !body.is_null() {
            request["body"] = body;
        }
        let (status, reply) = harness.send(&request).await;
        let refused = status == StatusCode::FORBIDDEN;
        if refused {
            assert_eq!(reply["message"], "用户权限不足", "{path}");
        }
        !refused
    };
    // (权限, 方法, 路径, 放行)
    let cases = [
        (json!({}), "GET", "/subscribe/", false),
        (json!({"subscribe": true}), "GET", "/subscribe/", true),
        (json!({"search": true}), "GET", "/subscribe/", false),
        (json!({"search": true}), "GET", "/site/rss", false),
        (json!({"subscribe": true}), "GET", "/site/rss", true),
        (json!({"subscribe": true}), "GET", "/site/", false),
        (json!({"manage": true}), "GET", "/site/", true),
        (
            json!({"manage": true}),
            "GET",
            "/system/nettest/targets",
            false,
        ),
        (json!({"manage": true}), "GET", "/site/auth", false),
        (json!({"search": true}), "GET", "/transfer/queue", false),
    ];
    for (permissions, method, path, allowed) in cases {
        let found = status(permissions.clone(), method, path, Value::Null).await;
        assert_eq!(found, allowed, "{permissions} {path}");
    }
    // 电影与电视剧订阅分开授权。
    for (kind, allowed) in [("电影", true), ("电视剧", false)] {
        let body = json!({"name": "片名", "type": kind});
        let movies = json!({"subscribe": true, "features": {"subscribe.tv": false}});
        let found = status(movies, "PUT", "/subscribe/", body).await;
        assert_eq!(found, allowed, "{kind}");
    }
    // 超级管理员不受影响。
    let (found, _) = harness
        .call("GET", "/system/nettest/targets", Value::Null)
        .await;
    assert_eq!(found, StatusCode::OK);
}
