//! P7 与 P8 阶段验收：按正式装配启动，只有站点、qBittorrent、Emby 与媒体识别是替身（[`stand`]）；[`periphery`] 的识别
//! 用正式的识别链，TMDB 是替身。
//!
//! 时刻由可推进的时钟给出，定时任务由用例手动启动。需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

mod chat;
mod crash;
mod exclusion;
mod flow;
mod mcp;
mod periphery;
mod plugins;
mod scrape;
mod stand;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use mp_api::interaction::Interaction;
use mp_api::media::{ChainCatalog, MediaCatalog};
use mp_api::operations::OperationsRuntime;
use mp_api::recognize::{BoxFuture, ChainRecognizer, MediaRecognizer, MetaQuery};
use mp_api::search::SearchRuntime;
use mp_api::subscriptions::SubscriptionRuntime;
use mp_api::{AppState, Health};
use mp_auth::service::AuthService;
use mp_config::{Environment, PyValue, Settings};
use mp_downloader::Sleeper;
use mp_downloader::qbittorrent::ClientDeps;
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_outbox::{OutboxDispatcher, OutboxRecovery, OutboxStore};
use mp_plugin::PluginRuntime;
use mp_recognize::{ChainHandle, MediaInfo, PersonGroup, RecognitionChain, SearchSources};
use mp_resource::service::SitesApi;
use mp_runtime::clock::{Clock, ManualClock};
use mp_runtime::event::EventBus;
use mp_runtime::progress::ProgressStore;
use mp_runtime::scheduler::{Scheduler, SchedulerConfig};
use mp_subscribe::chain::{MediaRequest, SubscriptionMedia};
use serde_json::{Map, Value, json};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::config_reload::ConfigReload;
use crate::cookiecloud::CookieCloudJob;
use crate::maintenance::MaintenanceJobs;
use crate::mediaserver::MediaServerJob;
use crate::restart::ManagedRestart;
use crate::site_data::SiteDataJob;
use crate::site_fakes::FakeSites;
use crate::subscribe_refresh::SubscribeRefreshJob;
use crate::subscribe_search::SubscribeSearchJobs;
use crate::test_db::TestDb;
use crate::transfer_runtime::TransferRuntime;
use stand::Stand;

pub const TITLE: &str = "长夜列车";
pub const YEAR: &str = "2023";
/// 识别出的二级分类。
const CATEGORY: &str = "国产剧";
/// 合成的站点密钥与 Cookie，任何对外内容里都不应出现。
pub const PASSKEY: &str = "passkey-000000";
pub const COOKIE: &str = "uid=1; pass=cookie-000000";
/// 站点用户数据接口的密钥。
pub const SITE_KEY: &str = "site-key-000000";
/// 两集的种子名。
const FIRST: &str = "Night.Train.S01E01.2023.1080p.WEB-DL-GRP1";
const SECOND: &str = "Night.Train.S01E02.2023.1080p.WEB-DL-GRP1";
const PASSWORD: &str = "Passw0rd!";
/// 等待外部条件的上限。
pub const PATIENCE: Duration = Duration::from_mins(1);

fn start() -> Timestamp {
    "2026-12-10T08:00:00Z".parse().unwrap()
}

/// 执行一个用例。出错时后台的整理线程不会自行结束，限时关闭运行时，错误才能报告出来。
fn accept(work: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let work = std::panic::AssertUnwindSafe(|| runtime.block_on(Box::pin(work)));
    let result = std::panic::catch_unwind(work);
    runtime.shutdown_timeout(Duration::from_secs(5));
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

/// 识别替身：只认识一部两集的剧集。
#[derive(Debug)]
struct Library;

fn show() -> MediaInfo {
    let fields = json!({
        "type": "电视剧", "title": TITLE, "year": YEAR, "media_source": "themoviedb",
        "media_id": "202", "tmdb_id": 202, "en_title": "Night Train",
        "names": ["Night Train"], "category": CATEGORY, "season_years": {"1": YEAR}, "seasons": {"1": [1, 2]},
    });
    MediaInfo::from_dict(fields.as_object().unwrap()).unwrap()
}

fn by_name(name: &str) -> Option<MediaInfo> {
    ["Night Train", TITLE].contains(&name).then(show)
}

fn by_id(source: &str, id: &str) -> Option<MediaInfo> {
    (source == "themoviedb" && id == "202").then(show)
}

impl MediaRecognizer for Library {
    fn parse_options(&self) -> Arc<ParseOptions> {
        ParseOptions::default_shared()
    }

    fn recognize_by_path<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, Result<(MetaInfo, Option<MediaInfo>), String>> {
        Box::pin(async { Err("没有用到".to_owned()) })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        _: MetaQuery,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let found = by_name(&meta.name());
        Box::pin(async { Ok(found) })
    }

    fn tmdb_episodes<'a>(
        &'a self,
        _: Option<i64>,
        _: i64,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { Vec::new() })
    }

    fn recognize_media<'a>(
        &'a self,
        _: Option<MediaType>,
        source: &'a str,
        id: &'a str,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let found = by_id(source, id);
        Box::pin(async { Ok(found) })
    }
}

