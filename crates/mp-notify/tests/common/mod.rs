//! 契约回放公共设施：本地 mock 服务、日志捕获、可预测的运行时钩子与比较规则。
//!
//! 归一化规则（仅限本质上不确定的部分）：
//! - `{mock}`、`{tmp}`、`{user_agent}` 占位符替换为本次测试的实际值；
//! - multipart 边界替换为 `{boundary}`；
//! - 请求头只比较 Python 侧记录的白名单：`content-type`、`authorizationtype`、`authorization`、
//!   `x-wechat-uin` 恒比较；`accept` 仅在 Python 发送时比较；`user-agent` 仅在 Python 值不是
//!   `python-*` 库默认值时比较；
//! - 日志中 `ConnectionError: ...` 之后的底层传输错误描述（Python 为 urllib3 异常文本）不比较；
//! - mp-http 对断开连接的幂等请求（GET）会重放一次：mock 对紧随断开之后的相同 GET 再次断开且
//!   不记录（见 crate 文档“有意差异”）。
#![allow(dead_code, clippy::missing_panics_doc)]

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use mp_notify::runtime::{BoxFuture, Hooks, NotifyEnv, SleepKind};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// 读取契约文件。
pub fn load(rel: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/notify")
        .join(rel);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("读取 {}：{e}", path.display()));
    serde_json::from_str(&text).expect("契约 JSON")
}

/// 场景列表。
pub fn scenarios(doc: &Value) -> Vec<Value> {
    doc["scenarios"].as_array().expect("scenarios").clone()
}

pub const USER_AGENT: &str = "{user_agent}";

// ------------------------------------------------------------------ mock 服务

#[derive(Default)]
struct MockState {
    queue: VecDeque<Value>,
    requests: Vec<Value>,
    last_dropped: Option<RawRequest>,
}

#[derive(Clone, PartialEq, Eq)]
struct RawRequest {
    method: String,
    target: String,
    body: Vec<u8>,
}

/// 按脚本顺序响应并记录请求的 HTTP/1.1 mock。
#[derive(Clone)]
pub struct Mock {
    pub base: String,
    state: Arc<Mutex<MockState>>,
}

impl Mock {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let state = Arc::new(Mutex::new(MockState::default()));
        let shared = state.clone();
        let mock_base = base.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(serve(stream, shared.clone(), mock_base.clone()));
            }
        });
        Self { base, state }
    }

    pub fn push_responses(&self, responses: &[Value]) {
        let mut state = self.state.lock().unwrap();
        state.queue.clear();
        state.requests.clear();
        state.last_dropped = None;
        state.queue.extend(responses.iter().cloned());
    }

    pub fn requests(&self) -> Vec<Value> {
        self.state.lock().unwrap().requests.clone()
    }

    pub fn unused(&self) -> usize {
        self.state.lock().unwrap().queue.len()
    }
}

async fn read_request(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
) -> Option<(String, String, Vec<(String, String)>, Vec<u8>)> {
    let mut chunk = vec![0u8; 65536];
    loop {
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
            let mut lines = head.split("\r\n");
            let request_line = lines.next()?.to_owned();
            let mut parts = request_line.split(' ');
            let method = parts.next()?.to_owned();
            let target = parts.next()?.to_owned();
            let headers: Vec<(String, String)> = lines
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
                .collect();
            let length: usize = headers
                .iter()
                .find(|(k, _)| k == "content-length")
                .and_then(|(_, v)| v.parse().ok())
                .unwrap_or(0);
            let body_start = end + 4;
            while buffer.len() < body_start + length {
                let n = stream.read(&mut chunk).await.ok()?;
                if n == 0 {
                    return None;
                }
                buffer.extend_from_slice(&chunk[..n]);
            }
            let body = buffer[body_start..body_start + length].to_vec();
            buffer.drain(..body_start + length);
            return Some((method, target, headers, body));
        }
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
}

const HEADER_WHITELIST: [&str; 6] = [
    "content-type",
    "accept",
    "user-agent",
    "authorizationtype",
    "authorization",
    "x-wechat-uin",
];

