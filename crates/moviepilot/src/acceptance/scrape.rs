//! 整理后自动刮削（#113）：下载完成 → 整理入库 → 按批次写入 NFO 与图片，TMDB 与图床是本机替身。

#[path = "../../../mp-recognize/tests/support/mod.rs"]
pub mod support;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Mutex;

use mp_runtime::event::{EventHandler, EventType};

use super::*;
use support::MockProxy;

const SEASON: &str = "/3/tv/202/season/1";
const VIDEO1: &str = "Season 1/长夜列车 - S01E01 - 第 1 集.mkv";
const NFO1: &str = "Season 1/长夜列车 - S01E01 - 第 1 集.nfo";
const THUMB1: &str = "Season 1/长夜列车 - S01E01 - 第 1 集.png";
const VIDEO2: &str = "Season 1/长夜列车 - S01E02 - 第 2 集.mkv";
const NFO2: &str = "Season 1/长夜列车 - S01E02 - 第 2 集.nfo";
const THUMB2: &str = "Season 1/长夜列车 - S01E02 - 第 2 集.png";
/// 剧集与季的文件，季海报另有一份在剧集目录。
const SHOW_FILES: [&str; 4] = [
    "tvshow.nfo",
    "season01-poster.png",
    "Season 1/season.nfo",
    "Season 1/poster.png",
];
/// 图床返回的 1×1 PNG；内容合规，写盘后逐字节相同。
const IMAGE: &[u8] =
    b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89\
