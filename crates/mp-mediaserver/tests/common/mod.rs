//! 契约回放公共设施：按录制顺序应答的模拟 Emby、请求比对与结果比对。
//!
//! 规范化（与导出脚本一致）：实际端口写回 `<port>`/`<closed_port>`；只比对录制的四个请求头
//! （`Host`、`Content-Type`、`Content-Length`、`X-Emby-Authorization`），查询串按原文比对。
//! 请求按全局顺序逐个比对（Python 与 Rust 都是串行发出请求，没有不确定的顺序）。

#![allow(dead_code, clippy::float_cmp)]

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use mp_mediaserver::{MediaServerField, MediaServerQueryOptions, MediaSource, StrOrInt};
use serde_json::Value;

/// 录制的请求头名。
pub const RECORDED_HEADERS: [&str; 4] = [
    "Host",
    "Content-Type",
    "Content-Length",
    "X-Emby-Authorization",
];

/// 读取契约文件。
pub fn load_contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/emby")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("读取 {} 失败：{e}", path.display()));
    serde_json::from_str(&text).expect("契约 JSON")
}

/// 收到的请求。
#[derive(Debug, Clone)]
pub struct Captured {
    method: String,
    path: String,
    query: Option<String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

struct Shared {
    port: u16,
    closed: u16,
    responses: Vec<Value>,
    captured: Mutex<Vec<Captured>>,
}

/// 模拟服务。
pub struct MockServer {
    /// 监听端口
    pub port: u16,
    /// 已关闭的端口（不可达场景）
    pub closed: u16,
    /// 占住关闭端口的套接字（只绑定、不监听）
    _closed_guard: tokio::net::TcpSocket,
    shared: Arc<Shared>,
    task: tokio::task::JoinHandle<()>,
}

impl fmt::Debug for MockServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockServer")
            .field("port", &self.port)
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

fn substitute_port(text: &str, port: u16, closed: u16) -> String {
    text.replace("<closed_port>", &closed.to_string())
        .replace("<port>", &port.to_string())
}

/// 与导出脚本 `_normalize` 一致：实际端口换回占位符。
pub fn normalize_text(text: &str, port: u16, closed: u16) -> String {
    text.replace(&format!("127.0.0.1:{closed}"), "127.0.0.1:<closed_port>")
        .replace(&format!("127.0.0.1:{port}"), "127.0.0.1:<port>")
}

/// 与导出脚本 `_normalize` 一致，作用于 JSON 值中的全部文本。
pub fn normalize_value(value: &Value, port: u16, closed: u16) -> Value {
    match value {
        Value::String(s) => Value::String(normalize_text(s, port, closed)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| normalize_value(v, port, closed))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), normalize_value(v, port, closed)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// 与导出脚本 `_substitute` 一致：占位符换成实际端口。
pub fn substitute_value(value: &Value, port: u16, closed: u16) -> Value {
    match value {
        Value::String(s) => Value::String(substitute_port(s, port, closed)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| substitute_value(v, port, closed))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), substitute_value(v, port, closed)))
                .collect(),
        ),
        other => other.clone(),
    }
}

