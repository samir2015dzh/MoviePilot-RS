//! 测试装置：一次性数据库、插件运行时、本机的 Emby 替身、图片代理与临时的媒体目录。
//!
//! Emby 替身的行为与 `scripts/export_episode_group_contract.py` 里的相同：按请求改内存里的条目，记下每个请求。

#![allow(dead_code)]

#[path = "../../../mp-db/tests/support/mod.rs"]
pub mod database;
#[path = "../../../mp-plugin/tests/support/host.rs"]
pub mod host;
#[path = "../../../mp-recognize/tests/support/mod.rs"]
pub mod proxy;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use database::TestDb;
use host::TestHost;
use mp_mediaserver::emby::{ClientDeps, Emby};
use mp_plugin::runtime::{PluginRuntime, RuntimeParts};
use mp_plugin::{ApiReply, ApiRequest, PluginStore};
use mp_plugin_episodegroup::host::{EpisodeGroups, HostSettings, MediaServers};
use mp_plugin_episodegroup::{Deps, MANIFEST, registration};
use mp_runtime::event::{BoxFuture, EventBus, EventType};
use mp_scrape::LocalScrapeStorage;
use proxy::MockProxy;
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;

pub const ID: &str = "EpisodeGroupMeta";
pub const KEY: &str = "contract-emby-key";
pub const IMAGE_HOST: &str = "image.tmdb.org";
/// 足够让正常情况完成、又不会把卡死拖得太久的上限。
pub const LIMIT: Duration = Duration::from_mins(1);
/// 改写条目时服务器自己维护、不看提交内容的字段。
const OWNED: [&str; 6] = [
    "Type",
    "Path",
    "SeriesId",
    "ImageTags",
    "UserData",
    "LocationType",
];

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("锁")
}

pub fn list(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}

/// 1×1 的 JPEG，注释段里是名称，用来分清是哪一张；与导出脚本相同。
pub fn jpeg(name: &str) -> Vec<u8> {
    let length = u16::try_from(name.len() + 2).expect("名称太长");
    let mut bytes = b"\xFF\xD8\xFF\xFE".to_vec();
    bytes.extend(length.to_be_bytes());
    bytes.extend(name.as_bytes());
    bytes.extend(b"\xFF\xC0\x00\x0B\x08\x00\x01\x00\x01\x01\x01\x11\x00\xFF\xDA\x00\x08\x01\x01\x00\x00\x3F\x00\x00\xFF\xD9");
    bytes
}

/// [`jpeg`] 的名称；不是这种图片时是文字内容。
pub fn content(bytes: &[u8]) -> String {
    let name = bytes.strip_prefix(b"\xFF\xD8\xFF\xFE").map(|rest| {
        let end = rest.iter().position(|byte| *byte == 0xFF);
        &rest[2..end.expect("注释段")]
    });
    String::from_utf8_lossy(name.unwrap_or(bytes)).into_owned()
}

// ---------------------------------------------------------------------------
// Emby 替身
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Stand {
    /// 条目编号 → 条目。
    pub items: Map<String, Value>,
    /// 分集总数比给出的多多少。
    pub hidden: i64,
    /// 请求 → 状态码；写成对象时是状态码 200 的应答内容，写成文字时原样返回。
    pub faults: Map<String, Value>,
    /// 收到的请求。
    pub log: Vec<Value>,
    /// 这个请求要先拿到许可才应答。
    pub gate: Option<(String, Arc<Semaphore>)>,
    uploads: usize,
}

impl Stand {
    /// 按标题搜索剧集；要求了才带 TMDB 编号。
    fn search(&self, query: &Map<String, Value>) -> Value {
        let text = |key: &str| query[key].as_str().unwrap_or_default();
        let (wanted, full) = (text("SearchTerm"), text("Fields").contains("ProviderIds"));
        let named = |item: &&Value| {
            let name = item["Name"].as_str().unwrap_or_default();
            item["Type"] == "Series" && name.contains(wanted)
        };
        let fields = ["Id", "Type", "Name", "ProductionYear", "ProviderIds"];
        let fields = if full { &fields[..] } else { &fields[..4] };
        let found = self.items.values().filter(named);
        let found: Vec<Value> = found.map(|item| pick(item, fields).into()).collect();
        let total = found.len();
        json!({"Items": found, "TotalRecordCount": total})
    }
}

#[derive(Clone, Default)]
pub struct FakeEmby(pub Arc<Mutex<Stand>>);

