//! 与辅助进程的一条连接：逐行 JSON，双向请求（协议见 `helper/_sitebridge_rpc.py`）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use data_encoding::BASE64;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Mutex, oneshot, watch};

use crate::error::BridgeError;
use crate::host::{HelperLogLevel, HostError, HostErrorKind, HostServices, HttpRequest};

type Pending = StdMutex<HashMap<String, oneshot::Sender<Result<Value, BridgeError>>>>;

/// 一条连接。读任务随连接存活，连接断开后所有等待中的调用返回 [`BridgeError::Closed`]。
pub(crate) struct Conn {
    writer: Mutex<OwnedWriteHalf>,
    pending: Pending,
    next_id: AtomicU64,
    closed: AtomicBool,
    closed_tx: watch::Sender<bool>,
    hello: watch::Sender<Option<Value>>,
}

impl Conn {
    /// 接管已连上的 socket，启动读任务。
    pub(crate) fn start(stream: UnixStream, host: Arc<dyn HostServices>) -> Arc<Self> {
        let (read, write) = stream.into_split();
        let conn = Arc::new(Self {
            writer: Mutex::new(write),
            pending: StdMutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            closed_tx: watch::channel(false).0,
            hello: watch::channel(None).0,
        });
        tokio::spawn(read_loop(Arc::clone(&conn), read, host));
        conn
    }

    /// 连接是否已断开。
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// 订阅断开事件。
    pub(crate) fn closed_watch(&self) -> watch::Receiver<bool> {
        self.closed_tx.subscribe()
    }

    /// 辅助进程启动时发来的 `hello`（含 `pid`、`python`、`protocol`）。
    pub(crate) fn hello(&self) -> Option<Value> {
        self.hello.borrow().clone()
    }

    async fn write(&self, message: &Value) -> Result<(), BridgeError> {
        let mut line = serde_json::to_vec(message)
            .map_err(|e| BridgeError::Protocol(format!("消息无法编码：{e}")))?;
        line.push(b'\n');
        let mut writer = self.writer.lock().await;
        writer
            .write_all(&line)
            .await
            .map_err(|_| BridgeError::Closed)?;
        writer.flush().await.map_err(|_| BridgeError::Closed)
    }

    /// 调用辅助进程方法并等待结果。
    pub(crate) async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, BridgeError> {
        if self.is_closed() {
            return Err(BridgeError::Closed);
        }
        let id = format!("r{}", self.next_id.fetch_add(1, Ordering::SeqCst));
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone(), tx);
        let sent = self
            .write(&json!({"id": id, "method": method, "params": params}))
            .await;
        if let Err(error) = sent {
            self.forget(&id);
            return Err(error);
        }
        if let Ok(reply) = tokio::time::timeout(timeout, rx).await {
            reply.unwrap_or(Err(BridgeError::Closed))
        } else {
            self.forget(&id);
            Err(BridgeError::Timeout(method.to_owned()))
        }
    }

    fn forget(&self, id: &str) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.closed_tx.send_replace(true);
    }
}

async fn read_loop(conn: Arc<Conn>, read: OwnedReadHalf, host: Arc<dyn HostServices>) {
    let mut lines = BufReader::new(read).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(Value::Object(message)) = serde_json::from_str::<Value>(&line) else {
            tracing::warn!(target: "sitebridge", "辅助进程发来无法解析的消息，已忽略");
            continue;
        };
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            let method = method.to_owned();
            let id = message.get("id").cloned().filter(|id| !id.is_null());
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            match id {
                Some(id) => {
                    let conn = Arc::clone(&conn);
                    let host = Arc::clone(&host);
                    tokio::spawn(async move {
                        let reply = match handle_callback(host.as_ref(), &method, &params).await {
                            Ok(result) => json!({"id": id, "result": result}),
                            Err(error) => json!({"id": id, "error": {
                                "type": error.kind.as_str(), "message": error.message,
                            }}),
                        };
                        let _ = conn.write(&reply).await;
                    });
                }
                None => handle_notification(&conn, host.as_ref(), &method, &params),
            }
            continue;
        }
        let Some(id) = message.get("id").and_then(Value::as_str) else {
            continue;
        };
        let waiter = conn
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        if let Some(waiter) = waiter {
            let outcome = match message.get("error") {
                Some(error) if !error.is_null() => Err(BridgeError::Remote {
                    kind: error
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("Exception")
                        .to_owned(),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                }),
                _ => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = waiter.send(outcome);
        }
    }
    conn.mark_closed();
}

