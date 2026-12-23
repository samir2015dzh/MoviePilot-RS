//! 按请求修改、删除任务的模拟 qBittorrent WebUI，行为与 `scripts/export_downloader_helper_contract.py` 的 `Mock` 相同。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use mp_downloader::qbittorrent::{ClientDeps, Qbittorrent};
use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;

/// 修改任务的请求。
const WRITES: [&str; 4] = [
    "torrents/addTags",
    "torrents/removeTags",
    "torrents/start",
    "torrents/delete",
];

/// 全部下载器共用的请求记录：修改任务的请求，与契约里的 `writes` 同形。
pub type Log = Arc<Mutex<Vec<Value>>>;
type Hook = Box<dyn FnOnce(&mut Qb) + Send>;

/// 一个下载器的状态。
#[derive(Default)]
pub struct Qb {
    pub torrents: Vec<Value>,
    pub transfer: Value,
    pub server_state: Value,
    /// 按路径给出的失败：路径、先正常应答几次、失败几次。
    pub fail: Vec<(String, usize, usize)>,
    /// 某个路径先正常应答几次，再在应答之前执行一次，用来模拟用户同时在改。
    pub before: Vec<(String, usize, Hook)>,
    /// 各路径收到的次数。
    pub seen: Vec<String>,
    /// 要求删除数据时只能删这里面的文件；没有设置就不删文件。
    pub root: Option<PathBuf>,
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

/// 删除临时目录里的文件或目录。
pub fn erase(root: &Path, path: &Path) {
    assert!(
        path.starts_with(root) && path != root,
        "{} 不在临时目录里",
        path.display()
    );
    if path.is_dir() {
        std::fs::remove_dir_all(path).expect("删除目录");
    } else if path.exists() {
        std::fs::remove_file(path).expect("删除文件");
    }
}

impl Qb {
    pub fn torrent(&mut self, hash: &str) -> &mut Value {
        let found = self.torrents.iter_mut().find(|item| item["hash"] == hash);
        found.expect("任务")
    }

    /// 与契约里 `final.clients` 的一项同形。
    pub fn state(&self) -> Value {
        let shown = |item: &Value| json!({"hash": item["hash"], "tags": item["tags"], "state": item["state"]});
        self.torrents.iter().map(shown).collect()
    }

    /// 收到某个路径几次。
    pub fn count(&self, path: &str) -> usize {
        self.seen.iter().filter(|seen| *seen == path).count()
    }

    fn run_hook(&mut self, path: &str) {
        let mut due = None;
        for (index, (known, skip, _)) in self.before.iter_mut().enumerate() {
            if known == path && *skip > 0 {
                *skip -= 1;
            } else if known == path && due.is_none() {
                due = Some(index);
            }
        }
        if let Some(index) = due {
            let (_, _, hook) = self.before.remove(index);
            hook(self);
        }
    }