impl FakeEmby {
    fn answer(&self, method: &Method, uri: &Uri, headers: &HeaderMap, body: &[u8]) -> Response {
        let path = percent_decode(uri.path(), false);
        let mut query = parse_query(uri.query().unwrap_or(""));
        assert_eq!(query.remove("api_key"), Some(json!(KEY)), "{path}");
        let kind = headers
            .get("content-type")
            .and_then(|kind| kind.to_str().ok());
        let request = format!("{method} {path}");
        let mut state = lock(&self.0);
        let startup = path == "/Users"
            || ["/Library", "/System/Info", "/Users/user-1/Views"]
                .iter()
                .any(|known| path.contains(known));
        if !startup {
            let mut entry = json!({"request": request, "query": query, "type": kind});
            if !body.is_empty() {
                entry["body"] = if path.ends_with("/Images/Primary") {
                    json!(content(&base64_decode(body)))
                } else {
                    serde_json::from_slice(body).expect("请求内容")
                };
            }
            state.log.push(entry);
        }
        let reply = |status: u16, body: Value| {
            (
                StatusCode::from_u16(status).expect("状态码"),
                axum::Json(body),
            )
                .into_response()
        };
        match state.faults.get(&request) {
            Some(Value::Number(status)) => {
                let status = status
                    .as_u64()
                    .and_then(|status| u16::try_from(status).ok());
                return reply(status.expect("状态码"), json!({}));
            }
            Some(Value::String(text)) => return text.clone().into_response(),
            Some(body) => return reply(200, body.clone()),
            None => {}
        }
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let values = || state.items.values();
        match (method.as_str(), parts.as_slice()) {
            ("GET", ["Users"]) => reply(
                200,
                json!([{"Id": "user-1", "Name": "admin", "Policy": {"IsAdministrator": true}}]),
            ),
            ("GET", ["emby", "Items"]) => reply(200, state.search(&query)),
            ("GET", ["emby", "Shows", series, "Episodes"]) => {
                let fields = [
                    "Id",
                    "Type",
                    "Name",
                    "ParentIndexNumber",
                    "IndexNumber",
                    "IndexNumberEnd",
                    "Path",
                ];
                let found: Vec<Value> = values()
                    .filter(|item| item["SeriesId"] == *series)
                    .map(|item| pick(item, &fields).into())
                    .collect();
                let total = i64::try_from(found.len()).expect("集数") + state.hidden;
                reply(200, json!({"Items": found, "TotalRecordCount": total}))
            }
            ("GET", ["emby", "Users", "user-1", "Items", id]) if state.items.contains_key(*id) => {
                reply(200, state.items[*id].clone())
            }
            ("POST", ["emby", "Items", id]) if state.items.contains_key(*id) => {
                let mut item: Map<String, Value> = serde_json::from_slice(body).expect("条目");
                item.extend(pick(&state.items[*id], &OWNED));
                state.items[*id] = item.into();
                StatusCode::NO_CONTENT.into_response()
            }
            ("POST", ["emby", "Items", id, "Images", "Primary"])
                if state.items.contains_key(*id) =>
            {
                state.uploads += 1;
                let tag = format!("uploaded-{}", state.uploads);
                state.items[*id]["ImageTags"]["Primary"] = json!(tag);
                StatusCode::NO_CONTENT.into_response()
            }
            _ => reply(404, json!({})),
        }
    }

    /// 写入请求：改写条目与上传图片。
    pub fn writes(&self) -> Vec<String> {
        lock(&self.0)
            .log
            .iter()
            .filter_map(|entry| entry["request"].as_str())
            .filter(|request| request.starts_with("POST "))
            .map(|request| request["POST /emby/Items/".len()..].to_owned())
            .collect()
    }

    pub fn item(&self, id: &str) -> Value {
        lock(&self.0).items[id].clone()
    }

    pub fn clear_log(&self) {
        lock(&self.0).log.clear();
    }

    async fn serve(&self) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await;
        let listener = listener.expect("监听");
        let url = format!("http://{}", listener.local_addr().expect("地址"));
        let handler = async |State(stand): State<Self>,
                             method: Method,
                             uri: Uri,
                             headers: HeaderMap,
                             body: Bytes| {
            let gate = lock(&stand.0).gate.clone();
            if let Some((request, gate)) = gate
                && request == format!("{method} {}", uri.path())
            {
                gate.acquire().await.expect("许可").forget();
            }
            stand.answer(&method, &uri, &headers, &body)
        };
        let app = Router::new().fallback(handler).with_state(self.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.expect("服务") });
        url
    }
}

fn pick(item: &Value, fields: &[&str]) -> Map<String, Value> {
    let known = fields
        .iter()
        .filter_map(|field| Some((*field, item.get(field)?)));
    known
        .map(|(key, value)| (key.to_owned(), value.clone()))
        .collect()
}

