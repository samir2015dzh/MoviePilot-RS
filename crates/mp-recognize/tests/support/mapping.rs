//! 共享关系的测试替身：按表应答的端口，以及按次序应答的本机中心服务。

#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use mp_recognize::mapping::client::{ConfigSource, MappingConfig};
use mp_recognize::mapping::{MappingKind, MediaMapping, MediaMappingPort, MediaMappingQuery};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// 查询的 JSON 形式（四个字段都写出）。
pub fn query_value(query: &MediaMappingQuery) -> Value {
    serde_json::from_str(&query.cache_key()).unwrap()
}

/// 由 JSON 构造查询。
pub fn query(value: &Value) -> MediaMappingQuery {
    MediaMappingQuery::new(
        value["media_source"].as_str().unwrap(),
        value["media_id"].as_str().unwrap(),
        value["type"].as_str().and_then(MappingKind::parse),
        value["season"].as_i64(),
    )
    .unwrap()
}

/// 表中的目标与查询合成关系；表里没有时为 `None`。
pub fn relation(table: &Value, query: &MediaMappingQuery) -> Option<MediaMapping> {
    let target = table
        .get(format!("{}:{}", query.media_source(), query.media_id()))
        .filter(|target| !target.is_null())?;
    MediaMapping::new(
        query.clone(),
        target["tmdb_id"].as_i64().unwrap(),
        MappingKind::parse(target["tmdb_type"].as_str().unwrap()).unwrap(),
        target["tmdb_season"].as_i64(),
    )
}

/// 按“来源:标识”应答并记录调用的端口。
#[derive(Debug, Default)]
pub struct TablePort {
    table: Value,
    calls: Mutex<Vec<Value>>,
}

impl TablePort {
    pub fn new(table: Value) -> Arc<Self> {
        Arc::new(Self {
            table,
            calls: Mutex::default(),
        })
    }

    /// 取出并清空已记录的调用。
    pub fn take(&self) -> Vec<Value> {
        std::mem::take(&mut self.calls.lock().unwrap())
    }

    fn record(&self, op: &str, mut value: Value) {
        value["op"] = json!(op);
        self.calls.lock().unwrap().push(value);
    }
}

impl MediaMappingPort for TablePort {
    fn query<'a>(
        &'a self,
        query: &'a MediaMappingQuery,
    ) -> mp_recognize::mapping::BoxFuture<'a, Option<MediaMapping>> {
        self.record("query", query_value(query));
        Box::pin(async move { relation(&self.table, query) })
    }

    fn share(&self, mapping: MediaMapping) {
        self.record("share", mapping.to_value());
    }
}

#[derive(Debug, Default)]
struct Script {
    replies: Vec<Value>,
    cursor: usize,
    log: Vec<Value>,
}

/// 本机中心服务：最后一个应答重复使用；`delay_ms` 延迟应答，`drop` 直接断开。
#[derive(Debug, Clone)]
pub struct MappingServer {
    pub url: String,
    script: Arc<Mutex<Script>>,
}

impl MappingServer {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            script: Arc::default(),
        };
        let script = Arc::clone(&server.script);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let script = Arc::clone(&script);
                tokio::spawn(async move {
                    let _ = serve(stream, &script).await;
                });
            }
        });
        server
    }

    /// 换上新的应答并清空记录。
    pub fn configure(&self, replies: Vec<Value>) {
        *self.script.lock().unwrap() = Script {
            replies,
            ..Script::default()
        };
    }

    /// 取出并清空收到的请求。
    pub fn take(&self) -> Vec<Value> {
        std::mem::take(&mut self.script.lock().unwrap().log)
    }

    /// 收到的请求数。
    pub fn received(&self) -> usize {
        self.script.lock().unwrap().log.len()
    }

    /// 指向本服务、开关打开的配置。
    pub fn config(&self) -> ConfigSource {
        let config = MappingConfig {
            server_host: self.url.clone(),
            enabled: true,
            proxy: None,
        };
        Arc::new(move || config.clone())
    }
}

async fn serve(mut stream: TcpStream, script: &Mutex<Script>) -> std::io::Result<()> {
    let mut data = Vec::new();
    let head_end = loop {
        if let Some(end) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        data.extend_from_slice(&buf[..n]);
    };
    let head = String::from_utf8(data[..head_end].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let mut request = lines.next().unwrap().split(' ');
    let (method, target) = (request.next().unwrap(), request.next().unwrap());
    let headers: Map<String, Value> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_lowercase(), json!(value.trim())))
        .collect();
    let length = headers
        .get("content-length")
        .and_then(|value| value.as_str()?.parse().ok())
        .unwrap_or(0);
    let mut body = data[head_end + 4..].to_vec();
    while body.len() < length {
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let headers: Map<String, Value> = headers
        .into_iter()
        .filter(|(name, _)| {
            !["host", "content-length", "accept-encoding", "connection"].contains(&name.as_str())
        })
        .collect();
    let body: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    let reply = {
        let mut script = script.lock().unwrap();
        script.log.push(json!({
            "method": method, "path": path, "query": query, "headers": headers, "body": body,
        }));
        let index = script.cursor.min(script.replies.len() - 1);
        script.cursor += 1;
        script.replies[index].clone()
    };
    if let Some(delay) = reply.get("delay_ms").and_then(Value::as_u64) {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    if reply.get("drop").is_some() {
        return Ok(());
    }
    let content = reply
        .get("text")
        .and_then(Value::as_str)
        .map_or_else(|| reply["json"].to_string(), str::to_owned);
    let extra: String = reply
        .get("headers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .fold(String::new(), |lines, (name, value)| {
            lines + name + ": " + value.as_str().unwrap() + "\r\n"
        });
    let head = format!(
        "HTTP/1.1 {} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
        reply["status"],
        content.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(content.as_bytes()).await?;
    stream.shutdown().await
}