impl SubscriptionMedia for Library {
    fn parse_options(&self) -> Arc<ParseOptions> {
        ParseOptions::default_shared()
    }

    fn recognize<'a>(
        &'a self,
        meta: Option<&'a mut MetaInfo>,
        request: MediaRequest<'a>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let found = match (request.media_source, request.media_id) {
            (Some(source), Some(id)) => by_id(source, id),
            _ => meta.and_then(|meta| by_name(&meta.name())),
        };
        Box::pin(async { Ok(found) })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        _: Option<&'a str>,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let found = by_name(&meta.name());
        Box::pin(async { Ok(found) })
    }

    fn obtain_images<'a>(&'a self, _: &'a mut MediaInfo) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

impl MediaCatalog for Library {
    fn search_medias<'a>(
        &'a self,
        title: &'a str,
        _: SearchSources<'a>,
    ) -> BoxFuture<'a, Result<Vec<MediaInfo>, String>> {
        let found = by_name(title).into_iter().collect();
        Box::pin(async { Ok(found) })
    }

    fn search_persons<'a>(
        &'a self,
        _: &'a str,
        _: SearchSources<'a>,
    ) -> BoxFuture<'a, Vec<PersonGroup>> {
        Box::pin(async { Vec::new() })
    }

    fn search_collections<'a>(
        &'a self,
        _: &'a str,
        _: SearchSources<'a>,
    ) -> BoxFuture<'a, Vec<MediaInfo>> {
        Box::pin(async { Vec::new() })
    }

    fn tmdb_seasons(&self, _: i64) -> BoxFuture<'_, Vec<Map<String, Value>>> {
        Box::pin(async { Vec::new() })
    }

    fn tmdb_group_seasons<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { Vec::new() })
    }

    fn recognize<'a>(
        &'a self,
        source: &'a str,
        id: &'a str,
        _: MediaType,
        _: bool,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        let found = by_id(source, id);
        Box::pin(async { Ok(found) })
    }

    fn obtain_images<'a>(&'a self, _: &'a mut MediaInfo) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// 站点的索引配置：首页与搜索是同一个页面。
fn indexer(stand: &Stand) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/rss/api.json");
    let contract: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let scenarios = contract["scenarios"].as_array().unwrap();
    let list = scenarios.iter().find(|s| s["name"] == "list").unwrap();
    let mut indexer = list["indexer_list"][0].clone();
    indexer["domain"] = json!(format!("{}/", stand.url()));
    indexer["url"] = indexer["domain"].clone();
    indexer["cookie"] = json!(COOKIE);
    if stand.has_api() {
        indexer["schema"] = json!("HDArea");
    }
    indexer["apikey"] = json!(SITE_KEY);
    indexer["is_active"] = json!(true);
    indexer
}