fn percent_decode(text: &str, plus: bool) -> String {
    let mut bytes = Vec::new();
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        match byte {
            b'%' => {
                let digits = [rest.next().expect("转义"), rest.next().expect("转义")];
                let digits = std::str::from_utf8(&digits).expect("转义");
                bytes.push(u8::from_str_radix(digits, 16).expect("转义"));
            }
            b'+' if plus => bytes.push(b' '),
            byte => bytes.push(byte),
        }
    }
    String::from_utf8(bytes).expect("文字")
}

fn parse_query(query: &str) -> Map<String, Value> {
    let pairs = query.split('&').filter(|pair| !pair.is_empty());
    pairs
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (
                percent_decode(key, true),
                json!(percent_decode(value, true)),
            )
        })
        .collect()
}

fn base64_decode(text: &[u8]) -> Vec<u8> {
    let value = |byte: u8| match byte {
        b'A'..=b'Z' => u32::from(byte - b'A'),
        b'a'..=b'z' => u32::from(byte - b'a') + 26,
        b'0'..=b'9' => u32::from(byte - b'0') + 52,
        b'+' => 62,
        b'/' => 63,
        other => panic!("不是 base64：{other}"),
    };
    let text: Vec<u8> = text.iter().copied().filter(|byte| *byte != b'=').collect();
    let mut bytes = Vec::new();
    for chunk in text.chunks(4) {
        let bits = chunk
            .iter()
            .enumerate()
            .fold(0, |bits, (at, byte)| bits | value(*byte) << (18 - 6 * at));
        bytes.extend(&bits.to_be_bytes()[1..chunk.len()]);
    }
    bytes
}

// ---------------------------------------------------------------------------
// 剧集组与媒体服务器
// ---------------------------------------------------------------------------

/// 剧集组的替身：`groups` 为空值或没有这个编号时查询失败。
#[derive(Default)]
pub struct TestGroups {
    pub groups: Mutex<Value>,
    pub seasons: Mutex<Value>,
    pub calls: Mutex<Vec<String>>,
}

impl EpisodeGroups for TestGroups {
    fn groups(&self, tmdb_id: i64) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        lock(&self.calls).push(tmdb_id.to_string());
        let answer = lock(&self.groups).as_array().cloned();
        Box::pin(async { answer.ok_or_else(|| "TMDB 连接失败".to_owned()) })
    }

    fn seasons<'a>(&'a self, group_id: &'a str) -> BoxFuture<'a, Result<Vec<Value>, String>> {
        lock(&self.calls).push(group_id.to_owned());
        let answer = lock(&self.seasons)[group_id].as_array().cloned();
        Box::pin(async { answer.ok_or_else(|| "TMDB 连接失败".to_owned()) })
    }
}

struct TestServers(Vec<(String, Arc<Emby>)>);

impl MediaServers for TestServers {
    fn instances(&self) -> Vec<(String, Arc<Emby>)> {
        self.0.clone()
    }
}

// ---------------------------------------------------------------------------
// 装置
// ---------------------------------------------------------------------------

/// 离开作用域时删除的临时目录。
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("mp-episodegroup-{}-{next}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).expect("临时目录");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Harness {
    pub runtime: PluginRuntime,
    pub bus: EventBus,
    pub host: Arc<TestHost>,
    pub emby: FakeEmby,
    /// 第二个 Emby，只在 [`Options::second`] 时接上。
    pub other: FakeEmby,
    pub groups: Arc<TestGroups>,
    pub proxy: MockProxy,
    pub settings: Arc<Mutex<HostSettings>>,
    pub root: TempDir,
    temp: TempDir,
    pub db: TestDb,
}

#[derive(Default)]
pub struct Options {
    /// 再接一个 Emby，名称是“客厅”。
    pub second: bool,
    /// 手动执行时接口等多久；不给时一直等到做完。
    pub reply_within: Option<Duration>,
    /// 库名里的标签。
    pub label: &'static str,
}

fn local_storage() -> LocalScrapeStorage {
    let settings: mp_fsworker::SettingsProvider = Arc::new(|| mp_fsworker::FsProxySettings {
        enabled: false,
        ..mp_fsworker::FsProxySettings::default()
    });
    let fs = mp_fsworker::FsProxy::new(PathBuf::from("/nonexistent"), Vec::new(), settings);
    LocalScrapeStorage::new(Arc::new(mp_storage::LocalStorage::new(
        Arc::new(fs),
        Arc::new(mp_storage::LocalSettings::default),
        mp_runtime::progress::ProgressStore::new(),
        mp_storage::TransferStops::new(),
    )))
}

