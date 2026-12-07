//! 出站 webhook（Python `app/application/webhook.py`、`app/adapters/network/webhook.py`、
//! `app/application/transfer/aiqueue.py` 的 `build_webhook_intent`）。
//!
//! 地址与密钥只从运行配置读取，不写入载荷、日志或错误信息。签名为
//! `HMAC-SHA256(secret, "{timestamp}.{body}")` 的十六进制摘要，放在
//! `X-MoviePilot-Signature: sha256=<hex>` 头里。请求体是
//! `json.dumps({event, delivery_id, occurred_at, data}, ensure_ascii=False, separators=(",", ":"), sort_keys=True)`
//! 的 UTF-8 字节，与 Python 逐字节一致，接收方用同一密钥可以校验两边发出的请求。

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_core::pyjson::{self, DumpOptions};
use mp_runtime::event::BoxFuture;
use serde_json::{Map, Value};
use sha2::Sha256;

use crate::model::{OutboxIntent, WEBHOOK_DELIVERY_TOPIC};

/// 单次请求超时（秒）。
pub const WEBHOOK_TIMEOUT_SECONDS: f64 = 10.0;
/// User-Agent。
pub const WEBHOOK_USER_AGENT: &str = "MoviePilot-Webhook/1";
/// 事件名请求头。
pub const HEADER_EVENT: &str = "X-MoviePilot-Event";
/// 投递 ID 请求头。
pub const HEADER_DELIVERY: &str = "X-MoviePilot-Delivery";
/// 时间戳请求头。
pub const HEADER_TIMESTAMP: &str = "X-MoviePilot-Timestamp";
/// 签名请求头。
pub const HEADER_SIGNATURE: &str = "X-MoviePilot-Signature";
/// 签名前缀。
pub const SIGNATURE_PREFIX: &str = "sha256=";
/// 整理失败事件名。
pub const WEBHOOK_EVENT_TRANSFER_FAILED: &str = "transfer.failed";
/// AI 队列入队事件名。
pub const WEBHOOK_EVENT_AI_QUEUE_ENQUEUED: &str = "transfer.ai_queue.enqueued";
/// AI 队列转人工事件名。
pub const WEBHOOK_EVENT_AI_QUEUE_MANUAL_REVIEW: &str = "transfer.ai_queue.manual_review";

/// 当前生效的 webhook 配置。
#[derive(Clone, PartialEq, Eq)]
pub struct WebhookConfig {
    /// 接收地址。
    pub url: String,
    /// 签名密钥；为空时不发送签名头。
    pub secret: Option<String>,
}

impl fmt::Debug for WebhookConfig {
    /// 不在调试输出中泄露地址与密钥。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WebhookConfig(url=***, secret=***)")
    }
}

impl WebhookConfig {
    /// 从配置读取（`TRANSFER_WEBHOOK_URL`、`TRANSFER_WEBHOOK_SECRET`，去首尾空白）；未配置地址时为 `None`。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Option<Self> {
        let url = settings
            .transfer_webhook_url
            .as_deref()
            .unwrap_or_default()
            .trim();
        if url.is_empty() {
            return None;
        }
        let secret = settings
            .transfer_webhook_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Some(Self {
            url: url.to_owned(),
            secret,
        })
    }
}

/// 计算签名头的值：`sha256=<hex>`。
#[must_use]
pub fn sign_webhook_body(secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC 接受任意长度的密钥"));
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    format!(
        "{SIGNATURE_PREFIX}{}",
        hex::encode(mac.finalize().into_bytes())
    )
}

/// Python `str(value)` 的常见情形（字符串、数字、布尔）。
fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        Value::Number(_) => pyjson::dumps_default(value),
        other => pyjson::dumps_default(other),
    }
}

/// Python `str(payload.get(key) or "")`。
fn field_text(payload: &Map<String, Value>, key: &str) -> String {
    payload
        .get(key)
        .filter(|v| mp_runtime::progress::truthy(v))
        .map(py_str)
        .unwrap_or_default()
}

/// 构造请求体与请求头（Python `build_webhook_request`），`now` 为 Unix 秒。
#[must_use]
pub fn build_webhook_request(
    payload: &Map<String, Value>,
    secret: Option<&str>,
    now: i64,
) -> (Vec<u8>, Vec<(String, String)>) {
    let event = field_text(payload, "event");
    let delivery_id = field_text(payload, "delivery_id");
    let data = payload
        .get("data")
        .filter(|v| mp_runtime::progress::truthy(v))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let mut body = Map::new();
    body.insert("event".into(), Value::String(event.clone()));
    body.insert("delivery_id".into(), Value::String(delivery_id.clone()));
    body.insert(
        "occurred_at".into(),
        payload.get("occurred_at").cloned().unwrap_or(Value::Null),
    );
    body.insert("data".into(), data);
    let body =
        pyjson::dumps(&Value::Object(body), &DumpOptions::SORTED_COMPACT_UNICODE).into_bytes();
    let timestamp = now.to_string();
    let mut headers = vec![
        (
            "Content-Type".to_owned(),
            "application/json; charset=utf-8".to_owned(),
        ),
        ("User-Agent".to_owned(), WEBHOOK_USER_AGENT.to_owned()),
        (HEADER_EVENT.to_owned(), event),
        (HEADER_DELIVERY.to_owned(), delivery_id),
        (HEADER_TIMESTAMP.to_owned(), timestamp.clone()),
    ];
    if let Some(secret) = secret.filter(|s| !s.is_empty()) {
        headers.push((
            HEADER_SIGNATURE.to_owned(),
            sign_webhook_body(secret, &timestamp, &body),
        ));
    }
    (body, headers)
}