    fn answer(&mut self, path: &str, form: &Map<String, Value>) -> (u16, Value) {
        self.run_hook(path);
        self.seen.push(path.to_owned());
        if let Some((_, skip, times)) = self.fail.iter_mut().find(|(known, ..)| known == path) {
            if *skip > 0 {
                *skip -= 1;
            } else if *times > 0 {
                *times -= 1;
                return (409, json!("scripted failure"));
            }
        }
        let text = |key: &str| form.get(key).and_then(Value::as_str).unwrap_or_default();
        let wanted = form.get("hashes").and_then(Value::as_str);
        let chosen = |item: &Value| {
            let state = item["state"].as_str().unwrap_or_default();
            let filtered = match text("filter") {
                "active" => item["dlspeed"] != 0 || item["upspeed"] != 0,
                "downloading" => state == "downloading" || state.ends_with("DL"),
                _ => true,
            };
            let hash = item["hash"].as_str().unwrap_or_default();
            // 与真实接口相同：空的哈希等于没有给，`all` 表示全部。
            let all = wanted.is_none_or(|wanted| wanted.is_empty() || wanted == "all");
            filtered
                && (all || wanted.is_some_and(|wanted| wanted.split('|').any(|one| one == hash)))
        };
        let tags = split(text("tags"));
        let done = (200, json!(""));
        match path {
            "torrents/info" => {
                let found = self
                    .torrents
                    .iter()
                    .filter(|item| chosen(item))
                    .map(|item| {
                        let mut item = item.clone();
                        item.as_object_mut().expect("任务").shift_remove("trackers");
                        item
                    });
                (200, found.collect())
            }
            "torrents/trackers" => {
                let found = self
                    .torrents
                    .iter()
                    .find(|item| item["hash"] == text("hash"));
                found.map_or((404, json!("Not Found")), |item| {
                    (200, item["trackers"].clone())
                })
            }
            "torrents/addTags" => {
                for item in self.torrents.iter_mut().filter(|item| chosen(item)) {
                    let all: BTreeSet<String> =
                        tags_of(item).into_iter().chain(tags.clone()).collect();
                    let all: Vec<String> = all.into_iter().collect();
                    item["tags"] = json!(all.join(", "));
                }
                done
            }
            "torrents/removeTags" => {
                for item in self.torrents.iter_mut().filter(|item| chosen(item)) {
                    let mut left = tags_of(item);
                    left.retain(|tag| !tags.contains(tag));
                    item["tags"] = json!(left.join(", "));
                }
                done
            }
            "torrents/start" => {
                for item in self.torrents.iter_mut().filter(|item| chosen(item)) {
                    let complete = item["state"]
                        .as_str()
                        .is_some_and(|state| state.ends_with("UP"));
                    item["state"] = json!(if complete { "stalledUP" } else { "stalledDL" });
                }
                done
            }
            "torrents/delete" => {
                let (gone, left): (Vec<Value>, Vec<Value>) = std::mem::take(&mut self.torrents)
                    .into_iter()
                    .partition(chosen);
                self.torrents = left;
                if let Some(root) = self.root.as_ref().filter(|_| text("deleteFiles") == "true") {
                    for item in gone {
                        erase(
                            root,
                            Path::new(item["content_path"].as_str().expect("内容路径")),
                        );
                    }
                }
                done
            }
            "transfer/info" => (200, self.transfer.clone()),
            "sync/maindata" => (
                200,
                json!({"rid": 1, "full_update": true, "server_state": self.server_state}),
            ),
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

/// 修改请求的可比较形式：标签按文字排序。
fn shown(client: &str, path: &str, form: &Map<String, Value>) -> Value {
    let mut out = json!({"client": client, "path": path.trim_start_matches("torrents/"), "hashes": form["hashes"]});
    if let Some(tags) = form.get("tags").and_then(Value::as_str) {
        let mut tags = split(tags);
        tags.sort_unstable();
        out["tags"] = json!(tags);
    }
    if let Some(files) = form.get("deleteFiles").and_then(Value::as_str) {
        out["files"] = json!(files.eq_ignore_ascii_case("true"));
    }
    out
}

async fn handle(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, usize::MAX).await.expect("请求体");
    let body = String::from_utf8(body.to_vec()).expect("请求体");
    let path = parts.uri.path().trim_start_matches("/api/v2/").to_owned();
    let mut form: Map<String, Value> = body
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
                if WRITES.contains(&path.as_str()) {
                    let write = shown(&shared.name, &path, &form);
                    shared.log.lock().expect("锁").push(write);
                }
                if let Some(files) = form.get_mut("deleteFiles") {
                    *files = json!(files.as_str().unwrap_or_default().to_lowercase());
                }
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
    pub async fn start(name: &str, qb: Qb, log: &Log) -> Self {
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
        let client = Qbittorrent::new(&config, ClientDeps::default()).await;
        Arc::new(client.expect("下载器配置"))
    }
}