async fn connect(stand: &FakeEmby) -> Arc<Emby> {
    let config = json!({"host": stand.serve().await, "apikey": KEY});
    let deps = ClientDeps { trust_env: false };
    let emby = Emby::new(config.as_object(), None, None, deps).await;
    Arc::new(emby.expect("Emby 客户端"))
}

/// 全部剧集组里的分集图，每张都能下载。
fn stills(seasons: &Value) -> Vec<String> {
    let seasons = seasons.as_object().into_iter().flat_map(Map::values);
    let episodes = seasons
        .flat_map(list)
        .flat_map(|season| list(&season["episodes"]));
    let stills = episodes.filter_map(|episode| Some(episode["still_path"].as_str()?.to_owned()));
    let mut stills: Vec<String> = stills.collect();
    stills.sort();
    stills.dedup();
    stills
}

impl Harness {
    /// 按场景建好各个替身并加载插件；场景与契约同形，缺的部分当作没有。`ROOT` 换成临时目录。
    pub async fn new(scenario: &Value, options: Options) -> Self {
        let db = TestDb::create(&format!("eg{}", options.label)).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.expect("建表");
        let (root, temp) = (TempDir::new(), TempDir::new());
        for name in list(&scenario["files"]) {
            write(&root.0.join(name.as_str().expect("文件")), "原来的内容");
        }
        let emby = FakeEmby::default();
        {
            let mut stand = lock(&emby.0);
            stand.items = list(&scenario["items"])
                .into_iter()
                .map(|item| (item["Id"].as_str().expect("编号").to_owned(), item))
                .collect();
            stand.hidden = scenario["hidden"].as_i64().unwrap_or(0);
            stand.faults = scenario["faults"].as_object().cloned().unwrap_or_default();
        }
        let other = FakeEmby::default();
        lock(&other.0).items.clone_from(&lock(&emby.0).items);
        let mut servers = vec![("家里".to_owned(), connect(&emby).await)];
        if options.second {
            servers.push(("客厅".to_owned(), connect(&other).await));
        }
        let proxy = MockProxy::start(Map::new()).await;
        let settings = Arc::new(Mutex::new(HostSettings {
            image_domain: IMAGE_HOST.to_owned(),
            proxy: Some(proxy.url()),
            video_extensions: vec![".mkv".to_owned(), ".mp4".to_owned()],
        }));
        let groups = Arc::new(TestGroups {
            groups: Mutex::new(scenario["groups"].clone()),
            seasons: Mutex::new(scenario["seasons"].clone()),
            calls: Mutex::default(),
        });
        let store = PluginStore::new(pool.clone());
        store.enable_host(ID).await.expect("安装");
        let bus = EventBus::new();
        bus.start();
        let host = TestHost::new(1);
        let current = Arc::clone(&settings);
        let deps = Deps {
            groups: Arc::clone(&groups) as _,
            servers: Arc::new(TestServers(servers)),
            storage: Arc::new(|| Arc::new(local_storage())),
            settings: Arc::new(move || lock(&current).clone()),
            temp_dir: temp.0.clone(),
            reply_within: options.reply_within.unwrap_or(LIMIT),
        };
        let harness = Self {
            runtime: PluginRuntime::new(RuntimeParts {
                registrations: vec![registration(deps)],
                store,
                bus: bus.clone(),
                host: Arc::clone(&host) as _,
                log: None,
            }),
            bus,
            host,
            emby,
            other,
            groups,
            proxy,
            settings,
            root,
            temp,
            db,
        };
        harness.serve_images(&stills(&scenario["seasons"]));
        let store = harness.runtime.store();
        if let Value::Object(config) = harness.rooted(&scenario["config"]) {
            store.save_config(ID, ID, &config).await.expect("配置");
        }
        for (key, value) in scenario["data"].as_object().into_iter().flatten() {
            store.save_data(ID, key, value).await.expect("数据");
        }
        harness.runtime.start().await;
        harness
    }

    /// 这些图片可以下载。
    pub fn serve_images(&self, stills: &[String]) {
        let name = |still: &String| still.trim_start_matches('/').to_owned();
        let images: HashMap<String, Vec<u8>> = stills
            .iter()
            .map(|still| (name(still), jpeg(&name(still))))
            .collect();
        self.proxy.set_images(images);
        let routes: Vec<Value> = stills
            .iter()
            .map(|still| image_route(still, &json!({"image": name(still)})))
            .collect();
        self.proxy.configure(&routes, None);
    }

    fn rooted(&self, value: &Value) -> Value {
        let root = self.root.0.to_str().expect("目录");
        serde_json::from_str(&value.to_string().replace("ROOT", root)).expect("JSON")
    }