/// 验收环境：数据库、目录与替身，被测进程可以多次重启。
struct World {
    db: TestDb,
    root: PathBuf,
    stand: Stand,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl World {
    async fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("mp-acceptance-{}-{n}", std::process::id());
        let root = std::env::temp_dir().join(name);
        for dir in ["config", "secrets", "public", "downloads", "library"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let stand = Stand::start(root.join("library")).await;
        let db = TestDb::create(label).await;
        let pool = connect(db.options()).await;
        mp_db::prepare_database(&pool).await.unwrap();
        let world = Self { db, root, stand };
        world.seed(&pool).await;
        world
    }

    async fn seed(&self, pool: &PgPool) {
        let (url, root) = (self.stand.url(), self.root.display());
        let configs = [
            ("Storages", json!([{"name": "本地存储", "type": "local"}])),
            ("IndexerSites", json!([1])),
            ("RssSites", json!([1])),
            (
                "Downloaders",
                json!([{"name": "qb", "type": "qbittorrent", "default": true, "enabled": true,
                        "config": {"host": url, "username": "admin", "password": "test-password"}}]),
            ),
            (
                "MediaServers",
                json!([{"name": "家里", "type": "emby", "enabled": true, "sync_libraries": ["all"],
                        "config": {"host": url, "apikey": "emby-test-api-key-0000"}}]),
            ),
            (
                "Directories",
                json!([{"name": "下载", "priority": 0, "storage": "local", "library_storage": "local",
                        "download_path": format!("{root}/downloads"),
                        "library_path": format!("{root}/library"),
                        "media_type": "", "media_category": "", "monitor_type": "downloader",
                        "download_type_folder": false, "download_category_folder": false,
                        "library_type_folder": false, "library_category_folder": false,
                        "transfer_type": "copy", "overwrite_mode": "never", "renaming": true,
                        "scraping": false, "notify": false}]),
            ),
        ];
        for (key, value) in configs {
            sqlx::query(
                "INSERT INTO systemconfig (key, value) VALUES ($1, $2::text::json) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            )
            .bind(key)
            .bind(value.to_string())
            .execute(pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO site (id, name, domain, url, pri, cookie, is_active) \
             OVERRIDING SYSTEM VALUE VALUES (1, '合成站', '127.0.0.1', $1, 1, $2, true)",
        )
        .bind(format!("{url}/"))
        .bind(COOKIE)
        .execute(pool)
        .await
        .unwrap();
    }

    /// 启动一个进程的全部服务，时钟从 `at` 开始；媒体资料由 [`Library`] 提供。
    async fn boot(&self, at: Timestamp) -> App {
        let app = self.boot_without_catalog(at).await;
        app.state.set_media_catalog(Arc::new(Library));
        app
    }

    /// 同 [`Self::boot`]，媒体查询服务由调用方设置（只能设置一次）。
    async fn boot_without_catalog(&self, at: Timestamp) -> App {
        App::start(
            self.db.options(),
            &self.root,
            &self.stand,
            at,
            Media::Library,
        )
        .await
    }

    /// 同 [`Self::boot`]，识别与媒体查询用正式的识别链。
    async fn boot_with_chain(&self, at: Timestamp) -> App {
        App::start(self.db.options(), &self.root, &self.stand, at, Media::Chain).await
    }
}

async fn connect(options: PgConnectOptions) -> PgPool {
    PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
        .unwrap()
}

/// 开始接收消息与命令；重启只记录请求。
async fn interact(
    state: &AppState,
    auth: &Arc<AuthService>,
    bus: &EventBus,
    clock: Arc<dyn Clock>,
) -> (Interaction, Arc<ManagedRestart>) {
    let restart = Arc::new(ManagedRestart::new(|name| {
        (name == "MOVIEPILOT_RESTART_MANAGED").then(|| "1".to_owned())
    }));
    state.set_operations(OperationsRuntime {
        restart: Arc::clone(&restart) as _,
        ..OperationsRuntime::default()
    });
    let interaction = mp_api::interaction::compose(state, auth, bus.clone(), clock).unwrap();
    interaction.reload(state.messages().unwrap()).await;
    interaction.announce_restart(state, auth);
    (interaction, restart)
}

/// 媒体识别的来源。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Media {
    /// [`Library`]
    Library,
    /// 正式的识别链，按部署配置访问 TMDB
    Chain,
}

/// 一个进程里的服务，装配次序同 `main.rs`。
struct App {
    state: AppState,
    pool: PgPool,
    clock: Arc<ManualClock>,
    scheduler: Scheduler,
    transfer: TransferRuntime,
    bus: EventBus,
    interaction: Interaction,
    plugins: PluginRuntime,
    restart: Arc<ManagedRestart>,
    port: u16,
}

/// 部署设置：目录都在 `root` 下，其余取 `config/app.env`。
fn load_settings(root: &std::path::Path) -> Settings {
    let path = |name: &str| root.join(name).display().to_string();
    let environment = Environment::new([
        ("CONFIG_DIR".to_owned(), path("config")),
        ("MOVIEPILOT_SECRETS_DIR".to_owned(), path("secrets")),
        ("HOME".to_owned(), root.display().to_string()),
        ("FS_PROXY_ENABLED".to_owned(), "false".to_owned()),
    ]);
    let public = ("FRONTEND_PATH".to_owned(), PyValue::str(path("public")));
    Settings::load_with(environment, vec![public]).unwrap()
}

/// 正式的识别链与媒体查询。
async fn recognition(pool: &PgPool, settings: &Settings) -> (ChainHandle, ChainCatalog) {
    let options = mp_api::recognize::load_parse_options(pool, settings)
        .await
        .unwrap();
    let chain = ChainHandle::from(RecognitionChain::from_settings(
        settings,
        mp_api::catalog::app_version(),
        options,
    ));
    let catalog = ChainCatalog::from_settings(chain.current(), &Arc::new(settings.clone()));
    (chain, catalog)
}

/// 只有一个站点的站点接口。
fn sites(stand: &Stand) -> Arc<dyn SitesApi> {
    let sites = FakeSites::default();
    let site = indexer(stand);
    let domain = mp_site::domain::site_domain(site["domain"].as_str()).unwrap();
    sites.indexers.lock().unwrap().insert(domain, site.clone());
    sites.list.lock().unwrap().push(site);
    Arc::new(sites)
}

/// 订阅与搜索使用可推进的时钟。
fn use_clock(state: &AppState, clock: &Arc<ManualClock>) {
    state.set_subscriptions(SubscriptionRuntime {
        clock: clock.clone(),
        media: Some(Arc::new(Library)),
        ..SubscriptionRuntime::default()
    });
    state.set_search(SearchRuntime {
        clock: Arc::new(SearchClock(clock.clone())),
        ..SearchRuntime::default()
    });
}

/// 登记后台任务。
fn register_jobs(
    state: &AppState,
    auth: &Arc<AuthService>,
    bus: &EventBus,
    outbox: &OutboxRecovery,
    scheduler: &Scheduler,
) {
    let jobs = vec![
        outbox.catalog_entry(crate::event_delivery::ready(state)),
        crate::transfer_job_entry(state.clone(), tokio::runtime::Handle::current()),
    ];
    scheduler.add_catalog(Arc::new(move |_config| jobs.clone()));
    CookieCloudJob::new(state.clone(), Arc::clone(auth), bus.clone()).register(scheduler);
    SubscribeSearchJobs::new(state.clone(), Arc::clone(auth)).register(scheduler);
    SubscribeRefreshJob::new(state.clone(), Arc::clone(auth)).register(scheduler);
    MaintenanceJobs::new(state.clone(), Arc::clone(auth)).register(scheduler);
    SiteDataJob::new(state.clone(), Arc::clone(auth)).register(scheduler, bus);
}

/// 在随机端口上提供接口，返回端口。
async fn serve(state: &AppState) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let service =
        mp_api::router(state.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
    port
}

impl App {
    async fn start(
        options: PgConnectOptions,
        root: &std::path::Path,
        stand: &Stand,
        at: Timestamp,
        media: Media,
    ) -> Self {
        let pool = connect(options).await;
        let settings = load_settings(root);
        let config = SchedulerConfig::from_settings(&settings);
        let (chain, catalog) = recognition(&pool, &settings).await;
        let settings = Arc::new(RwLock::new(settings));
        let auth = Arc::new(AuthService::new(pool.clone(), Arc::clone(&settings)));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&auth));
        if media == Media::Chain {
            state.set_recognizer(Arc::new(ChainRecognizer::new(chain.clone())));
            state.set_media_catalog(Arc::new(catalog));
        } else {
            state.set_recognizer(Arc::new(Library));
        }
        state.set_sites_api(sites(stand));

        let clock = Arc::new(ManualClock::new(at));
        let shared: Arc<dyn Clock> = clock.clone();
        use_clock(&state, &clock);
        let bus = EventBus::new();
        bus.start();
        state.set_event_bus(bus.clone());
        let downloaders = mp_api::store::system_config(&pool, "Downloaders").await;
        let tag = settings.read().unwrap().torrent_tag.clone();
        let downloader = mp_download::DownloaderRuntime::assemble(
            downloaders.unwrap(),
            Arc::new(move || tag.clone()),
            ParseOptions::default_shared(),
            ClientDeps {
                sleeper: Arc::new(Quick),
                ..ClientDeps::default()
            },
        )
        .await;
        state.set_downloader(downloader.clone());
        let mediaserver = mp_api::mediaserver::assemble(&auth).await.unwrap();
        state.set_mediaserver(mediaserver.clone());
        let messenger = crate::messages::assemble(&state, &auth, &bus, &shared)
            .await
            .unwrap();
        crate::subscribe_events::register(&state, &auth, &bus);
        crate::assemble_submitter(&state, &auth, &bus, &shared)
            .await
            .unwrap();

        let scheduler = Scheduler::new(config, shared.clone(), ProgressStore::new());
        let outbox = OutboxRecovery::new(OutboxDispatcher::new(
            OutboxStore::new(pool.clone()),
            crate::outbox_handlers(&state, &pool, &bus, &settings, &shared, &messenger),
            shared.clone(),
        ));
        register_jobs(&state, &auth, &bus, &outbox, &scheduler);
        let builtin = plugins::registrations(&state, &auth, &downloader, &mediaserver, &chain);
        ConfigReload {
            state: state.clone(),
            auth: Arc::clone(&auth),
            bus: bus.clone(),
            clock: shared,
            chain,
            downloader,
            mediaserver: MediaServerJob::new(mediaserver, Arc::clone(&auth)),
        }
        .register(crate::config_reload::RetryIntervals::default());
        // 内置插件需要的最高等级。
        let level = tokio::sync::watch::channel(2).1;
        let plugins = crate::plugins::assemble(
            &state,
            &auth,
            &bus,
            messenger.service(),
            &scheduler,
            Some(level.clone()),
            builtin,
        );
        scheduler.init().await.unwrap();
        state.set_scheduler(scheduler.clone());
        crate::messages::attach(&messenger, &scheduler, &bus);
        let storage = crate::local_storage(&settings, scheduler.progress_store()).unwrap();
        let storage = Arc::new(storage);
        state.set_storage(storage.clone());
        let transfer = TransferRuntime::start(&state, &auth, &storage, &bus, &messenger)
            .await
            .unwrap();

        let (interaction, restart) = interact(&state, &auth, &bus, clock.clone()).await;

        crate::plugins::start(&plugins, &interaction, messenger.service(), Some(level));

        let port = serve(&state).await;
        Self {
            state,
            pool,
            clock,
            scheduler,
            transfer,
            bus,
            interaction,
            plugins,
            restart,
            port,
        }
    }

