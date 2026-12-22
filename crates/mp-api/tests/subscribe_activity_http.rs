//! 订阅活动与执行日志接口的契约回放和访问控制（工单 #78）。
//!
//! `contracts/subscribe_activity/api.json` 由 `scripts/export_subscribe_activity_contract.py` 在 Python 版上导出。
//! 这里在临时库上建同名用户、注入固定时钟，按同样的次序改动日志目录并发请求，逐项比较状态码、响应头、JSON、
//! 文本与 ZIP 条目；日志实时流每次轮询的输出与契约的一段对应。
//!
//! 契约之外的用例核对：缺少凭据或凭据用途不对时拒绝；实时流在令牌失效、用户停用或降权、订阅转移或删除、服务
//! 停止后结束；实时流不占用数据库连接。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;
use http_body_util::BodyExt as _;
use jiff::Timestamp;
use mp_api::subscriptions::{LogStreamTiming, SubscriptionRuntime};
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_auth::store::UserRecord;
use mp_auth::token::{Purpose, TokenClaims, create_access_token, unix_now};
use mp_config::{Environment, PyValue, Settings};
use mp_runtime::clock::{ManualClock, format_local};
use mp_search::ports::StopFlag;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use support::TestDb;
use tower::ServiceExt as _;

const HEADERS: [&str; 4] = [
    "content-type",
    "cache-control",
    "content-disposition",
    "x-accel-buffering",
];
const KEEPALIVE: &str = ": keepalive\n\n";
/// 等一段流输出的上限，远大于轮询间隔。
const PATIENCE: Duration = Duration::from_secs(20);

fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/subscribe_activity/api.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn list(value: &Value) -> &Vec<Value> {
    value.as_array().unwrap()
}

/// 临时目录（删除时清理）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let name = format!("mp-api-activity-{label}-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Harness {
    _db: TestDb,
    sandbox: TempDir,
    pool: PgPool,
    service: Arc<AuthService>,
    app: Router,
    stop: StopFlag,
    principals: Map<String, Value>,
}

/// 契约回放用：轮询很快，核对间隔远超用例时长。
const REPLAY: LogStreamTiming = LogStreamTiming {
    poll: Duration::from_millis(1),
    recheck: Duration::from_hours(1),
};
/// 访问控制用：每次轮询都重新核对。
const STRICT: LogStreamTiming = LogStreamTiming {
    poll: Duration::from_millis(5),
    recheck: Duration::ZERO,
};