    /// 投递整理完成事件并等处理完。
    pub async fn transfer(&self, mediainfo: &Value) {
        let event = json!({"meta": {}, "mediainfo": mediainfo});
        let sent = self
            .bus
            .send_event_strict(EventType::TransferComplete, Some(event), None, None);
        let sent = tokio::time::timeout(LIMIT, sent).await.expect("超时");
        sent.expect("处理事件");
    }

    /// 调用插件自己的接口。
    pub async fn call(&self, api: &str, query: &Value) -> ApiReply {
        let known = MANIFEST.apis.iter().find(|known| known.path[1..] == *api);
        let query = query.as_object().expect("参数").iter();
        let request = ApiRequest {
            path: known.expect("接口").path,
            query: query
                .map(|(key, value)| (key.clone(), value.as_str().expect("参数").to_owned()))
                .collect(),
        };
        let reply = tokio::time::timeout(LIMIT, self.runtime.call_api(ID, request)).await;
        reply.expect("超时").expect("接口")
    }

    pub async fn start(&self, group: &str) -> ApiReply {
        let query = json!({"media_source": "themoviedb", "media_id": "101", "group_id": group});
        self.call("start_rt", &query).await
    }

    pub async fn configure(&self, config: &Value) {
        let config = self.rooted(config).as_object().expect("配置").clone();
        let saved = self.runtime.update_config(ID, config).await;
        saved.expect("保存配置");
    }

    /// 全部插件数据。
    pub async fn data(&self) -> Value {
        let data = self.runtime.store().all_data(ID).await.expect("数据");
        Value::Object(data.into_iter().collect())
    }

    pub async fn save(&self, key: &str, value: &Value) {
        let saved = self.runtime.store().save_data(ID, key, value).await;
        saved.expect("数据");
    }

    /// 发过的通知，取走。
    pub fn messages(&self) -> Vec<Value> {
        std::mem::take(&mut *lock(&self.host.messages))
    }

    /// 通知的标题，取走。
    pub fn titles(&self) -> Vec<String> {
        let messages = self.messages().into_iter();
        messages
            .map(|message| message["title"].as_str().expect("标题").to_owned())
            .collect()
    }

    /// 发过的系统消息，取走。
    pub fn alerts(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *lock(&self.host.alerts))
    }

    /// 下载过的图片地址。
    pub fn downloads(&self) -> Vec<String> {
        let (log, _) = self.proxy.take();
        let text = |entry: &Value, key: &str| entry[key].as_str().unwrap_or_default().to_owned();
        log.iter()
            .map(|entry| {
                let host = text(entry, "connect");
                format!(
                    "https://{}{}",
                    host.trim_end_matches(":443"),
                    text(entry, "path")
                )
            })
            .collect()
    }

    /// 忘掉下载记录，图片仍然可以下载。
    pub fn proxy_clear(&self) {
        let stills = stills(&lock(&self.groups.seasons));
        self.serve_images(&stills);
    }

    /// 媒体目录里的全部文件与内容；图片写成名称。
    pub fn files(&self) -> Map<String, Value> {
        let mut found = Map::new();
        walk(&self.root.0, &self.root.0, &mut found);
        found.sort_keys();
        found
    }

    /// 临时目录里剩下的文件数。
    pub fn leftovers(&self) -> usize {
        std::fs::read_dir(&self.temp.0).expect("临时目录").count()
    }

    pub async fn finish(self) {
        self.runtime.stop().await;
        self.bus.stop().await;
    }
}

/// 一张图片的应答。
pub fn image_route(still: &str, response: &Value) -> Value {
    json!({"host": IMAGE_HOST, "path": format!("/t/p/original{still}"), "responses": [response]})
}

pub fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().expect("目录")).expect("建目录");
    std::fs::write(path, content).expect("写文件");
}

fn walk(root: &Path, folder: &Path, found: &mut Map<String, Value>) {
    for entry in std::fs::read_dir(folder).expect("目录") {
        let path = entry.expect("目录").path();
        if path.is_dir() {
            walk(root, &path, found);
            continue;
        }
        let name = path.strip_prefix(root).expect("路径");
        let name = name.to_str().expect("路径").to_owned();
        found.insert(name, json!(content(&std::fs::read(&path).expect("读文件"))));
    }
}

/// 应答的成败与说明。
pub fn reply(reply: &ApiReply) -> (bool, String) {
    match reply {
        ApiReply::Reply {
            success, message, ..
        } => (*success, message.clone()),
        ApiReply::Missing(name) => (false, format!("缺少 {name}")),
    }
}
