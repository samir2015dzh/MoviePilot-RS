//! 按请求修改任务的模拟 qBittorrent WebUI，行为与 `scripts/export_download_tag_contract.py` 的 `Mock` 相同。

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use mp_downloader::qbittorrent::{ClientDeps, Qbittorrent};
use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;

/// 全部下载器共用的请求记录。
pub type Log = Arc<Mutex<Vec<Value>>>;
type Hook = Box<dyn FnOnce(&mut Qb) + Send>;

/// 一个下载器的状态。
#[derive(Default)]
pub struct Qb {
    pub torrents: Vec<Value>,
    pub tags: BTreeSet<String>,
    pub categories: Vec<String>,
    /// 按路径给出的失败：路径、剩余次数、状态码。
    pub fail: Vec<(String, u64, u16)>,
    /// 应答之前执行一次，用来模拟用户同时在改。
    pub before: Vec<(String, Hook)>,
    pub rid: i64,
    pub removed: Vec<String>,
    pub full: bool,
}

fn split(tags: &str) -> Vec<String> {
    tags.split(',')
        .map(|tag| tag.trim().to_owned())
        .filter(|tag| !tag.is_empty())
        .collect()
}

fn tags_of(torrent: &Value) -> Vec<String> {
    split(torrent["tags"].as_str().unwrap_or_default())
}

impl Qb {
    pub fn torrent(&mut self, hash: &str) -> &mut Value {
        let found = self.torrents.iter_mut().find(|item| item["hash"] == hash);
        found.expect("任务")
    }

    /// 用户删除任务。
    pub fn remove(&mut self, hash: &str) {
        self.torrents.retain(|item| item["hash"] != hash);
        self.removed.push(hash.to_owned());
    }

    /// 下载器重启，增量同步从头开始。
    pub fn restart(&mut self) {
        (self.full, self.rid) = (true, 0);
        self.removed.clear();
    }

    /// 与契约里 `final.clients` 的一项同形。
    pub fn state(&self) -> Value {
        let torrents: Vec<Value> = self
            .torrents
            .iter()
            .map(|item| {
                json!({"hash": item["hash"], "tags": item["tags"], "category": item["category"]})
            })
            .collect();
        json!({"torrents": torrents, "tags": self.tags, "categories": self.categories})
    }

    fn chosen<'a>(&'a mut self, form: &Map<String, Value>) -> impl Iterator<Item = &'a mut Value> {
        let hashes = form.get("hashes").and_then(Value::as_str);
        let wanted: Option<Vec<String>> =
            hashes.map(|hashes| hashes.split('|').map(str::to_owned).collect());
        self.torrents.iter_mut().filter(move |item| {
            wanted
                .as_ref()
                .is_none_or(|wanted| wanted.iter().any(|hash| item["hash"] == hash.as_str()))
        })
    }

    fn answer(&mut self, path: &str, form: &Map<String, Value>) -> (u16, Value) {
        if let Some(index) = self.before.iter().position(|(known, _)| known == path) {
            let (_, hook) = self.before.remove(index);
            hook(self);
        }
        let failure = self
            .fail
            .iter_mut()
            .find(|(known, times, _)| known == path && *times > 0);
        if let Some((_, times, status)) = failure {
            *times -= 1;
            return (*status, json!("scripted failure"));
        }
        let text = |key: &str| form.get(key).and_then(Value::as_str).unwrap_or_default();
        let tags = split(text("tags"));
        let done = (200, json!(""));
        match path {
            "torrents/info" => {
                let found = self.chosen(form).map(|item| {
                    let mut item = item.clone();
                    item.as_object_mut().expect("任务").shift_remove("trackers");
                    item
                });
                (200, found.collect())
            }
            "torrents/tags" => (200, json!(self.tags)),
            "torrents/trackers" => self
                .torrents
                .iter()
                .find(|item| item["hash"] == text("hash"))
                .map_or((404, json!("Not Found")), |item| {
                    (200, item["trackers"].clone())
                }),
            "torrents/addTags" => {
                self.tags.extend(tags.iter().cloned());
                for item in self.chosen(form) {
                    let mut all: BTreeSet<String> = tags_of(item).into_iter().collect();
                    all.extend(tags.iter().cloned());
                    let all: Vec<String> = all.into_iter().collect();
                    item["tags"] = json!(all.join(", "));
                }
                done
            }
            "torrents/removeTags" | "torrents/deleteTags" => {
                let everywhere = path == "torrents/deleteTags";
                if everywhere {
                    self.tags.retain(|tag| !tags.contains(tag));
                }
                let all = Map::new();
                for item in self.chosen(if everywhere { &all } else { form }) {
                    let mut left = tags_of(item);
                    left.retain(|tag| !tags.contains(tag));
                    item["tags"] = json!(left.join(", "));
                }
                done
            }
            "torrents/setCategory" => {
                let category = text("category").to_owned();
                if !self.categories.contains(&category) {
                    return (409, json!("Incorrect category name"));
                }
                for item in self.chosen(form) {
                    item["category"] = json!(category);
                }
                done
            }
            "torrents/createCategory" => {
                let category = text("category").to_owned();
                if self.categories.contains(&category) {
                    return (409, json!("Unable to create category"));
                }
                self.categories.push(category);
                done
            }
            "sync/maindata" => {
                let mut data = json!({"rid": self.rid + 1});
                if self.full || text("rid") != self.rid.to_string() {
                    data["full_update"] = json!(true);
                } else if !self.removed.is_empty() {
                    data["torrents_removed"] = json!(self.removed);
                }
                self.rid += 1;
                self.removed.clear();
                self.full = false;
                (200, data)
            }
            _ => (404, json!("Not Found")),
        }
    }
}