/// 发送失败的原因：异常类型名（不含地址，Python `type(error).__name__`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError(pub String);

/// webhook 传输：POST 已签名的请求体，返回 HTTP 状态码。
pub trait WebhookTransport: Send + Sync {
    /// 发送一次请求。
    fn post<'a>(
        &'a self,
        url: &'a str,
        body: Vec<u8>,
        headers: Vec<(String, String)>,
    ) -> BoxFuture<'a, Result<u16, TransportError>>;
}

/// 投递失败（消息只含状态码或异常类型）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct WebhookDeliveryError(pub String);

/// 投递一条 webhook（Python `deliver_webhook`）：未配置地址时返回 `Ok(false)` 并丢弃。
///
/// # Errors
///
/// 网络错误返回 `webhook 投递失败：{类型名}`，非 2xx 返回 `webhook 接收方返回 HTTP {status}`。
pub async fn deliver_webhook(
    payload: &Map<String, Value>,
    config: Option<&WebhookConfig>,
    transport: &dyn WebhookTransport,
    now: i64,
) -> Result<bool, WebhookDeliveryError> {
    let Some(config) = config else {
        return Ok(false);
    };
    let (body, headers) = build_webhook_request(payload, config.secret.as_deref(), now);
    let status = transport
        .post(&config.url, body, headers)
        .await
        .map_err(|e| WebhookDeliveryError(format!("webhook 投递失败：{}", e.0)))?;
    if !(200..300).contains(&status) {
        return Err(WebhookDeliveryError(format!(
            "webhook 接收方返回 HTTP {status}"
        )));
    }
    Ok(true)
}

/// Python `utc_now_text`：固定宽度 UTC 时间文本（`isoformat(timespec="microseconds")`）。
#[must_use]
pub fn utc_now_text(now: Timestamp) -> String {
    let utc = now.to_zoned_datetime(TimeZone::UTC);
    format!(
        "{}.{:06}+00:00",
        utc.strftime("%Y-%m-%dT%H:%M:%S"),
        now.subsec_microsecond()
    )
}

/// 一条出站 webhook 投递意图（Python `build_webhook_intent`）：键 `webhook:{event_key}`。
#[must_use]
pub fn build_webhook_intent(
    event: &str,
    event_key: &str,
    data: Map<String, Value>,
    now: Timestamp,
) -> OutboxIntent {
    let mut payload = Map::new();
    payload.insert("event".into(), Value::String(event.into()));
    payload.insert("delivery_id".into(), Value::String(event_key.into()));
    payload.insert("occurred_at".into(), Value::String(utc_now_text(now)));
    payload.insert("data".into(), Value::Object(data));
    OutboxIntent::new(
        format!("webhook:{event_key}"),
        WEBHOOK_DELIVERY_TOPIC,
        payload,
    )
}

/// 基于 mp-http 的传输（Python `post_webhook`）：不跟随重定向，不使用任何代理，超时 10 秒。
#[derive(Debug, Clone, Default)]
pub struct HttpWebhookTransport;

fn error_type_name(error: &mp_http::HttpError) -> &'static str {
    match error {
        mp_http::HttpError::InvalidUrl(_) => "InvalidURL",
        mp_http::HttpError::InvalidHeader { .. } => "InvalidHeader",
        mp_http::HttpError::TooManyRedirects(_) => "TooManyRedirects",
        other => match other.kind() {
            mp_http::ErrorKind::Timeout => "Timeout",
            mp_http::ErrorKind::Connect | mp_http::ErrorKind::Protocol => "ConnectionError",
            mp_http::ErrorKind::Other => "RequestException",
        },
    }
}

impl WebhookTransport for HttpWebhookTransport {
    fn post<'a>(
        &'a self,
        url: &'a str,
        body: Vec<u8>,
        headers: Vec<(String, String)>,
    ) -> BoxFuture<'a, Result<u16, TransportError>> {
        Box::pin(async move {
            let client = mp_http::HttpClient::new(mp_http::ClientOptions {
                headers: Some(headers.into_iter().map(|(k, v)| (k, Some(v))).collect()),
                timeout: Some(Duration::from_secs_f64(WEBHOOK_TIMEOUT_SECONDS)),
                follow_redirects: false,
                trust_env: false,
                ..mp_http::ClientOptions::default()
            });
            let response = client
                .post(url, mp_http::Body::Bytes(body))
                .await
                .map_err(|e| TransportError(error_type_name(&e).to_owned()))?;
            Ok(response.status().as_u16())
        })
    }
}

/// 把传输包装成 `Arc`，便于在处理器间共享。
#[must_use]
pub fn shared_transport<T: WebhookTransport + 'static>(transport: T) -> Arc<dyn WebhookTransport> {
    Arc::new(transport)
}
