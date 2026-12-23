//! 外部服务的替身：一个本机 HTTP 服务同时扮演站点、qBittorrent 与 Emby，正式的客户端照常经网络访问它。
//!
//! 状态留在启动它的进程里，被测进程退出后仍在。路径可以设闸门：请求的作用已经生效，回应等到开闸才返回。

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::acceptance::{TITLE, YEAR};

/// 站点上的一个种子。
struct Post {
    id: usize,
    name: String,
    content: Vec<u8>,
    hash: String,
}

/// 下载器里的一个任务。
#[derive(Clone)]
struct Task {
    hash: String,
    name: String,
    save_path: String,
    tags: Vec<String>,
    finished: bool,
    /// 已接受但还没有出现在列表里
    hidden: bool,
}

/// 闸门：到达的请求在此等待，直到开闸。
pub struct Gate {
    arrived: Semaphore,
    open: Semaphore,
}

impl Gate {
    /// 等到有请求到达。
    pub async fn arrived(&self) {
        let wait = tokio::time::timeout(crate::acceptance::PATIENCE, self.arrived.acquire());
        wait.await.expect("请求没有到达闸门").unwrap().forget();
    }

    /// 开闸，以后不再拦截。
    pub fn open(&self) {
        self.open.close();
    }
}

/// 站点怎样认登录。
#[derive(Default)]
struct SiteLogin {
    /// 已经不认 Cookie
    expired: bool,
    /// 没有 API，只能靠 Cookie 登录
    cookie_only: bool,
}

#[derive(Default)]
struct Inner {
    posts: Vec<Post>,
    tasks: Vec<Task>,
    /// 新任务先不出现在列表里
    hide_new: bool,
    /// 每次添加请求的种子
    added: Vec<String>,
    /// 是否有删除请求要求连数据一起删
    erased: bool,
    /// 访问过的站点地址（路径与参数）
    visits: Vec<String>,
    login: SiteLogin,
    gates: HashMap<&'static str, Arc<Gate>>,
    /// 改写过的 Emby 分集
    edited: BTreeMap<String, Value>,
    /// Emby 收到的写入：路径与内容
    edits: Vec<(String, Value)>,
}

/// 替身服务。
#[derive(Clone)]
pub struct Stand {
    pub port: u16,
    library: PathBuf,
    inner: Arc<Mutex<Inner>>,
}

/// 单文件种子。
fn torrent(name: &str) -> Vec<u8> {
    let mut content = format!(
        "d8:announce28:https://pt.invalid/announce/4:infod6:lengthi1048576e4:name{}:{name}\
         12:piece lengthi1048576e6:pieces20:",
        name.len()
    )
    .into_bytes();
    content.extend_from_slice(&[7; 20]);
    content.extend_from_slice(b"ee");
    content
}

/// 表单里一个文本字段。
fn part(body: &[u8], name: &str) -> String {
    let text = String::from_utf8_lossy(body);
    let mark = format!("name=\"{name}\"\r\n\r\n");
    let found = text.split_once(&mark).map(|(_, rest)| rest);
    let value = found.and_then(|rest| rest.split_once("\r\n"));
    value.map(|(value, _)| value.to_owned()).unwrap_or_default()
}

fn decode(text: &str) -> String {
    let mut bytes = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((first, tail)) = rest.split_first() {
        rest = tail;
        match first {
            b'+' => bytes.push(b' '),
            b'%' => {
                let hex = std::str::from_utf8(&tail[..2]).unwrap();
                bytes.push(u8::from_str_radix(hex, 16).unwrap());
                rest = &tail[2..];
            }
            other => bytes.push(*other),
        }
    }
    String::from_utf8(bytes).unwrap()
}

fn fields(text: &str) -> BTreeMap<String, String> {
    let pairs = text.split('&').filter_map(|pair| pair.split_once('='));
    pairs.map(|(k, v)| (decode(k), decode(v))).collect()
}

/// 文件名里的集号。
fn episode(name: &str) -> Option<i64> {
    let (_, rest) = name.split_once("S01E")?;
    rest.get(..2)?.parse().ok()
}