fn render(
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: &[u8],
    base: &str,
) -> Value {
    let url = mp_http::Url::parse(&format!("http://mock{target}")).expect("url");
    let query: Vec<Value> = url.query_pairs().map(|(k, v)| json!([k, v])).collect();
    let mut rendered = Map::new();
    let mut body = body.to_vec();
    for name in HEADER_WHITELIST {
        if let Some((_, value)) = headers.iter().find(|(k, _)| k == name) {
            let mut value = value.clone();
            if name == "content-type"
                && let Some((_, boundary)) = value.clone().split_once("boundary=")
            {
                value = value.replace(boundary, "{boundary}");
                body = replace_bytes(&body, boundary.as_bytes(), b"{boundary}");
            }
            rendered.insert(
                name.to_owned(),
                Value::String(value.replace(base, "{mock}")),
            );
        }
    }
    let mut entry = json!({
        "method": method,
        "path": url.path(),
        "query": query,
        "headers": rendered,
    });
    match String::from_utf8(body.clone()) {
        Ok(text) => entry["body"] = Value::String(text.replace(base, "{mock}")),
        Err(_) => {
            entry["body_b64"] =
                Value::String(base64::engine::general_purpose::STANDARD.encode(&body));
        }
    }
    entry
}

fn replace_bytes(haystack: &[u8], needle: &[u8], with: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(haystack.len());
    let mut i = 0;
    while i < haystack.len() {
        if !needle.is_empty() && haystack[i..].starts_with(needle) {
            out.extend_from_slice(with);
            i += needle.len();
        } else {
            out.push(haystack[i]);
            i += 1;
        }
    }
    out
}

async fn serve(mut stream: TcpStream, state: Arc<Mutex<MockState>>, base: String) {
    let mut buffer = Vec::new();
    while let Some((method, target, headers, body)) = read_request(&mut stream, &mut buffer).await {
        let raw = RawRequest {
            method: method.clone(),
            target: target.clone(),
            body: body.clone(),
        };
        let spec = {
            let mut state = state.lock().unwrap();
            if method == "GET" && state.last_dropped.as_ref() == Some(&raw) {
                // mp-http 对断开的幂等请求重放一次：同样断开、不记录。
                state.last_dropped = None;
                None
            } else {
                state.last_dropped = None;
                state
                    .requests
                    .push(render(&method, &target, &headers, &body, &base));
                let spec = state
                    .queue
                    .pop_front()
                    .unwrap_or_else(|| json!({"status": 599, "text": "unexpected request"}));
                if spec.get("drop").and_then(Value::as_bool) == Some(true) {
                    state.last_dropped = Some(raw);
                    None
                } else {
                    Some(spec)
                }
            }
        };
        let Some(spec) = spec else {
            let _ = stream.shutdown().await;
            return;
        };
        let status = spec.get("status").and_then(Value::as_u64).unwrap_or(200);
        let (payload, content_type) = if let Some(json_body) = spec.get("json") {
            (
                mp_notify::py::dumps(json_body, false).into_bytes(),
                "application/json".to_owned(),
            )
        } else if let Some(b64) = spec.get("body_b64").and_then(Value::as_str) {
            (
                base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .unwrap(),
                spec.get("content_type")
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream")
                    .to_owned(),
            )
        } else {
            (
                mp_notify::py::py_str(spec.get("text").unwrap_or(&json!(""))).into_bytes(),
                spec.get("content_type")
                    .and_then(Value::as_str)
                    .unwrap_or("text/plain; charset=utf-8")
                    .to_owned(),
            )
        };
        let reason = mp_http::StatusCode::from_u16(u16::try_from(status).unwrap())
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or("");
        let mut head = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n");
        if let Some(extra) = spec.get("headers").and_then(Value::as_object) {
            for (k, v) in extra {
                let _ = write!(head, "{k}: {}\r\n", v.as_str().unwrap_or_default());
            }
        }
        let _ = write!(head, "Content-Length: {}\r\n\r\n", payload.len());
        if stream.write_all(head.as_bytes()).await.is_err()
            || stream.write_all(&payload).await.is_err()
        {
            return;
        }
    }
}

// ------------------------------------------------------------------ 运行时钩子