impl Harness {
    async fn new(label: &str, contract: &Value, logs: LogStreamTiming) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let sandbox = TempDir::new(label);
        let root = sandbox.0.display().to_string();
        for dir in ["config/logs", "secrets", "public"] {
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
        let settings = Settings::load_with(
            env,
            vec![(
                "FRONTEND_PATH".to_owned(),
                PyValue::str(format!("{root}/public")),
            )],
        )
        .unwrap();
        let service = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&service));
        let stop = StopFlag::default();
        let start: Timestamp = contract["start"].as_str().unwrap().parse().unwrap();
        state.set_subscriptions(SubscriptionRuntime {
            clock: Arc::new(ManualClock::new(start)),
            logs,
            stop: stop.clone(),
            ..SubscriptionRuntime::default()
        });
        let app = mp_api::router(state);
        let principals = contract["principals"].as_object().unwrap().clone();
        for principal in principals.values() {
            sqlx::query(
                "INSERT INTO \"user\" (id, name, account_type, hashed_password, is_active, is_superuser, is_otp, \
                 permissions, notification_identity) OVERRIDING SYSTEM VALUE \
                 VALUES ($1, $2, 'local', '', true, $3, false, '{}', $2)",
            )
            .bind(i32::try_from(principal["id"].as_i64().unwrap()).unwrap())
            .bind(principal["name"].as_str().unwrap())
            .bind(principal["is_superuser"].as_bool().unwrap())
            .execute(&pool)
            .await
            .unwrap();
        }
        for statement in list(&contract["seed"]) {
            sqlx::query(AssertSqlSafe(statement.as_str().unwrap().to_owned()))
                .execute(&pool)
                .await
                .unwrap();
        }
        Self {
            _db: db,
            sandbox,
            pool,
            service,
            app,
            stop,
            principals,
        }
    }

    fn logs(&self) -> PathBuf {
        self.sandbox.0.join("config/logs")
    }

    fn clear_logs(&self) {
        std::fs::remove_dir_all(self.logs()).unwrap();
        std::fs::create_dir(self.logs()).unwrap();
    }

    fn token(&self, user: &str, purpose: Purpose, expires: Option<i64>) -> String {
        self.token_at(user, purpose, expires, unix_now())
    }

    fn token_at(&self, user: &str, purpose: Purpose, expires: Option<i64>, now: f64) -> String {
        let principal = &self.principals[user];
        let user = UserRecord {
            id: principal["id"].as_i64().unwrap(),
            name: user.to_owned(),
            hashed_password: Some(String::new()),
            is_superuser: principal["is_superuser"].as_bool().unwrap(),
            notification_identity: user.to_owned(),
            ..UserRecord::default()
        };
        let claims = TokenClaims {
            purpose,
            expires_delta: expires,
            ..self.service.token_claims(&user, 1)
        };
        create_access_token(&self.service.token_config(), &claims, now).unwrap()
    }

    async fn send(&self, uri: &str, bearer: Option<&str>, resource: Option<&str>) -> Response {
        let mut request = Request::get(format!("/api/v1{uri}"));
        if let Some(token) = bearer {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if let Some(token) = resource {
            let name = self.service.cookie_name();
            request = request.header("cookie", format!("{name}={token}"));
        }
        let request = request.body(Body::empty()).unwrap();
        self.app.clone().oneshot(request).await.unwrap()
    }

    /// 以指定用户的两种凭据请求。
    async fn get(&self, uri: &str, user: &str) -> Response {
        let bearer = self.token(user, Purpose::Authentication, None);
        let resource = self.token(user, Purpose::Resource, None);
        self.send(uri, Some(&bearer), Some(&resource)).await
    }

    async fn execute(&self, sql: &str) {
        sqlx::query(AssertSqlSafe(sql.to_owned()))
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

fn headers(response: &Response) -> Map<String, Value> {
    HEADERS
        .into_iter()
        .filter_map(|name| {
            let value = response.headers().get(name)?.to_str().unwrap();
            Some((name.to_owned(), json!(value)))
        })
        .collect()
}

async fn bytes(response: Response) -> Vec<u8> {
    let body = tokio::time::timeout(PATIENCE, response.into_body().collect());
    body.await.unwrap().unwrap().to_bytes().to_vec()
}

/// ZIP 条目：文件名、内容与压缩方式，按目录次序。
fn unzip(archive: &[u8]) -> Vec<Value> {
    let short = |at: usize| usize::from(u16::from_le_bytes([archive[at], archive[at + 1]]));
    let long = |at: usize| u32::from_le_bytes(archive[at..at + 4].try_into().unwrap());
    let long_size = |at: usize| usize::try_from(long(at)).unwrap();
    let end = archive.len() - 22;
    assert_eq!(long(end), 0x0605_4b50, "目录结尾");
    let mut at = long_size(end + 16);
    let mut entries = Vec::new();
    for _ in 0..short(end + 10) {
        assert_eq!(long(at), 0x0201_4b50, "目录条目");
        let (name, size) = (short(at + 28), long_size(at + 20));
        let title = std::str::from_utf8(&archive[at + 46..at + 46 + name]).unwrap();
        let local = long_size(at + 42);
        assert_eq!(long(local), 0x0403_4b50, "条目头");
        let start = local + 30 + short(local + 26) + short(local + 28);
        let mut content = Vec::new();
        flate2::read::DeflateDecoder::new(&archive[start..start + size])
            .read_to_end(&mut content)
            .unwrap();
        assert_eq!(content.len(), long_size(at + 24));
        let mut crc = flate2::Crc::new();
        crc.update(&content);
        assert_eq!(crc.sum(), long(at + 16));
        entries.push(json!([
            title,
            String::from_utf8(content).unwrap(),
            short(at + 10)
        ]));
        at += 46 + name + short(at + 30) + short(at + 32);
    }
    entries
}

/// 改动日志目录，与导出脚本的 `_touch` 相同。
fn touch(root: &Path, action: &Value) {
    let path = root.join(action["path"].as_str().unwrap());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let content = action["content"].as_str().unwrap_or_default();
    match action["file"].as_str().unwrap() {
        "write" => {
            std::fs::write(&path, content).unwrap();
            let modified = Duration::from_secs(action["mtime"].as_u64().unwrap());
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + modified)
                .unwrap();
        }
        "append" => {
            let mut file = std::fs::File::options().append(true).open(&path).unwrap();
            std::io::Write::write_all(&mut file, content.as_bytes()).unwrap();
        }
        "rename" => {
            std::fs::rename(&path, root.join(action["target"].as_str().unwrap())).unwrap();
        }
        "symlink" => {
            std::os::unix::fs::symlink(action["target"].as_str().unwrap(), &path).unwrap();
        }
        other => panic!("未知操作 {other}"),
    }
}

/// 流的下一段；结束时为 `None`。
async fn segment(body: &mut Body) -> Option<String> {
    let frame = tokio::time::timeout(PATIENCE, body.frame())
        .await
        .expect("实时流没有动静")?;
    let data = frame.unwrap().into_data().unwrap();
    Some(String::from_utf8(data.to_vec()).unwrap())
}

/// 请求地址：契约里的路径按 URL 规则编码，已有的 `%` 不变。
fn uri(request: &Value) -> String {
    let mut out = String::new();
    for byte in request["path"].as_str().unwrap().bytes() {
        if byte == b' ' || !byte.is_ascii() {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        } else {
            out.push(char::from(byte));
        }
    }
    if let Some(query) = request["query"].as_object() {
        let mut encoded = form_urlencoded::Serializer::new(String::new());
        for (key, value) in query {
            encoded.append_pair(key, value.as_str().unwrap());
        }
        out = format!("{out}?{}", encoded.finish());
    }
    out
}

/// 与 Python 有意不同的响应；其余必须逐项一致。
fn intended_difference(request: &Value) -> Option<(u16, &'static str)> {
    match request["path"].as_str().unwrap() {
        // 编号超出 64 位整数：Python 查询时报错返回 500；编码后的 `/`：Python 解码后再匹配路由，得到 404。
        // 这里都是参数错误。
        "/subscribe/99999999999999999999/activity" | "/subscribe/..%2F..%2Fmoviepilot/logs" => {
            Some((422, "请求参数不正确"))
        }
        _ => None,
    }
}

#[tokio::test]
async fn api_matches_python_contract() {
    let contract = contract();
    let h = Harness::new("activity_http", &contract, REPLAY).await;
    let start: Timestamp = contract["start"].as_str().unwrap().parse().unwrap();
    // 归档名使用本地时间，导出时的时区是东八区。
    let stamp = format_local(start)
        .replace(['-', ':'], "")
        .replace(' ', "-");
    let expected = |value: &Value| -> Value {
        serde_json::from_str(&value.to_string().replace("20261210-160000", &stamp)).unwrap()
    };
    let (mut failures, mut steps, mut differences) = (Vec::new(), 0, 0);
    for scenario in list(&contract["scenarios"]) {
        let name = scenario["name"].as_str().unwrap();
        h.clear_logs();
        for (index, step) in list(&scenario["steps"]).iter().enumerate() {
            steps += 1;
            if step.get("file").is_some() {
                touch(&h.logs(), step);
                continue;
            }
            let want = expected(&step["response"]);
            if let Some(stream) = step.get("stream") {
                let path = format!(
                    "/subscribe/{}/logs?length={}",
                    stream["id"], stream["length"]
                );
                let response = h.get(&path, stream["user"].as_str().unwrap()).await;
                assert_eq!(response.status(), StatusCode::OK);
                let headers = headers(&response);
                let mut body = response.into_body();
                let mut segments = vec![segment(&mut body).await.unwrap()];
                for action in list(&step["actions"]) {
                    if !action.is_null() {
                        touch(&h.logs(), action);
                    }
                    segments.push(segment(&mut body).await.unwrap());
                }
                let got = json!({"headers": headers, "segments": segments});
                if got != want {
                    failures.push(format!("{name}#{index}\n  期望 {want}\n  实际 {got}"));
                }
                continue;
            }
            let request = &step["request"];
            let response = h
                .get(&uri(request), request["user"].as_str().unwrap())
                .await;
            let status = response.status().as_u16();
            let mut got = json!({"status": status, "headers": headers(&response)});
            let content = bytes(response).await;
            match got["headers"]["content-type"].as_str().unwrap_or_default() {
                "application/json" => got["json"] = serde_json::from_slice(&content).unwrap(),
                "application/zip" => got["zip"] = unzip(&content).into(),
                _ => got["text"] = String::from_utf8(content).unwrap().into(),
            }
            if let Some((status, message)) = intended_difference(request) {
                assert_eq!(got["status"], status, "{request}: {got}");
                assert_eq!(got["json"]["message"], message, "{request}: {got}");
                assert_ne!(got, want, "{request}: 差异已不存在");
                differences += 1;
            } else if got != want {
                failures.push(format!(
                    "{name}#{index} {request}\n  期望 {want}\n  实际 {got}"
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} 处与 Python 契约不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(differences, 2);
    assert_eq!(json!(steps), contract["meta"]["steps"]);
}

/// 活动只认登录令牌，日志只认资源令牌；缺少、用途不对、过期或属于停用用户的都拒绝，内容不外泄。
#[tokio::test]
async fn credentials_are_required_and_not_interchangeable() {
    let contract = contract();
    let h = Harness::new("activity_http_auth", &contract, STRICT).await;
    let log = h.logs().join("subscriptions");
    std::fs::create_dir(&log).unwrap();
    std::fs::write(log.join("1.log"), "机密内容\n").unwrap();
    let access = h.token("user", Purpose::Authentication, None);
    let resource = h.token("user", Purpose::Resource, None);
    let expired = h.token_at("user", Purpose::Resource, Some(1), unix_now() - 60.0);
    let logs = [
        "/subscribe/1/logs",
        "/subscribe/1/logs?length=-1",
        "/subscribe/1/logs/download",
    ];
    for path in logs {
        for (bearer, cookie) in [
            (None, None),
            (Some(&access), None),
            (None, Some(&access)),
            (Some(&resource), None),
            (None, Some(&expired)),
            (None, Some(&format!("{resource}x"))),
        ] {
            let response = h
                .send(path, bearer.map(String::as_str), cookie.map(String::as_str))
                .await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
            assert!(
                !String::from_utf8(bytes(response).await)
                    .unwrap()
                    .contains("机密")
            );
        }
    }
    let activity = ["/subscribe/1/activity", "/subscribe/1/activity/evt-1"];
    for path in activity {
        for (bearer, cookie) in [
            (None, None),
            (None, Some(&resource)),
            (Some(&resource), None),
        ] {
            let response = h
                .send(path, bearer.map(String::as_str), cookie.map(String::as_str))
                .await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
    }
    // 参数校验在鉴权之后，未登录时看不出参数是否合法。
    let response = h.send("/subscribe/x/logs?length=x", None, None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    for path in logs.into_iter().skip(1).chain(activity) {
        assert_eq!(h.get(path, "user").await.status(), StatusCode::OK, "{path}");
    }
    h.execute("UPDATE \"user\" SET is_active = false WHERE name = 'user'")
        .await;
    for path in logs.into_iter().chain(activity) {
        let status = h.get(path, "user").await.status();
        assert!(status.is_client_error(), "{path}: {status}");
    }
}

/// 请求里没有能改变日志位置的输入：编号只接受正整数，多余的查询参数不起作用，管道等特殊文件不读取。
#[tokio::test]
async fn log_location_cannot_be_influenced() {
    let contract = contract();
    let h = Harness::new("activity_http_path", &contract, STRICT).await;
    let logs = h.logs();
    std::fs::create_dir_all(logs.join("plugins")).unwrap();
    std::fs::create_dir(logs.join("subscriptions")).unwrap();
    for path in ["moviepilot.log", "plugins/1.log", "../secret.log", "1.log"] {
        std::fs::write(logs.join(path), "机密内容\n").unwrap();
    }
    let ids = [
        "..%2F..%2Fsecret",
        "..%2fmoviepilot",
        "%2E%2E%2Fmoviepilot",
        "1%2F..%2F..%2Fmoviepilot",
        "1.log",
        "1%00",
        "%EF%BC%91",
        "0x1",
        "-1",
        "0",
    ];
    for id in ids {
        for suffix in ["logs?length=-1", "logs", "logs/download"] {
            let path = format!("/subscribe/{id}/{suffix}");
            let response = h.get(&path, "admin").await;
            assert!(response.status().is_client_error(), "{path}");
            assert!(
                !String::from_utf8(bytes(response).await)
                    .unwrap()
                    .contains("机密")
            );
        }
    }
    for query in [
        "logfile=..%2Fmoviepilot.log",
        "name=moviepilot",
        "path=%2Fetc%2Fpasswd",
    ] {
        let path = format!("/subscribe/1/logs?length=-1&{query}");
        let response = h.get(&path, "user").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(bytes(response).await.is_empty(), "{path}");
        let archive = h
            .get(&format!("/subscribe/1/logs/download?{query}"), "user")
            .await;
        let entries = unzip(&bytes(archive).await);
        assert_eq!(entries.len(), 1);
        assert!(entries[0][0].as_str().unwrap().ends_with("/README.txt"));
    }
    // 流打开之后把日志换成符号链接：读取中断，不会输出目标内容。
    let path = logs.join("subscriptions/1.log");
    std::fs::write(&path, "正常\n").unwrap();
    let mut body = h.get("/subscribe/1/logs", "user").await.into_body();
    assert_eq!(
        segment(&mut body).await.unwrap(),
        format!("data: 正常\n\n{KEEPALIVE}")
    );
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("../moviepilot.log", &path).unwrap();
    let frame = tokio::time::timeout(PATIENCE, body.frame()).await.unwrap();
    assert!(frame.unwrap().is_err());
    assert!(body.frame().await.is_none());
}

/// 订阅日志实时流；读取过第一段。
async fn open(h: &Harness, user: &str, resource: &str) -> Body {
    let response = h.send("/subscribe/1/logs", None, Some(resource)).await;
    assert_eq!(response.status(), StatusCode::OK, "{user}");
    let mut body = response.into_body();
    for _ in 0..3 {
        assert_eq!(segment(&mut body).await.as_deref(), Some(KEEPALIVE));
    }
    body
}

/// 条件改变后流应当结束，且不再输出之后写入的日志。
async fn assert_ends(h: &Harness, mut body: Body, reason: &str) {
    let directory = h.logs().join("subscriptions");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("1.log"), "之后的内容\n").unwrap();
    assert_eq!(segment(&mut body).await, None, "{reason}");
    h.clear_logs();
}

/// 令牌失效、用户停用、降权或改名、订阅转移或删除之后实时流断开。
#[tokio::test]
async fn stream_ends_when_access_is_lost() {
    let contract = contract();
    let h = Harness::new("activity_http_sse", &contract, STRICT).await;
    for (reason, user, change, restore) in [
        (
            "订阅转移给别人",
            "user",
            "UPDATE subscribe SET username = 'other' WHERE id = 1",
            "UPDATE subscribe SET username = 'user' WHERE id = 1",
        ),
        (
            "用户停用",
            "user",
            "UPDATE \"user\" SET is_active = false WHERE name = 'user'",
            "UPDATE \"user\" SET is_active = true WHERE name = 'user'",
        ),
        (
            "用户改名",
            "user",
            "UPDATE \"user\" SET name = 'renamed' WHERE name = 'user'",
            "UPDATE \"user\" SET name = 'user' WHERE name = 'renamed'",
        ),
        (
            "管理员降权",
            "admin",
            "UPDATE \"user\" SET is_superuser = false WHERE name = 'admin'",
            "UPDATE \"user\" SET is_superuser = true WHERE name = 'admin'",
        ),
        (
            "核对时数据库出错",
            "user",
            "ALTER TABLE subscribe RENAME TO subscribe_gone",
            "ALTER TABLE subscribe_gone RENAME TO subscribe",
        ),
        (
            "用户删除",
            "user",
            "UPDATE \"user\" SET id = 99 WHERE name = 'user'",
            "UPDATE \"user\" SET id = 2 WHERE name = 'user'",
        ),
        (
            "订阅删除，管理员也一样",
            "admin",
            "DELETE FROM subscribe WHERE id = 1",
            "SELECT 1",
        ),
    ] {
        let resource = h.token(user, Purpose::Resource, None);
        let body = open(&h, user, &resource).await;
        h.execute(change).await;
        assert_ends(&h, body, reason).await;
        h.execute(restore).await;
    }
}

/// 令牌过期后实时流断开。
#[tokio::test]
async fn stream_ends_when_the_token_expires() {
    let contract = contract();
    let h = Harness::new("activity_http_expiry", &contract, STRICT).await;
    let resource = h.token("user", Purpose::Resource, Some(2));
    let mut body = open(&h, "user", &resource).await;
    let ended = tokio::time::timeout(PATIENCE, async {
        while let Some(text) = segment(&mut body).await {
            assert_eq!(text, KEEPALIVE);
        }
    });
    ended.await.expect("令牌过期后应断开");
    let refused = h.send("/subscribe/1/logs", None, Some(&resource)).await;
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
}

/// 服务停止时全部实时流立即结束；流在等待期间不占用数据库连接。
#[tokio::test]
async fn streams_hold_no_connections_and_end_on_shutdown() {
    let contract = contract();
    let h = Harness::new("activity_http_stop", &contract, STRICT).await;
    let resource = h.token("user", Purpose::Resource, None);
    let mut streams = Vec::new();
    for _ in 0..usize::try_from(h.pool.options().get_max_connections()).unwrap() * 3 {
        streams.push(open(&h, "user", &resource).await);
    }
    // 归还连接在后台进行，等它完成。
    let idle = async {
        while h.pool.num_idle() < usize::try_from(h.pool.size()).unwrap() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let idle = tokio::time::timeout(PATIENCE, idle).await;
    idle.expect("等待期间不应占用连接");
    let response = h.get("/subscribe/1/activity", "user").await;
    assert_eq!(response.status(), StatusCode::OK);
    h.stop.stop();
    for body in streams {
        assert_ends(&h, body, "服务停止").await;
    }
}