async fn handle(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default()
        .to_vec();
    let headers = parts
        .headers
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_owned(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let index = {
        let mut captured = shared.captured.lock().unwrap();
        captured.push(Captured {
            method: parts.method.as_str().to_owned(),
            path: parts.uri.path().to_owned(),
            query: parts.uri.query().map(str::to_owned),
            headers,
            body,
        });
        captured.len() - 1
    };
    let Some(recorded) = shared.responses.get(index) else {
        return Response::builder()
            .status(StatusCode::IM_A_TEAPOT)
            .body(Body::from("未录制的请求"))
            .unwrap();
    };
    let status =
        StatusCode::from_u16(u16::try_from(recorded["status"].as_u64().unwrap()).unwrap()).unwrap();
    let mut response = Response::builder().status(status);
    for pair in recorded["headers"].as_array().unwrap() {
        let name = pair[0].as_str().unwrap();
        let value = substitute_port(pair[1].as_str().unwrap(), shared.port, shared.closed);
        response = response.header(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(&value).unwrap(),
        );
    }
    let body = recorded["body"].as_str().unwrap_or_default().to_owned();
    response.body(Body::from(body)).unwrap()
}

impl MockServer {
    /// 启动模拟服务，按顺序以录制的应答回复。
    pub async fn start(exchanges: &[Value]) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // 关闭端口：只绑定、不监听，连接照样被拒绝；套接字随模拟服务存活，
        // 这个号既不会和模拟服务端口相同，系统自动分配端口时也会跳过它。
        // 设 SO_REUSEADDR 是为了能用上残留 TIME_WAIT 连接的号，否则测试多时可能分不到端口。
        let closed_guard = tokio::net::TcpSocket::new_v4().unwrap();
        closed_guard.set_reuseaddr(true).unwrap();
        closed_guard.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed = closed_guard.local_addr().unwrap().port();
        assert_ne!(closed, port, "关闭端口不能与模拟服务端口相同");
        let shared = Arc::new(Shared {
            port,
            closed,
            responses: exchanges.iter().map(|e| e["response"].clone()).collect(),
            captured: Mutex::new(Vec::new()),
        });
        let app = Router::new()
            .fallback(handle)
            .with_state(Arc::clone(&shared));
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            port,
            closed,
            _closed_guard: closed_guard,
            shared,
            task,
        }
    }

    /// 占位符换成实际端口。
    pub fn substitute(&self, value: &Value) -> Value {
        substitute_value(value, self.port, self.closed)
    }

    /// 实际端口换回占位符。
    pub fn normalize(&self, value: &Value) -> Value {
        normalize_value(value, self.port, self.closed)
    }

    /// 比对收到的请求与录制的请求。
    pub fn assert_requests(&self, scenario: &str, exchanges: &[Value]) {
        let captured = self.shared.captured.lock().unwrap().clone();
        let mut problems = Vec::new();
        for (index, request) in captured.iter().enumerate() {
            let Some(expected) = exchanges.get(index) else {
                problems.push(format!(
                    "#{index} 多出的请求：{} {}",
                    request.method, request.path
                ));
                continue;
            };
            let expected = &expected["request"];
            let actual = self.request_value(request);
            if actual != *expected {
                problems.push(format!(
                    "#{index} 请求不一致：\n  期望 {expected}\n  实际 {actual}"
                ));
            }
        }
        for (index, expected) in exchanges.iter().enumerate().skip(captured.len()) {
            problems.push(format!(
                "#{index} 缺少请求：{} {}",
                expected["request"]["method"], expected["request"]["path"]
            ));
        }
        assert!(
            problems.is_empty(),
            "场景 {scenario} 请求不一致：\n{}",
            problems.join("\n")
        );
    }

    fn request_value(&self, request: &Captured) -> Value {
        let header = |name: &str| {
            request
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };
        let mut headers = serde_json::Map::new();
        for name in RECORDED_HEADERS {
            if let Some(value) = header(name) {
                headers.insert(
                    name.to_owned(),
                    Value::String(normalize_text(&value, self.port, self.closed)),
                );
            }
        }
        serde_json::json!({
            "method": request.method,
            "path": request.path,
            "query": request.query.clone().unwrap_or_default(),
            "headers": headers,
            "body": normalize_text(&String::from_utf8_lossy(&request.body), self.port, self.closed),
        })
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 结果比对：数值按值相等（Python 的 `1 == 1.0`），对象忽略键序。
pub fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(x), Some(y)) => x == y,
            _ => x == y,
        },
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| json_equal(a, b))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| json_equal(v, w)))
        }
        _ => a == b,
    }
}

/// 比对结果，失败时给出场景与步骤。
pub fn assert_result(scenario: &str, step: usize, call: &str, actual: &Value, expected: &Value) {
    assert!(
        json_equal(actual, expected),
        "场景 {scenario} 第 {step} 步 {call} 结果不一致：\n  期望 {expected}\n  实际 {actual}"
    );
}

/// 场景参数中的查询投影：缺省为 `None`，`{"fields": null}` 为不投影，列表为只取这些内容组。
pub fn query_arg(args: &serde_json::Map<String, Value>) -> Option<MediaServerQueryOptions> {
    let spec = args.get("query")?;
    match spec.get("fields") {
        Some(Value::Array(fields)) => {
            Some(MediaServerQueryOptions::with_only(fields.iter().map(|f| {
                MediaServerField::from_value(f.as_str().unwrap()).unwrap()
            })))
        }
        _ => Some(MediaServerQueryOptions { fields: None }),
    }
}

/// 文本或整数参数。
pub fn str_or_int(value: Option<&Value>) -> Option<StrOrInt> {
    match value? {
        Value::String(s) => Some(StrOrInt::Str(s.clone())),
        Value::Number(n) => Some(StrOrInt::Int(n.as_i64().unwrap())),
        _ => None,
    }
}

/// 文本参数。
pub fn opt_str<'a>(args: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// 媒体来源参数（规范值）。
pub fn source_arg(args: &serde_json::Map<String, Value>) -> Option<MediaSource> {
    opt_str(args, "media_source").and_then(MediaSource::normalize)
}

/// 序列化为 JSON 值。
pub fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap()
}

/// `{"status", "url", "body"}`（导出脚本对 `requests.Response` 的记录形式）。
pub fn response_value(response: Option<&mp_http::Response>) -> Value {
    response.map_or(Value::Null, |r| {
        serde_json::json!({
            "status": r.status().as_u16(),
            "url": r.url().to_string(),
            "body": r.text(),
        })
    })
}