    /// 依次停止，同 `main.rs`。
    async fn stop(&self) {
        self.state.search_runtime().stop.stop();
        self.interaction.receiver.stop().await;
        assert!(self.interaction.drain(PATIENCE).await);
        self.scheduler.stop().await;
        self.transfer.stop().await;
        self.plugins.stop().await;
        self.state.messages().unwrap().stop().await;
        self.bus.stop().await;
    }

    fn advance(&self, seconds: i64) {
        self.clock.advance(SignedDuration::from_secs(seconds));
    }

    /// 执行一次定时任务，等它成功结束；已在后台执行时先等那一次。
    async fn run(&self, job: &str) {
        let until = std::time::Instant::now() + PATIENCE;
        while !self.scheduler.start(job, None).await {
            assert!(std::time::Instant::now() < until, "无法启动 {job}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        loop {
            let progress = self.scheduler.get_progress(job).unwrap();
            match progress.status.as_deref() {
                Some("success") => return,
                Some("running" | "waiting") | None => {}
                _ => panic!("{job}：{progress:?}"),
            }
            assert!(std::time::Instant::now() < until, "{job}：{progress:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 每次推进时钟再执行队列任务，直到没有等待中的搜索。
    async fn search(&self) {
        let queued = "SELECT EXISTS (SELECT 1 FROM subscriptionsearchtask \
                      WHERE state IN ('queued', 'running'))";
        for _ in 0..20 {
            if self.text(queued).await.as_deref() == Some("false") {
                return;
            }
            self.advance(12);
            self.run("subscribe_search_queue").await;
        }
        panic!("搜索没有结束：{:?}", self.task().await);
    }

    async fn http(&self, method: &str, path: &str, token: &str, body: &str) -> Value {
        let (status, reply) = self.exchange(method, path, token, body).await;
        assert_eq!(status, 200, "{method} {path}：{reply}");
        reply
    }

    /// 发一个请求，返回状态码与应答。
    async fn exchange(&self, method: &str, path: &str, token: &str, body: &str) -> (u16, Value) {
        let kind = if body.starts_with(['{', '[']) {
            "application/json"
        } else {
            "application/x-www-form-urlencoded"
        };
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", self.port))
            .await
            .unwrap();
        let request = format!(
            "{method} /api/v1{path} HTTP/1.0\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\
             Content-Type: {kind}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, serde_json::from_str(body).unwrap_or_default())
    }

    /// 首次初始化管理员并登录。
    async fn admin(&self) -> String {
        let account = json!({
            "username": "admin", "password": PASSWORD, "confirm_password": PASSWORD,
            "api_key": "test-api-key-0123456789",
        });
        let account = account.to_string();
        self.http("POST", "/login/initialization", "", &account)
            .await;
        self.login().await
    }

    async fn login(&self) -> String {
        let form = format!("username=admin&password={PASSWORD}");
        let reply = self.http("POST", "/login/access-token", "", &form).await;
        reply["access_token"].as_str().unwrap().to_owned()
    }

    /// 新增订阅，返回编号。
    async fn subscribe(&self, token: &str) -> i64 {
        let body = json!({
            "name": TITLE, "type": "电视剧", "year": YEAR, "media_source": "themoviedb",
            "media_id": "202", "season": 1,
        });
        let reply = self
            .http("POST", "/subscribe/", token, &body.to_string())
            .await;
        assert_eq!(reply["success"], true, "{reply}");
        reply["data"]["id"].as_i64().unwrap()
    }

    /// 第一行第一列，按文字读出。
    async fn text(&self, query: &str) -> Option<String> {
        let query = format!("SELECT ({query})::text");
        sqlx::query_scalar(sqlx::AssertSqlSafe(query))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn count(&self, table: &str) -> i64 {
        let query = format!("SELECT count(*) FROM {table}");
        self.text(&query).await.unwrap().parse().unwrap()
    }

    /// 订阅自身的状态与缺集。
    async fn subscription(&self) -> Option<(String, i64)> {
        sqlx::query_as("SELECT state, lack_episode::int8 FROM subscribe")
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }

    /// 最近一个搜索任务的状态与阶段。
    async fn task(&self) -> (String, String) {
        sqlx::query_as("SELECT state, phase FROM subscriptionsearchtask ORDER BY id DESC LIMIT 1")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// 等到查询返回真。
    async fn wait(&self, what: &str, query: &str) {
        let until = std::time::Instant::now() + PATIENCE;
        while self.text(query).await.as_deref() != Some("true") {
            assert!(std::time::Instant::now() < until, "等待超时：{what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 站点密钥与 Cookie 不出现在活动、任务、Outbox 与历史里。
    async fn assert_no_secrets(&self) {
        for table in [
            "subscribe",
            "subscribehistory",
            "subscribeactivity",
            "subscriptionsearchtask",
            "subscriptionsearchbatch",
            "subscriptionsitebudget",
            "searchsession",
            "outboxmessage",
            "transferhistory",
        ] {
            let rows = format!("SELECT string_agg(row_to_json(t)::text, ',') FROM {table} t");
            let rows = self.text(&rows).await.unwrap_or_default();
            assert!(
                !rows.contains(PASSKEY) && !rows.contains("cookie-000000"),
                "{table}：{rows}"
            );
        }
    }
}

/// 等待下载器列出新任务时的间隔，缩短到毫秒。
#[derive(Debug)]
struct Quick;

impl Sleeper for Quick {
    fn sleep(&self, _: f64) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(Duration::from_millis(5)))
    }
}

/// 搜索链的时钟：与订阅的时钟相同。
struct SearchClock(Arc<ManualClock>);

impl mp_search::ports::Clock for SearchClock {
    fn now(&self) -> Timestamp {
        self.0.now()
    }

    fn tz(&self) -> jiff::tz::TimeZone {
        jiff::tz::TimeZone::system()
    }
}