impl Inner {
    fn list_page(&self) -> String {
        let mut rows = String::new();
        for post in self.posts.iter().rev() {
            let _ = write!(
                rows,
                "<tr><td class=\"rowfollow nowrap\"><a href=\"?cat=402\"><img alt=\"分类\" /></a></td>\
                 <td class=\"rowfollow\"><table class=\"torrentname\"><tr><td class=\"embedded\">\
                 <a href=\"details.php?id={0}&amp;hit=1\"><b>{1}</b></a><br />\
                 <span class=\"sub\">{TITLE}</span></td><td class=\"embedded\">\
                 <a href=\"download.php?id={0}&amp;passkey={2}\">下载</a></td></tr></table></td>\
                 <td class=\"rowfollow\">0</td><td class=\"rowfollow nowrap\">\
                 <span title=\"2026-12-01 08:09:10\">9天</span></td><td class=\"rowfollow\">1.0 GB</td>\
                 <td class=\"rowfollow\">12</td><td class=\"rowfollow\">3</td>\
                 <td class=\"rowfollow\">45</td><td class=\"rowfollow\">匿名</td></tr>",
                post.id,
                post.name,
                crate::acceptance::PASSKEY,
            );
        }
        format!(
            "<html><head><title>种子</title></head><body><table class=\"torrents\"><tr>\
             <td class=\"colhead\">类型</td><td class=\"colhead\">标题</td></tr>{rows}</table></body></html>"
        )
    }

    /// 添加任务；种子已在下载器里时照 qBittorrent 答复失败，不新建任务。
    fn add(&mut self, body: &[u8]) -> &'static str {
        let contains = |post: &&Post| {
            let content = &post.content;
            body.windows(content.len()).any(|part| part == content)
        };
        let post = self.posts.iter().find(contains).expect("未知的种子");
        let (hash, name) = (post.hash.clone(), post.name.clone());
        self.added.push(name.clone());
        if self.tasks.iter().any(|task| task.hash == hash) {
            return "Fails.";
        }
        let tags = part(body, "tags");
        self.tasks.push(Task {
            hash,
            name: format!("{name}.mkv"),
            save_path: part(body, "savepath"),
            tags: tags.split(',').map(str::to_owned).collect(),
            finished: false,
            hidden: self.hide_new,
        });
        "Ok."
    }

    fn info(&self, args: &BTreeMap<String, String>) -> Value {
        let hashes = args.get("hashes").map(String::as_str).unwrap_or_default();
        let completed = args.get("filter").is_some_and(|f| f == "completed");
        let tasks = self.tasks.iter().filter(|task| {
            !task.hidden
                && (hashes.is_empty() || hashes.split('|').any(|hash| hash == task.hash))
                && (!completed || task.finished)
        });
        let size = 1_048_576;
        tasks
            .map(|task| {
                json!({
                    "added_on": 1_765_000_000, "amount_left": if task.finished { 0 } else { size },
                    "category": "", "completed": if task.finished { size } else { 0 },
                    "content_path": format!("{}/{}", task.save_path, task.name),
                    "dl_limit": 0, "dlspeed": 0, "hash": task.hash, "infohash_v1": task.hash,
                    "infohash_v2": "", "name": task.name,
                    "progress": if task.finished { 1.0 } else { 0.0 }, "ratio_limit": -2,
                    "save_path": task.save_path, "seeding_time_limit": -2, "size": size,
                    "state": if task.finished { "stalledUP" } else { "downloading" },
                    "tags": task.tags.join(", "), "total_size": size, "up_limit": 0, "upspeed": 0,
                })
            })
            .collect()
    }

    fn files(&self, args: &BTreeMap<String, String>) -> Value {
        let task = self.tasks.iter().find(|task| task.hash == args["hash"]);
        task.map_or_else(
            || json!([]),
            |task| {
                let progress = if task.finished { 1.0 } else { 0.0 };
                json!([{
                    "availability": 1, "index": 0, "is_seed": task.finished, "name": task.name,
                    "piece_range": [0, 0], "priority": 1, "progress": progress, "size": 1_048_576,
                }])
            },
        )
    }

    fn tag(&mut self, args: &BTreeMap<String, String>, add: bool) {
        for task in &mut self.tasks {
            if !args["hashes"].split('|').any(|hash| hash == task.hash) {
                continue;
            }
            for tag in args["tags"].split(',') {
                task.tags.retain(|old| old != tag);
                if add {
                    task.tags.push(tag.to_owned());
                }
            }
        }
    }
}

