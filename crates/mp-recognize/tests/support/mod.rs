//! 契约回放用的本地 mock：HTTP CONNECT 代理 + 自签证书终止 TLS，按场景脚本返回响应并记录请求。
//!
//! 与 `scripts/export_recognition_contract.py` 中的 Python mock 行为一致（复制自 mp-media 的测试 mock，
//! 断连改为按主机计数）：每个响应都带 `Connection: close`；`drop_hosts` 指定主机的前 N 个 CONNECT
//! 在读到 `ClientHello` 后直接断开（TLS 握手失败）；未匹配的请求返回 `{"code":404,"msg":"not_found"}`
//! 并记为未匹配。刮削契约另用到图片响应（`image` 为 [`MockProxy::set_images`] 登记的素材名）与额外记录的请求头
//! （[`MockProxy::record_extra_headers`]，默认不记录，其他契约不受影响）。

#![allow(dead_code)]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const RECORDED_HEADERS: [&str; 4] = [
    "user-agent",
    "content-type",
    "accept",
    "x-moviepilot-user-uid",
];

#[derive(Default)]
struct State {
    routes: Vec<Value>,
    cursor: Vec<usize>,
    drop_hosts: HashMap<String, u64>,
    log: Vec<Value>,
    unmatched: Vec<String>,
    extra_headers: Vec<String>,
    images: HashMap<String, Vec<u8>>,
}

/// 脚本化 mock 代理。
#[derive(Clone)]
pub struct MockProxy {
    /// 代理端口
    pub port: u16,
    state: Arc<Mutex<State>>,
    materials: Arc<Map<String, Value>>,
}