\0\0\0\nIDATx\x9cc\0\x01\0\0\x05\0\x01\r\n-\xb4\0\0\0\0IEND\xaeB`\x82";

/// 媒体库里的相对路径 → 内容。
type Tree = BTreeMap<String, Vec<u8>>;

fn tree(root: &Path) -> Tree {
    fn walk(root: &Path, dir: &Path, found: &mut Tree) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, found);
            } else {
                let name = path.strip_prefix(root).unwrap().display().to_string();
                found.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut found = Tree::new();
    walk(root, root, &mut found);
    found
}

/// 与 `expected`（相对剧集目录）是同一组文件。
fn assert_files(tree: &Tree, expected: &[&str]) {
    let mut expected: Vec<String> = expected
        .iter()
        .map(|name| format!("{TITLE} ({YEAR})/{name}"))
        .collect();
    expected.sort_unstable();
    assert_eq!(tree.keys().cloned().collect::<Vec<_>>(), expected);
}

fn file<'a>(tree: &'a Tree, name: &str) -> &'a [u8] {
    &tree[&format!("{TITLE} ({YEAR})/{name}")]
}

fn text<'a>(tree: &'a Tree, name: &str) -> &'a str {
    std::str::from_utf8(file(tree, name)).unwrap()
}

fn episode(number: i64) -> Value {
    json!({
        "id": 9000 + number, "episode_number": number, "season_number": 1, "show_id": 202,
        "name": format!("第 {number} 站"), "overview": "列车驶入夜色。", "air_date": "2023-05-01",
        "still_path": format!("/still{number}.jpg"), "vote_average": 8.0, "crew": [], "guest_stars": [],
    })
}

/// TMDB 与图床的应答。
pub fn routes() -> Vec<Value> {
    let api = |path: &str, body: &Value| {
        let response = json!({"status": 200, "json": body});
        json!({"host": "api.themoviedb.org", "path": path, "responses": [response]})
    };
    let image = |name: &str| {
        let response = json!({"status": 200, "image": "still", "content_type": "image/png"});
        json!({"host": "image.tmdb.org", "path": format!("/t/p/original/{name}.jpg"), "responses": [response]})
    };
    let show = json!({
        "id": 202, "name": TITLE, "original_name": "Night Train", "original_language": "en",
        "first_air_date": "2023-05-01", "overview": "一列开往终点的夜车。", "vote_average": 8.0,
        "genres": [{"id": 18, "name": "剧情"}], "origin_country": ["US"],
        "poster_path": "/poster.jpg", "backdrop_path": "/backdrop.jpg",
        "seasons": [{"id": 1, "season_number": 1, "episode_count": 2, "poster_path": "/season.jpg"}],
        "images": {"posters": [], "backdrops": [], "logos": []},
        "credits": {"cast": [], "crew": []},
        "external_ids": {"imdb_id": "tt0000202", "tvdb_id": 303},
    });
    let season = json!({
        "id": 1, "season_number": 1, "name": "第 1 季", "overview": "", "air_date": "2023-05-01",
        "poster_path": "/season.jpg", "episodes": [episode(1), episode(2)],
    });
    let images = json!({"id": 202, "posters": [], "backdrops": [], "logos": []});
    let mut routes = vec![
        api("/3/tv/202", &show),
        api("/3/tv/202/images", &images),
        api(SEASON, &season),
        // 按编号查询时电影与剧集都会问一次
        json!({"host": "api.themoviedb.org", "path": "/3/movie/202",
               "responses": [{"status": 404, "json": {"status_code": 34}}]}),
    ];
    routes.extend(["poster", "backdrop", "season", "still1", "still2"].map(image));
    routes
}

/// 验收环境加上 TMDB 替身：部署配置指向替身代理，刮削组件按正式装配从部署配置建立。
pub struct Studio {
    pub world: World,
    pub tmdb: MockProxy,
    /// 启动时的时钟
    pub at: Timestamp,
    events: Arc<Mutex<Vec<Value>>>,
    /// 整理后是否应当刮削
    scraping: bool,
}

impl Studio {
    pub async fn new(label: &str, scraping: bool) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let world = World::new(label).await;
        let tmdb = MockProxy::start(serde_json::Map::new()).await;
        tmdb.set_images(HashMap::from([("still".to_owned(), IMAGE.to_vec())]));
        tmdb.configure(&routes(), None);
        let env = format!(
            // TMDB 的查询缓存全进程共用；密钥不同，各用例的缓存互不相干。
            "PROXY_HOST={}\nTMDB_API_KEY={:032}\nFANART_ENABLE=false\n",
            tmdb.url(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        std::fs::write(world.root.join("config/app.env"), env).unwrap();
        let pool = connect(world.db.options()).await;
        sqlx::query(
            "UPDATE systemconfig SET value = \
             jsonb_set(value::jsonb, '{0,scraping}', to_jsonb($1::bool))::json WHERE key = 'Directories'",
        )
        .bind(scraping)
        .execute(&pool)
        .await
        .unwrap();
        Self {
            world,
            tmdb,
            at: start(),
            events: Arc::default(),
            scraping,
        }
    }

    pub async fn boot(&self) -> App {
        let app = self.world.boot_without_catalog(self.at).await;
        let settings = Arc::new(app.state.auth().unwrap().settings().clone());
        let chain = RecognitionChain::from_settings(
            &settings,
            mp_api::catalog::app_version(),
            ParseOptions::default_shared(),
        );
        let catalog = ChainCatalog::from_settings(Arc::new(chain), &settings);
        app.state.set_media_catalog(Arc::new(catalog));
        let events = Arc::clone(&self.events);
        let record = EventHandler::asynchronous("acceptance.scrape.record", move |event| {
            events.lock().unwrap().push(event.event_data.clone());
            Box::pin(async { Ok(()) })
        });
        app.bus
            .add_listener(EventType::MetadataScrape, record, None);
        app
    }

    fn library(&self) -> Tree {
        tree(&self.world.root.join("library"))
    }

    /// 新增订阅，下载第一集并整理入库，等到事件处理完。
    async fn first(&self, app: &App) -> (String, i64) {
        let token = app.admin().await;
        self.first_as(app, token).await
    }

    /// 同 [`first`](Self::first)，管理员已经登录。
    pub async fn first_as(&self, app: &App, token: String) -> (String, i64) {
        let id = app.subscribe(&token).await;
        self.world.stand.publish(FIRST);
        app.advance(61);
        self.download(app, 1).await;
        (token, id)
    }

    /// 站点出了第二集，搜索、下载并整理入库。
    pub async fn second(&self, app: &App, (token, id): &(String, i64)) {
        self.world.stand.publish(SECOND);
        app.advance(60);
        let path = format!("/subscribe/search/{id}");
        let reply = app.http("POST", &path, token, "{}").await;
        assert_eq!(reply["success"], true, "{reply}");
        self.download(app, 2).await;
    }

    async fn download(&self, app: &App, total: usize) {
        app.search().await;
        self.world.stand.finish();
        app.run("transfer").await;
        self.settle(app, total).await;
        app.run("outbox_dispatch").await;
    }

    /// 等到这些文件整理成功；开着刮削时再等到这一批的事件发出并处理完。
    async fn settle(&self, app: &App, total: usize) {
        let done = format!("SELECT count(*) = {total} FROM transferhistory WHERE status");
        app.wait("整理入库", &done).await;
        if self.scraping {
            let until = std::time::Instant::now() + PATIENCE;
            while self.events.lock().unwrap().is_empty() {
                assert!(std::time::Instant::now() < until, "没有刮削事件");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(app.bus.drain(Some(PATIENCE), false).await, "事件没有处理完");
        }
    }

    /// 上次调用以来发出的刮削事件；载荷里没有站点与 TMDB 的凭据。
    fn events(&self) -> Vec<Value> {
        let events = std::mem::take(&mut *self.events.lock().unwrap());
        let text = Value::from(events.clone()).to_string();
        for secret in [PASSKEY, "cookie-000000", &"0".repeat(30)] {
            assert!(!text.contains(secret), "{text}");
        }
        events
    }

    /// 替身收到的请求路径；都应命中路由。
    fn requests(&self) -> Vec<String> {
        let (log, unmatched) = self.tmdb.take();
        assert!(unmatched.is_empty(), "{unmatched:?}");
        let path = |entry: &Value| entry["path"].as_str().map(str::to_owned);
        log.iter().filter_map(path).collect()
    }
}

/// 下载完成后自动写入 NFO 与图片；再入库一集时已有文件不覆盖，刮削开关修改后立即生效。
#[test]
fn downloads_are_scraped_after_transfer() {
    accept(async {
        let studio = Studio::new("acceptance_scrape", true).await;
        let app = studio.boot().await;
        let subscription = studio.first(&app).await;
        let first = studio.library();
        assert_files(&first, &[&SHOW_FILES[..], &[VIDEO1, NFO1, THUMB1]].concat());
        assert!(text(&first, "tvshow.nfo").contains("<title>长夜列车</title>"));
        assert!(text(&first, "Season 1/season.nfo").contains("<seasonnumber>1</seasonnumber>"));
        assert!(text(&first, NFO1).contains("<title>第 1 站</title>"));
        for image in ["Season 1/poster.png", "season01-poster.png", THUMB1] {
            assert_eq!(file(&first, image), IMAGE, "{image}");
        }
        let events = studio.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["overwrite"], false);
        assert_eq!(events[0]["mediainfo"]["tmdb_id"], 202);

        // 用户改过的文件与图片
        let edited: Vec<&String> = first
            .keys()
            .filter(|name| !name.ends_with(VIDEO1))
            .collect();
        for name in &edited {
            std::fs::write(studio.world.root.join("library").join(name), "用户改过").unwrap();
        }
        let switches = json!({"episode_thumb": "跳过"}).to_string();
        let path = "/system/setting/ScrapingSwitchs";
        let reply = app.http("POST", path, &subscription.0, &switches).await;
        assert_eq!(reply["success"], true, "{reply}");
        studio.second(&app, &subscription).await;
        let second = studio.library();
        let expected = [&SHOW_FILES[..], &[VIDEO1, NFO1, THUMB1, VIDEO2, NFO2]].concat();
        assert_files(&second, &expected);
        assert!(text(&second, NFO2).contains("<title>第 2 站</title>"));
        for name in edited {
            assert_eq!(second[name], "用户改过".as_bytes(), "{name} 被覆盖");
        }
        assert_eq!(studio.events().len(), 1);
        let requests = studio.requests();
        assert!(
            !requests.iter().any(|path| path.ends_with("still2.jpg")),
            "{requests:?}"
        );
        // 下载事件的载荷带有站点 Cookie 与下载地址，处理完成后去掉
        app.wait(
            "下载事件处理完成",
            "SELECT (count(*) >= 2 AND bool_and(status = 'completed'))::text FROM outboxmessage \
             WHERE topic LIKE 'download.added%'",
        )
        .await;
        app.assert_no_secrets().await;
        app.stop().await;
    });
}

/// 目录关闭刮削时只整理，不发事件，也不写任何文件。
#[test]
fn disabled_scraping_writes_nothing() {
    accept(async {
        let studio = Studio::new("acceptance_scrape_off", false).await;
        let app = studio.boot().await;
        studio.first(&app).await;
        // 工作线程收尾之后不会再发事件
        app.transfer.stop().await;
        assert!(app.bus.drain(Some(PATIENCE), false).await);
        assert_files(&studio.library(), &[VIDEO1]);
        assert!(studio.events().is_empty());
        let requests = studio.requests();
        assert!(!requests.iter().any(|path| path == SEASON), "{requests:?}");
        app.stop().await;
    });
}

/// 一次整理多个文件只刮削一次；手动整理的刮削开关优先于目录配置。
#[test]
fn a_batch_of_files_is_scraped_once() {
    accept(async {
        let mut studio = Studio::new("acceptance_scrape_batch", false).await;
        studio.scraping = true;
        let app = studio.boot().await;
        let token = app.admin().await;
        let name = "Night.Train.S01.2023.1080p.WEB-DL-GRP1";
        let pack = studio.world.root.join("downloads").join(name);
        std::fs::create_dir_all(&pack).unwrap();
        for name in [FIRST, SECOND] {
            std::fs::write(pack.join(format!("{name}.mkv")), vec![0; 1_048_576]).unwrap();
        }
        let path = format!("{}/", pack.display());
        let body = json!({
            "fileitem": {"storage": "local", "type": "dir", "path": path, "name": name},
            "scrape": true,
        });
        let path = "/transfer/manual?background=true";
        let reply = app.http("POST", path, &token, &body.to_string()).await;
        assert_eq!(reply["success"], true, "{reply}");
        studio.settle(&app, 2).await;
        let expected = [
            &SHOW_FILES[..],
            &[VIDEO1, NFO1, THUMB1, VIDEO2, NFO2, THUMB2],
        ]
        .concat();
        assert_files(&studio.library(), &expected);
        let events = studio.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["file_list"].as_array().unwrap().len(), 2);
        app.stop().await;
    });
}

/// TMDB 与图床连不上时刮削失败，整理结果与做种任务不受影响；恢复后再入库一集，照常刮削。
#[test]
fn a_failed_scrape_keeps_the_transfer() {
    accept(async {
        let studio = Studio::new("acceptance_scrape_broken", true).await;
        let offline = json!({"api.themoviedb.org": 1000, "image.tmdb.org": 1000});
        studio.tmdb.configure(&[], Some(&offline));
        let app = studio.boot().await;
        let subscription = studio.first(&app).await;
        assert_eq!(studio.events().len(), 1);
        // 只剩整理结果里的媒体信息能写出的内容，没有单集资料与图片
        let library = studio.library();
        assert_files(&library, &["tvshow.nfo", "Season 1/season.nfo", VIDEO1]);
        assert_eq!(studio.world.stand.tasks(), 1, "做种任务保留");
        assert_eq!(app.subscription().await, Some(("R".to_owned(), 1)));

        studio.tmdb.configure(&routes(), None);
        studio.second(&app, &subscription).await;
        let expected = [&SHOW_FILES[..], &[VIDEO1, VIDEO2, NFO2, THUMB2]].concat();
        assert_files(&studio.library(), &expected);
        assert_eq!(app.subscription().await, None, "两集入库后订阅完成");
        app.stop().await;
    });
}