/// 与导出脚本一致的可预测钩子。
#[derive(Default)]
pub struct FakeHooks {
    pub sleeps: Mutex<Vec<Value>>,
    pub offset: Mutex<f64>,
    pub monotonic: Mutex<f64>,
    pub uuid_counter: Mutex<u64>,
    pub bytes_counter: Mutex<u64>,
}

impl FakeHooks {
    pub fn new() -> Arc<Self> {
        let hooks = Self::default();
        *hooks.monotonic.lock().unwrap() = 1000.0;
        Arc::new(hooks)
    }

    pub fn advance(&self, seconds: f64) {
        *self.offset.lock().unwrap() += seconds;
    }

    pub fn take_sleeps(&self) -> Vec<Value> {
        std::mem::take(&mut *self.sleeps.lock().unwrap())
    }
}

impl Hooks for FakeHooks {
    fn sleep(&self, kind: SleepKind, seconds: f64) -> BoxFuture<'_, ()> {
        let value = if seconds.fract() == 0.0 && kind == SleepKind::Retry {
            #[allow(clippy::cast_possible_truncation)] // 已确认是整数
            let whole = seconds as i64;
            json!(whole)
        } else {
            json!(seconds)
        };
        self.sleeps
            .lock()
            .unwrap()
            .push(json!([kind.as_str(), value]));
        if kind == SleepKind::Cooldown {
            *self.monotonic.lock().unwrap() += seconds;
        }
        Box::pin(async {})
    }

    fn now(&self) -> f64 {
        1_765_000_000.0 + *self.offset.lock().unwrap()
    }

    fn monotonic(&self) -> f64 {
        *self.monotonic.lock().unwrap()
    }

    fn random_prefix(&self) -> String {
        "2222222222222222".to_owned()
    }

    fn uuid4(&self) -> String {
        let mut counter = self.uuid_counter.lock().unwrap();
        *counter += 1;
        format!("00000000-0000-4000-8000-{:012}", *counter)
    }

    fn urandom(&self, size: usize) -> Vec<u8> {
        let mut counter = self.bytes_counter.lock().unwrap();
        *counter += 1;
        (0..size)
            .map(|i| u8::try_from((usize::try_from(*counter).unwrap() * 16 + i) % 256).unwrap())
            .collect()
    }

    fn getrandbits32(&self) -> u32 {
        3_735_928_559
    }
}

/// 测试环境：不读环境代理、User-Agent 用占位串。
pub fn env(hooks: Arc<FakeHooks>) -> NotifyEnv {
    NotifyEnv {
        hooks,
        proxy: None,
        user_agent: USER_AGENT.to_owned(),
        trust_env: false,
        ..NotifyEnv::default()
    }
}

// ------------------------------------------------------------------ 日志捕获

#[derive(Clone, Default)]
pub struct Logs(pub Arc<Mutex<Vec<Value>>>);

impl Logs {
    pub fn take(&self) -> Vec<Value> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Logs {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let meta = event.metadata();
        if meta.target() != "mp_notify" {
            return;
        }
        let level = match *meta.level() {
            tracing::Level::WARN => "warning",
            tracing::Level::ERROR => "error",
            _ => return,
        };
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.0.lock().unwrap().push(json!([level, visitor.0]));
    }
}

/// 安装当前线程的日志捕获。
pub fn capture_logs() -> (Logs, tracing::subscriber::DefaultGuard) {
    use tracing_subscriber::layer::SubscriberExt as _;
    let logs = Logs::default();
    let subscriber = tracing_subscriber::registry().with(logs.clone());
    // 进程级日志层：否则并行用例的线程先走到日志点时，`tracing` 会把它缓存成关闭，这里就收不到
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
    let guard = tracing::subscriber::set_default(subscriber);
    (logs, guard)
}

// ------------------------------------------------------------------ 占位符与比较