impl MockProxy {
    /// 启动 mock；`materials` 为 `组/名称` → JSON 的素材表。
    pub async fn start(materials: Map<String, Value>) -> Self {
        let certified = rcgen::generate_simple_self_signed(vec![
            "api.themoviedb.org".to_owned(),
            "webservice.fanart.tv".to_owned(),
            "tmdb.example.org".to_owned(),
            "frodo.douban.com".to_owned(),
            "api.douban.com".to_owned(),
            "movie.douban.com".to_owned(),
            "mp-server.example".to_owned(),
            "share.example".to_owned(),
            "image.tmdb.org".to_owned(),
            "assets.fanart.tv".to_owned(),
            "img1.doubanio.com".to_owned(),
            "img9.doubanio.com".to_owned(),
        ])
        .unwrap();
        let key =
            rustls::pki_types::PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into());
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certified.cert.der().clone()], key)
            .unwrap();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let proxy = Self {
            port,
            state: Arc::new(Mutex::new(State::default())),
            materials: Arc::new(materials),
        };
        let server = proxy.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let server = server.clone();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let _ = server.handle(stream, acceptor).await;
                });
            }
        });
        proxy
    }

    /// 代理地址。
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// 换上新场景的路由与按主机的断连预算，清空记录。
    pub fn configure(&self, routes: &[Value], drop_hosts: Option<&Value>) {
        let mut state = self.state.lock().unwrap();
        state.routes = routes.to_vec();
        state.cursor = vec![0; routes.len()];
        state.drop_hosts = drop_hosts
            .and_then(Value::as_object)
            .map(|hosts| {
                hosts
                    .iter()
                    .map(|(host, count)| (host.clone(), count.as_u64().unwrap()))
                    .collect()
            })
            .unwrap_or_default();
        state.log.clear();
        state.unmatched.clear();
    }

    /// 登记图片素材（名称 → 字节），供响应中的 `image` 引用。
    pub fn set_images(&self, images: HashMap<String, Vec<u8>>) {
        self.state.lock().unwrap().images = images;
    }

    /// 除默认请求头外还要记录的请求头（小写）。
    pub fn record_extra_headers(&self, names: &[&str]) {
        self.state.lock().unwrap().extra_headers = names.iter().map(|n| (*n).to_owned()).collect();
    }

    /// 已记录的请求与未匹配请求。
    pub fn take(&self) -> (Vec<Value>, Vec<String>) {
        let state = self.state.lock().unwrap();
        (state.log.clone(), state.unmatched.clone())
    }

    async fn handle(
        &self,
        mut stream: TcpStream,
        acceptor: tokio_rustls::TlsAcceptor,
    ) -> std::io::Result<()> {
        let Some((head, _)) = read_head(&mut stream).await? else {
            return Ok(());
        };
        let target = head
            .split("\r\n")
            .next()
            .and_then(|line| line.split(' ').nth(1))
            .unwrap_or("")
            .to_owned();
        let drop = {
            let mut state = self.state.lock().unwrap();
            let host = target
                .rsplit_once(':')
                .map_or(target.as_str(), |(host, _)| host);
            let budget = state.drop_hosts.get(host).copied().unwrap_or(0);
            let drop = budget > 0;
            if drop {
                state.drop_hosts.insert(host.to_owned(), budget - 1);
                state.log.push(json!({"connect": target, "dropped": true}));
            }
            drop
        };
        stream
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .await?;
        if drop {
            let mut hello = [0u8; 4096];
            let _ = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut hello)).await;
            return Ok(());
        }
        let mut tls = acceptor.accept(stream).await?;
        let Some((head, mut body)) = read_head(&mut tls).await? else {
            return Ok(());
        };
        let mut lines = head.split("\r\n");
        let request_line = lines.next().unwrap_or("");
        let mut parts = request_line.splitn(3, ' ');
        let method = parts.next().unwrap_or("").to_owned();
        let raw_target = parts.next().unwrap_or("").to_owned();
        let mut headers: Vec<(String, String)> = Vec::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_lowercase(), value.trim().to_owned()));
            }
        }
        let length: usize = headers
            .iter()
            .find(|(name, _)| name == "content-length")
            .and_then(|(_, value)| value.parse().ok())
            .unwrap_or(0);
        while body.len() < length {
            let mut buf = [0u8; 4096];
            let n = tls.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
        }
        let (path, query) = match raw_target.split_once('?') {
            Some((path, query)) => (path.to_owned(), Value::String(query.to_owned())),
            None => (raw_target.clone(), Value::Null),
        };
        let mut recorded = Map::new();
        let extra = self.state.lock().unwrap().extra_headers.clone();
        for name in RECORDED_HEADERS
            .iter()
            .copied()
            .chain(extra.iter().map(String::as_str))
        {
            if let Some((_, value)) = headers.iter().find(|(key, _)| key == name) {
                recorded.insert(name.to_owned(), Value::String(value.clone()));
            }
        }
        let mut entry = Map::new();
        entry.insert("connect".into(), Value::String(target.clone()));
        entry.insert("method".into(), Value::String(method));
        entry.insert("path".into(), Value::String(path.clone()));
        entry.insert("query".into(), query.clone());
        entry.insert("headers".into(), Value::Object(recorded));
        if !body.is_empty() {
            entry.insert(
                "body".into(),
                Value::String(String::from_utf8_lossy(&body).into_owned()),
            );
        }
        let response = self.route(&target, &path, query.as_str().unwrap_or(""), &mut entry);
        self.state.lock().unwrap().log.push(Value::Object(entry));
        let bytes = self.render(&response);
        tls.write_all(&bytes).await?;
        let _ = tls.shutdown().await;
        Ok(())
    }

    fn route(
        &self,
        target: &str,
        path: &str,
        query: &str,
        entry: &mut Map<String, Value>,
    ) -> Value {
        let params = parse_query(query);
        let mut state = self.state.lock().unwrap();
        for index in 0..state.routes.len() {
            let route = &state.routes[index];
            if let Some(host) = route.get("host").and_then(Value::as_str)
                && !target.starts_with(&format!("{host}:"))
            {
                continue;
            }
            if route["path"].as_str() != Some(path) {
                continue;
            }
            let wanted = route.get("params").and_then(Value::as_object);
            if wanted.is_some_and(|wanted| {
                wanted.iter().any(|(key, value)| {
                    params
                        .iter()
                        .find(|(k, _)| k == key)
                        .map(|(_, v)| v.as_str())
                        != value.as_str()
                })
            }) {
                continue;
            }
            let responses = route["responses"].as_array().unwrap().clone();
            let position = state.cursor[index].min(responses.len() - 1);
            state.cursor[index] += 1;
            entry.insert("route".into(), Value::from(index));
            entry.insert("response".into(), Value::from(position));
            return responses[position].clone();
        }
        state.unmatched.push(format!("{target} {path}?{query}"));
        entry.insert("route".into(), Value::Null);
        json!({"status": 404, "json": {"code": 404, "msg": "not_found"}})
    }

    fn render(&self, spec: &Value) -> Vec<u8> {
        let status = spec.get("status").and_then(Value::as_u64).unwrap_or(200);
        let (body, content_type) = if let Some(name) = spec.get("material").and_then(Value::as_str)
        {
            let material = self
                .materials
                .get(name)
                .unwrap_or_else(|| panic!("缺少素材 {name}"));
            (
                serde_json::to_vec(material).unwrap(),
                "application/json;charset=utf-8".to_owned(),
            )
        } else if let Some(name) = spec.get("image").and_then(Value::as_str) {
            let image = self
                .state
                .lock()
                .unwrap()
                .images
                .get(name)
                .unwrap_or_else(|| panic!("缺少图片素材 {name}"))
                .clone();
            (
                image,
                spec.get("content_type")
                    .and_then(Value::as_str)
                    .unwrap_or("image/jpeg")
                    .to_owned(),
            )
        } else if let Some(json) = spec.get("json") {
            (
                serde_json::to_vec(json).unwrap(),
                "application/json;charset=utf-8".to_owned(),
            )
        } else {
            (
                spec.get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .as_bytes()
                    .to_vec(),
                spec.get("content_type")
                    .and_then(Value::as_str)
                    .unwrap_or("text/plain; charset=utf-8")
                    .to_owned(),
            )
        };
        let reason = match status {
            200 => "OK",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            502 => "Bad Gateway",
            503 => "Service Unavailable",
            _ => "Status",
        };
        let mut head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        if let Some(headers) = spec.get("headers").and_then(Value::as_object) {
            for (name, value) in headers {
                let value = match value {
                    Value::Object(relative) => {
                        let offset = relative["relative"].as_i64().unwrap();
                        (jiff::Timestamp::now().as_second() + offset).to_string()
                    }
                    other => other.as_str().unwrap().to_owned(),
                };
                let _ = write!(head, "{name}: {value}\r\n");
            }
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(&body);
        bytes
    }
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect()
}

