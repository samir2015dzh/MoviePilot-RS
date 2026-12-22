//! 图片代理测试的公共部分：契约读取、固定解析结果、脚本化传输与临时目录。

#![allow(dead_code)]

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mp_http::ErrorKind;
use mp_image::ImageConfig;
use mp_image::dns::{BoxFuture, Resolver};
use mp_image::transport::{Transport, TransportError, TransportRequest, TransportResponse};
use serde_json::Value;

pub fn contract(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/image")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

pub fn list(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

pub fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

pub fn strings(value: &Value) -> Vec<String> {
    list(value).iter().map(|v| text(v).to_owned()).collect()
}

pub fn decode(value: &Value) -> Vec<u8> {
    STANDARD.decode(text(value)).unwrap()
}

/// 按契约记录的改法生成图片变体。
pub fn mutate(content: &[u8], change: &Value) -> Vec<u8> {
    let index = |v: &Value| usize::try_from(v.as_u64().unwrap()).unwrap();
    let mut out = content.to_vec();
    if change["cut"].is_u64() {
        out.truncate(index(&change["cut"]));
    } else if change["at"].is_u64() {
        out[index(&change["at"])] = u8::try_from(change["byte"].as_u64().unwrap()).unwrap();
    } else {
        out.extend(decode(&change["append"]));
    }
    out
}

/// 一个样本的内容。
pub fn sample(name: &str) -> Vec<u8> {
    let document = contract("formats");
    let found = list(&document["samples"])
        .iter()
        .find(|s| s["name"] == name)
        .unwrap();
    decode(&found["content"])
}

pub fn config() -> ImageConfig {
    ImageConfig {
        user_agent: "synthetic-agent".to_owned(),
        ..ImageConfig::default()
    }
}

/// 固定的解析结果，并记录解析次数。
#[derive(Debug, Default)]
pub struct Lookup {
    hosts: HashMap<String, Vec<IpAddr>>,
    pub calls: Mutex<Vec<String>>,
}

impl Lookup {
    pub fn new(dns: &Value) -> Self {
        let hosts = dns
            .as_object()
            .unwrap()
            .iter()
            .map(|(host, ips)| {
                let ips = strings(ips).iter().map(|ip| ip.parse().unwrap()).collect();
                (host.clone(), ips)
            })
            .collect();
        Self {
            hosts,
            calls: Mutex::default(),
        }
    }

    pub fn with(mut self, host: &str, ip: &str) -> Self {
        self.hosts
            .entry(host.to_owned())
            .or_default()
            .push(ip.parse().unwrap());
        self
    }
}

impl Resolver for Lookup {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Vec<IpAddr>> {
        self.calls.lock().unwrap().push(host.to_owned());
        let found = self.hosts.get(host).cloned().unwrap_or_default();
        Box::pin(async move { found })
    }
}

/// 只计数的传输：可让某个地址重定向，其余返回 404。
#[derive(Clone, Default)]
pub struct Refused {
    count: Arc<Mutex<usize>>,
    redirect: Option<(String, String)>,
}

impl Refused {
    pub fn redirecting(from: &str, to: &str) -> Self {
        Self {
            count: Arc::default(),
            redirect: Some((from.to_owned(), to.to_owned())),
        }
    }

    pub fn count(&self) -> usize {
        *self.count.lock().unwrap()
    }
}

impl Transport for Refused {
    fn get(
        &self,
        request: TransportRequest,
    ) -> BoxFuture<'_, Result<TransportResponse, TransportError>> {
        *self.count.lock().unwrap() += 1;
        let location = self
            .redirect
            .as_ref()
            .filter(|(from, _)| from == request.url.as_str())
            .map(|(_, to)| to.clone());
        Box::pin(async move {
            Ok(TransportResponse {
                status: if location.is_some() { 302 } else { 404 },
                location,
                ..TransportResponse::default()
            })
        })
    }
}

/// 记录请求并按地址依次应答的传输；`None` 表示网络错误。
#[derive(Clone, Default)]
pub struct Script {
    pub requests: Arc<Mutex<Vec<TransportRequest>>>,
    replies: Arc<Mutex<HashMap<String, Vec<Option<TransportResponse>>>>>,
}

impl Script {
    /// 追加一条应答；最后一条会重复使用。
    pub fn on(self, url: &str, reply: Option<TransportResponse>) -> Self {
        self.replies
            .lock()
            .unwrap()
            .entry(url.to_owned())
            .or_default()
            .push(reply);
        self
    }

    pub fn urls(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests.iter().map(|r| r.url.to_string()).collect()
    }
}

impl Transport for Script {
    fn get(
        &self,
        request: TransportRequest,
    ) -> BoxFuture<'_, Result<TransportResponse, TransportError>> {
        let reply = match self.replies.lock().unwrap().get_mut(request.url.as_str()) {
            Some(queue) if queue.len() > 1 => queue.remove(0),
            Some(queue) => queue[0].clone(),
            None => Some(status(404)),
        };
        self.requests.lock().unwrap().push(request);
        Box::pin(async move { reply.ok_or(TransportError::Network(ErrorKind::Connect)) })
    }
}

pub fn status(status: u16) -> TransportResponse {
    TransportResponse {
        status,
        ..TransportResponse::default()
    }
}

pub fn found(body: Vec<u8>) -> TransportResponse {
    TransportResponse {
        body,
        ..status(200)
    }
}

pub fn moved(location: &str) -> TransportResponse {
    TransportResponse {
        location: Some(location.to_owned()),
        ..status(302)
    }
}

/// 临时目录（删除时清理）。
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("mp-image-{}-{id}", std::process::id()));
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