impl Stand {
    /// 启动；Emby 的内容取自 `library` 目录里的文件。
    pub async fn start(library: PathBuf) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stand = Self {
            port: listener.local_addr().unwrap().port(),
            library,
            inner: Arc::default(),
        };
        let app = axum::Router::new()
            .fallback(respond)
            .with_state(stand.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        stand
    }

    /// 指向别的进程里已启动的替身，只用它的地址。
    pub fn remote(port: u16, library: PathBuf) -> Self {
        Self {
            port,
            library,
            inner: Arc::default(),
        }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// 站点发布一个种子。
    pub fn publish(&self, name: &str) {
        let content = torrent(name);
        let mut hashes = mp_torrent::parse::download_hashes(&content).into_iter();
        let mut inner = self.inner.lock().unwrap();
        let post = Post {
            id: inner.posts.len() + 11,
            name: name.to_owned(),
            hash: hashes.next().unwrap(),
            content,
        };
        inner.posts.push(post);
    }

    /// 以后添加的任务是否先不出现在列表里。
    pub fn hide_new(&self, hide: bool) {
        self.inner.lock().unwrap().hide_new = hide;
    }

    /// 全部任务下载完成并出现在列表里，文件写到保存目录。
    pub fn finish(&self) {
        for task in &mut self.inner.lock().unwrap().tasks {
            if !task.finished {
                std::fs::create_dir_all(&task.save_path).unwrap();
                let file = std::path::Path::new(&task.save_path).join(&task.name);
                std::fs::write(file, vec![0; 1_048_576]).unwrap();
            }
            (task.finished, task.hidden) = (true, false);
        }
    }

    /// 在路径上设闸门。
    pub fn gate(&self, path: &'static str) -> Arc<Gate> {
        let gate = Arc::new(Gate {
            arrived: Semaphore::new(0),
            open: Semaphore::new(0),
        });
        let mut inner = self.inner.lock().unwrap();
        inner.gates.insert(path, Arc::clone(&gate));
        gate
    }

    /// 每次添加请求的种子，按先后次序。
    pub fn added(&self) -> Vec<String> {
        self.inner.lock().unwrap().added.clone()
    }

    /// 各任务的标签
    pub fn tags(&self) -> Vec<Vec<String>> {
        let inner = self.inner.lock().unwrap();
        inner.tasks.iter().map(|task| task.tags.clone()).collect()
    }

    /// 下载器里的任务数。
    pub fn tasks(&self) -> usize {
        self.inner.lock().unwrap().tasks.len()
    }

    /// 各任务的哈希。
    pub fn hashes(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap();
        inner.tasks.iter().map(|task| task.hash.clone()).collect()
    }

    /// 照第一个任务再加一个；给出目录时把数据复制过去，否则与它共用数据。
    pub fn duplicate(&self, hash: &str, dir: Option<&std::path::Path>) {
        let mut inner = self.inner.lock().unwrap();
        let mut task = inner.tasks[0].clone();
        hash.clone_into(&mut task.hash);
        if let Some(dir) = dir {
            std::fs::create_dir_all(dir).unwrap();
            let from = std::path::Path::new(&task.save_path).join(&task.name);
            std::fs::copy(from, dir.join(&task.name)).unwrap();
            task.save_path = dir.display().to_string();
        }
        inner.tasks.push(task);
    }

    /// 有没有要求过连数据一起删。
    pub fn erased(&self) -> bool {
        self.inner.lock().unwrap().erased
    }

    /// 取走访问过的站点地址。
    pub fn visits(&self) -> Vec<String> {
        std::mem::take(&mut self.inner.lock().unwrap().visits)
    }

    /// 媒体库里的集。
    pub fn episodes(&self) -> Vec<i64> {
        fn walk(dir: &std::path::Path, found: &mut Vec<i64>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                } else if path.extension().is_some_and(|ext| ext == "mkv") {
                    found.extend(episode(path.to_str().unwrap()));
                }
            }
        }
        let mut found = Vec::new();
        walk(&self.library, &mut found);
        found.sort_unstable();
        found
    }

    /// Emby 收到的写入，取走。
    pub fn edits(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.inner.lock().unwrap().edits)
    }

    /// Emby 里的一集，改写过的是改写后的样子。
    fn episode_item(&self, id: &str) -> Option<Value> {
        let number: i64 = id.strip_prefix('e')?.parse().ok()?;
        self.episodes().contains(&number).then(|| {
            let edited = self.inner.lock().unwrap().edited.get(id).cloned();
            edited.unwrap_or_else(|| {
                json!({
                    "Id": id, "Type": "Episode", "Name": format!("第 {number} 集"), "Overview": "旧简介", "ParentIndexNumber": 1,
                    "IndexNumber": number, "EndDate": "2023-05-02", "LockData": false, "LockedFields": [], "ImageTags": {"Primary": "scraped"},
                })
            })
        })
    }

    /// 改写条目与上传主图。
    fn edit(&self, path: &str, body: &[u8]) -> Option<StatusCode> {
        let target = path.strip_prefix("/emby/Items/")?;
        let (id, is_image) = match target.strip_suffix("/Images/Primary") {
            Some(id) => (id, true),
            None => (target, false),
        };
        let old = self.episode_item(id)?;
        let mut inner = self.inner.lock().unwrap();
        let (new, sent) = if is_image {
            let mut item = old;
            item["ImageTags"]["Primary"] = json!(format!("uploaded-{}", inner.edits.len()));
            (item, Value::Null)
        } else {
            let mut item: Value = serde_json::from_slice(body).unwrap();
            let sent = item.clone();
            item["ImageTags"] = old["ImageTags"].clone();
            (item, sent)
        };
        inner.edited.insert(id.to_owned(), new);
        inner.edits.push((target.to_owned(), sent));
        Some(StatusCode::NO_CONTENT)
    }

    fn emby(&self, path: &str) -> Option<Value> {
        if let Some(id) = path.strip_prefix("/emby/Users/user-1/Items/e") {
            return self.episode_item(&format!("e{id}"));
        }
        let episodes = self.episodes();
        let series = json!({
            "Id": "2001", "Name": TITLE, "ProductionYear": YEAR, "Type": "Series",
            "ServerId": "server-1", "ProviderIds": {"Tmdb": "202"},
        });
        let admin = json!({"Name": "admin", "Id": "user-1", "Policy": {"IsAdministrator": true}});
        Some(match path {
            "/System/Info" => json!({"Id": "server-1"}),
            "/Users" => json!([admin]),
            "/emby/Library/SelectableMediaFolders" => json!([]),
            "/emby/Items" if episodes.is_empty() => json!({"Items": [], "TotalRecordCount": 0}),
            "/emby/Items" | "/emby/Users/user-1/Items" => {
                json!({"Items": [series], "TotalRecordCount": 1})
            }
            "/emby/Users/user-1/Items/2001" => series,
            "/emby/Shows/2001/Episodes" => {
                let items = episodes.iter().map(|number| {
                    json!({"Id": format!("e{number}"), "ParentIndexNumber": 1, "IndexNumber": number})
                });
                json!({"Items": items.collect::<Vec<_>>(), "TotalRecordCount": episodes.len()})
            }
            _ => return None,
        })
    }

    /// 站点没有 API；在启动进程之前调用。
    pub fn without_api(&self) {
        self.inner.lock().unwrap().login.cookie_only = true;
    }

    pub fn has_api(&self) -> bool {
        !self.inner.lock().unwrap().login.cookie_only
    }

    /// 站点不再认 Cookie，签到页与首页都要求登录。
    pub fn expire(&self) {
        self.inner.lock().unwrap().login.expired = true;
    }

    /// 站点的用户资料接口，密钥放在请求头里。
    fn profile(key: Option<&str>) -> Response {
        if key != Some(crate::acceptance::SITE_KEY) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let user = json!({
            "id": 42, "username": "tester", "class_name": "Power User", "enabled": true,
            "added": "2020-01-02 03:04:05", "uploaded": 5_368_709_120_i64, "downloaded": 1_073_741_824,
            "share_ratio": 5.0, "seedbonus": 12.5, "seeding_count": 2, "seeding_size": 2_147_483_648_i64,
        });
        axum::Json(json!({"success": true, "code": 0, "data": user})).into_response()
    }

    fn respond(&self, uri: &Uri, headers: &HeaderMap, body: &[u8]) -> Response {
        let text = |name| headers.get(name).and_then(|value| value.to_str().ok());
        let cookie = text("cookie");
        let path = uri.path();
        if path == "/api/v1/user/profile" {
            return Self::profile(text("x-api-key"));
        }
        if let Some(found) = self.emby(path) {
            return axum::Json(found).into_response();
        }
        if let Some(status) = self.edit(path, body) {
            return status.into_response();
        }
        let query = fields(uri.query().unwrap_or_default());
        let mut inner = self.inner.lock().unwrap();
        if matches!(path, "/torrents.php" | "/download.php") {
            inner.visits.push(uri.to_string());
            if cookie != Some(crate::acceptance::COOKIE) {
                return StatusCode::FORBIDDEN.into_response();
            }
        }
        let args = if path == "/api/v2/torrents/add" {
            BTreeMap::new()
        } else {
            fields(&String::from_utf8_lossy(body))
        };
        match path {
            "/torrents.php" => axum::response::Html(inner.list_page()).into_response(),
            "/download.php" => {
                assert_eq!(query["passkey"], crate::acceptance::PASSKEY);
                let id: usize = query["id"].parse().unwrap();
                let post = inner.posts.iter().find(|post| post.id == id).unwrap();
                let kind = [(header::CONTENT_TYPE, "application/x-bittorrent")];
                (kind, post.content.clone()).into_response()
            }
            "/" | "/attendance.php" if cookie.is_some() => {
                let expired = inner.login.expired || cookie != Some(crate::acceptance::COOKIE);
                axum::response::Html(if expired {
                    "<form action=\"takelogin.php\"><input type=\"password\" name=\"password\"></form>"
                } else {
                    "<a href=\"logout.php\">退出</a><b>签到成功</b>"
                })
                .into_response()
            }
            "/api/v2/auth/login" => {
                ([(header::SET_COOKIE, "SID=sid-e2e; path=/")], "Ok.").into_response()
            }
            "/api/v2/app/preferences" => "{}".into_response(),
            "/api/v2/app/version" => "v4.6.7".into_response(),
            "/api/v2/app/webapiVersion" => "2.9.3".into_response(),
            "/api/v2/torrents/add" => inner.add(body).into_response(),
            "/api/v2/torrents/info" => axum::Json(inner.info(&args)).into_response(),
            "/api/v2/torrents/files" => axum::Json(inner.files(&args)).into_response(),
            "/api/v2/torrents/addTags" => {
                inner.tag(&args, true);
                "".into_response()
            }
            "/api/v2/torrents/delete" => {
                let gone = |task: &Task| args["hashes"].split('|').any(|hash| hash == task.hash);
                inner.tasks.retain(|task| !gone(task));
                inner.erased |= args["deleteFiles"].eq_ignore_ascii_case("true");
                "".into_response()
            }
            "/api/v2/torrents/removeTags" => {
                inner.tag(&args, false);
                "".into_response()
            }
            path if path.starts_with("/api/v2/") => "".into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }
}

async fn respond(
    State(stand): State<Stand>,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let response = stand.respond(&uri, &headers, &body);
    let gate = stand.inner.lock().unwrap().gates.get(uri.path()).cloned();
    if let Some(gate) = gate {
        gate.arrived.add_permits(1);
        let _ = gate.open.acquire().await;
    }
    response
}