/// `urllib.parse.unquote_plus` 的简化实现（`+` 为空格，`%XX` 按 UTF-8 解码）。
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => out.push(b' '),
            b'%' if index + 2 < bytes.len() => {
                match u8::from_str_radix(&text[index + 1..index + 3], 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            byte => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 只留下与传输无关的字段，用于请求头已由其他契约覆盖的比较。
pub fn briefs(log: &[Value]) -> Vec<Value> {
    log.iter()
        .map(|entry| {
            if entry.get("dropped").is_some() {
                return entry.clone();
            }
            let fields = ["connect", "method", "path", "query", "route", "response"];
            Value::Object(
                fields
                    .iter()
                    .map(|key| {
                        let value = entry.get(*key).cloned().unwrap_or(Value::Null);
                        ((*key).to_owned(), value)
                    })
                    .collect(),
            )
        })
        .collect()
}

/// 并发请求的先后不确定，按内容排序后比较。
pub fn sort_briefs(requests: &mut [Value]) {
    requests.sort_by_cached_key(|entry| {
        ["connect", "method", "path", "query", "response"]
            .map(|key| entry.get(key).map(Value::to_string).unwrap_or_default())
    });
}

async fn read_head<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> std::io::Result<Option<(String, Vec<u8>)>> {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(position) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..position]).into_owned();
            let rest = data[position + 4..].to_vec();
            return Ok(Some((head, rest)));
        }
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok(None);
        }
        data.extend_from_slice(&buf[..n]);
    }
}