fn handle_notification(conn: &Conn, host: &dyn HostServices, method: &str, params: &Value) {
    match method {
        "log" => host.log(
            HelperLogLevel::parse(params.get("level").and_then(Value::as_str).unwrap_or("")),
            params.get("message").and_then(Value::as_str).unwrap_or(""),
        ),
        "hello" => {
            conn.hello.send_replace(Some(params.clone()));
        }
        _ => tracing::debug!(target: "sitebridge", "忽略辅助进程通知 {method}"),
    }
}

fn bad_params(what: &str) -> HostError {
    HostError::new(HostErrorKind::Other, format!("回调参数缺少 {what}"))
}

async fn handle_callback(
    host: &dyn HostServices,
    method: &str,
    params: &Value,
) -> Result<Value, HostError> {
    match method {
        "config.get" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| bad_params("name"))?;
            Ok(match host.config(name) {
                Some(value) => json!({"found": true, "value": value}),
                None => json!({"found": false}),
            })
        }
        "site_oper.call" => {
            let name = params
                .get("method")
                .and_then(Value::as_str)
                .ok_or_else(|| bad_params("method"))?;
            let args = params
                .get("args")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let kwargs = params
                .get("kwargs")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let reply = host.site_oper(name, &args, &kwargs).await;
            if let Err(error) = &reply
                && error.kind == HostErrorKind::Unsupported
            {
                tracing::warn!(target: "sitebridge", "站点资源扩展调用了主进程未实现的 SiteOper.{name}");
            }
            reply.map(|reply| reply.to_json())
        }
        "http.request" => {
            let request = http_request(params)?;
            let response = host.http(request).await?;
            let mut object = Map::new();
            object.insert("status".into(), json!(response.status));
            object.insert("reason".into(), json!(response.reason));
            object.insert("url".into(), json!(response.url));
            object.insert(
                "headers".into(),
                Value::Array(
                    response
                        .headers
                        .into_iter()
                        .map(|(k, v)| json!([k, v]))
                        .collect(),
                ),
            );
            object.insert("body_b64".into(), json!(BASE64.encode(&response.body)));
            object.insert(
                "elapsed_ms".into(),
                json!(u64::try_from(response.elapsed.as_millis()).unwrap_or(u64::MAX)),
            );
            Ok(Value::Object(object))
        }
        _ => Err(HostError::unsupported(&format!("回调 {method}"))),
    }
}

fn http_request(params: &Value) -> Result<HttpRequest, HostError> {
    let text = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| bad_params(key))
    };
    let headers = params
        .get("headers")
        .and_then(Value::as_array)
        .map(|pairs| {
            pairs
                .iter()
                .filter_map(|pair| {
                    let pair = pair.as_array()?;
                    Some((
                        pair.first()?.as_str()?.to_owned(),
                        pair.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let body =
        match params.get("body_b64").and_then(Value::as_str) {
            Some(encoded) => Some(BASE64.decode(encoded.as_bytes()).map_err(|e| {
                HostError::new(HostErrorKind::Other, format!("请求体编码无效：{e}"))
            })?),
            None => None,
        };
    let timeout = params
        .get("timeout")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite() && *t > 0.0)
        .map(Duration::from_secs_f64);
    Ok(HttpRequest {
        method: text("method")?,
        url: text("url")?,
        headers,
        body,
        timeout,
        proxies: params.get("proxies").cloned().unwrap_or(Value::Null),
        verify: params.get("verify").cloned().unwrap_or(Value::Bool(false)),
        allow_redirects: params
            .get("allow_redirects")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    })
}