/// 场景输入中的占位符替换为实际值。
pub fn denormalize(value: &Value, base: &str, tmp: &str) -> Value {
    match value {
        Value::String(s) => Value::String(s.replace("{mock}", base).replace("{tmp}", tmp)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|v| denormalize(v, base, tmp)).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), denormalize(v, base, tmp)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// 输出中的实际值换回占位符。
pub fn normalize(value: &Value, base: &str, tmp: &str) -> Value {
    match value {
        Value::String(s) => Value::String(s.replace(base, "{mock}").replace(tmp, "{tmp}")),
        Value::Array(items) => {
            Value::Array(items.iter().map(|v| normalize(v, base, tmp)).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.replace(base, "{mock}"), normalize(v, base, tmp)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn filter_headers(expected: &Value, actual: &Value) -> Value {
    let expected = expected.as_object().cloned().unwrap_or_default();
    let actual = actual.as_object().cloned().unwrap_or_default();
    let mut out = Map::new();
    for (name, value) in &actual {
        let keep = match name.as_str() {
            "accept" => expected.contains_key("accept"),
            "user-agent" => expected
                .get("user-agent")
                .and_then(Value::as_str)
                .is_some_and(|ua| !ua.starts_with("python-")),
            _ => true,
        };
        if keep {
            out.insert(name.clone(), value.clone());
        }
    }
    Value::Object(out)
}

fn expected_headers(expected: &Value) -> Value {
    let mut out = Map::new();
    for (name, value) in expected.as_object().cloned().unwrap_or_default() {
        if name == "user-agent" && value.as_str().is_some_and(|ua| ua.starts_with("python-")) {
            continue;
        }
        out.insert(name, value);
    }
    Value::Object(out)
}

/// 按比较规则规整请求列表。
pub fn compare_requests(name: &str, expected: &[Value], actual: &[Value]) {
    let expected: Vec<Value> = expected
        .iter()
        .map(|r| {
            let mut r = r.clone();
            r["headers"] = expected_headers(&r["headers"]);
            r
        })
        .collect();
    let actual: Vec<Value> = actual
        .iter()
        .zip(expected.iter().map(Some).chain(std::iter::repeat(None)))
        .map(|(a, e)| {
            let mut a = a.clone();
            let empty = json!({});
            a["headers"] = filter_headers(e.map_or(&empty, |e| &e["headers"]), &a["headers"]);
            a
        })
        .collect();
    for (index, (e, a)) in expected.iter().zip(actual.iter()).enumerate() {
        assert_eq!(a, e, "场景 {name} 第 {index} 个请求不一致");
    }
    assert_eq!(
        actual.len(),
        expected.len(),
        "场景 {name} 请求数不一致：{actual:#?}"
    );
}

fn normalize_log(text: &str) -> String {
    let re = regex_lite_connection(text);
    re.unwrap_or_else(|| text.to_owned())
}

/// 把 `ConnectionError: <底层描述>` 规整为 `ConnectionError: <transport>`（保留之后的重试后缀）。
fn regex_lite_connection(text: &str) -> Option<String> {
    let start = text.find("ConnectionError: ")? + "ConnectionError: ".len();
    let rest = &text[start..];
    let suffix = rest
        .find(", 3 秒后重试 ...")
        .or_else(|| rest.find(", 6 秒后重试 ..."))
        .map_or("", |i| &rest[i..]);
    Some(format!("{}<transport>{suffix}", &text[..start]))
}

pub fn compare_logs(name: &str, expected: &Value, actual: &[Value]) {
    let norm = |items: &[Value]| -> Vec<Value> {
        items
            .iter()
            .map(|item| json!([item[0], normalize_log(item[1].as_str().unwrap_or_default())]))
            .collect()
    };
    let expected = norm(expected.as_array().map_or(&[][..], Vec::as_slice));
    assert_eq!(norm(actual), expected, "场景 {name} 日志不一致");
}

/// 结果包装：`{"result": v}`。
pub fn result(value: Value) -> Value {
    Value::Object(Map::from_iter([("result".to_owned(), value)]))
}

/// 异常包装：`{"raises": type, "message": msg}`。
pub fn raises(kind: &str, message: &str) -> Value {
    json!({"raises": kind, "message": message})
}

/// bytes 结果编码（与导出脚本 `jsonable` 一致）。
pub fn bytes_value(bytes: &[u8]) -> Value {
    json!({"__bytes__": base64::engine::general_purpose::STANDARD.encode(bytes)})
}

/// 字符串字段。
pub fn opt_str(step: &Value, key: &str) -> Option<String> {
    step.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// 临时目录。
pub fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mp-notify-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