struct Shared {
    name: String,
    qb: Mutex<Qb>,
    log: Log,
}

/// 一个模拟下载器。
pub struct WebUi {
    shared: Arc<Shared>,
    port: u16,
    task: JoinHandle<()>,
}

impl Drop for WebUi {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn percent_decode(text: &str) -> String {
    let mut out = Vec::new();
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'+' => out.push(b' '),
            b'%' => {
                let hex: Vec<u8> = bytes.by_ref().take(2).collect();
                let hex = std::str::from_utf8(&hex).expect("编码");
                out.push(u8::from_str_radix(hex, 16).expect("编码"));
            }
            other => out.push(other),
        }
    }
    String::from_utf8(out).expect("UTF-8")
}

fn sorted(tags: &str) -> String {
    let mut tags: Vec<&str> = tags.split(',').collect();
    tags.sort_unstable();
    tags.join(",")
}

async fn handle(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, usize::MAX).await.expect("请求体");
    let body = String::from_utf8(body.to_vec()).expect("请求体");
    let path = parts.uri.path().trim_start_matches("/api/v2/").to_owned();
    let form: Map<String, Value> = body
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (percent_decode(key), json!(percent_decode(value))))
        .collect();
    let (status, answer) = if parts.method == Method::HEAD {
        (200, json!(""))
    } else {
        match path.as_str() {
            "auth/login" => (200, json!("Ok.")),
            "app/version" => (200, json!("v5.0.0")),
            "app/webapiVersion" => (200, json!("2.11.2")),
            // 客户端登录时检查的首选项，不属于插件发出的请求。
            "app/preferences" => (200, json!({"incomplete_files_ext": true})),
            _ => {
                let mut shown = form.clone();
                if matches!(path.as_str(), "torrents/addTags" | "torrents/deleteTags") {
                    shown["tags"] = json!(sorted(shown["tags"].as_str().unwrap_or_default()));
                }
                shared.log.lock().expect("锁").push(json!({
                    "client": shared.name, "method": parts.method.as_str(), "path": path, "form": shown,
                }));
                shared.qb.lock().expect("锁").answer(&path, &form)
            }
        }
    };
    let status = StatusCode::from_u16(status).expect("状态码");
    let mut response = match answer {
        Value::String(text) => (status, text).into_response(),
        other => (
            status,
            [(header::CONTENT_TYPE, "application/json")],
            other.to_string(),
        )
            .into_response(),
    };
    if path == "auth/login" {
        let cookie = header::HeaderValue::from_static("SID=contract; path=/");
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
}

impl WebUi {
    pub async fn start(name: &str, mut qb: Qb, log: &Log) -> Self {
        for torrent in &qb.torrents {
            qb.tags.extend(tags_of(torrent));
        }
        qb.full = true;
        let shared = Arc::new(Shared {
            name: name.to_owned(),
            qb: Mutex::new(qb),
            log: Arc::clone(log),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("监听");
        let port = listener.local_addr().expect("地址").port();
        let app = Router::new()
            .fallback(handle)
            .with_state(Arc::clone(&shared));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.expect("服务") });
        Self { shared, port, task }
    }

    pub fn name(&self) -> &str {
        &self.shared.name
    }

    pub fn qb(&self) -> MutexGuard<'_, Qb> {
        self.shared.qb.lock().expect("锁")
    }

    /// 停止服务，之后的连接都被拒绝。
    pub fn stop(&self) {
        self.task.abort();
    }

    /// 登录一个真实的下载器客户端。
    pub async fn client(&self) -> Arc<Qbittorrent> {
        let Value::Object(config) = json!({
            "host": "127.0.0.1", "port": self.port, "username": "contract", "password": "contract-password",
        }) else {
            unreachable!()
        };
        let client = Qbittorrent::new(&config, ClientDeps::default())
            .await
            .expect("下载器配置");
        Arc::new(client)
    }
}
