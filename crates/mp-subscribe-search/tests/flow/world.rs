//! 队列任务测试的公共部分：可推进的时钟、按场景应答的站点与下载，以及由它们组合出的订阅搜索。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_download::batch::BatchOutcome;
use mp_download::pending::PendingReconciliationResult;
use mp_download::records::pending::build_pending_target_key;
use mp_download::submission::DownloadContext;
use mp_download::submission::TorrentInfo;
use mp_download::submission::context::record_media;
use mp_history::download_failure::DownloadFailureSnapshot;
use mp_history::download_pending::DownloadPendingSnapshot;
use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use mp_runtime::clock::Clock;
use mp_search::ports::{PluginResources, SearchSites, StopFlag};
use mp_search::{SearchChain, SearchDeps, SearchSettings};
use mp_site_access::SearchReport;
use mp_subscribe::chain::{DownloadBatch, SubscribeChain, SubscriptionDownloads};
use mp_subscribe::lookup::BoxFuture;
use mp_subscribe::{SubscribeResult, SubscriptionService};
use mp_subscribe_queue::SearchQueue;
use mp_subscribe_queue::admission::ExecutionAdmission;
use mp_subscribe_queue::queue::TASK_LEASE_SECONDS;
use mp_subscribe_search::{SearchNotifier, SubscriptionSearch};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use crate::chain_support::Fakes;
use crate::downloads::{self, Downloads, title};
use crate::search_support::Stage;
use crate::test_db::TestDb;

/// 场景结束后比较的表；次序决定随机标识的编号。
pub const TABLES: [&str; 8] = [
    "subscriptionsearchbatch",
    "subscriptionsearchtask",
    "subscriptionsitebudget",
    "searchsession",
    "subscribe",
    "subscribehistory",
    "subscribeactivity",
    "outboxmessage",
];

/// 契约里“YYYY-MM-DD HH:MM:SS”形式的时刻按北京时间写出，换成本进程的时区。
pub fn localize(text: &str) -> String {
    const SHAPE: &[u8] = b"0000-00-00 00:00:00";
    let zone = TimeZone::get("Asia/Shanghai").unwrap();
    let bytes = text.as_bytes();
    let (mut out, mut from, mut at) = (String::with_capacity(text.len()), 0, 0);
    while at + SHAPE.len() <= bytes.len() {
        let window = &bytes[at..at + SHAPE.len()];
        let matches = window.iter().zip(SHAPE).all(|(byte, shape)| {
            if *shape == b'0' {
                byte.is_ascii_digit()
            } else {
                byte == shape
            }
        });
        if !matches {
            at += 1;
            continue;
        }
        let local: jiff::civil::DateTime = text[at..at + SHAPE.len()].parse().unwrap();
        let instant = zone.to_timestamp(local).unwrap();
        out.push_str(&text[from..at]);
        out.push_str(&mp_runtime::clock::format_local(instant));
        at += SHAPE.len();
        from = at;
    }
    out.push_str(&text[from..]);
    // 日志与任务说明里只写了时分的恢复时间
    let clock = "2026-12-10T10:00:00Z".parse().unwrap();
    let clock = &mp_runtime::clock::format_local(clock)[11..16];
    for after in [" 才能再搜", " 继续搜索"] {
        out = out.replace(&format!("18:00{after}"), &format!("{clock}{after}"));
    }
    out
}

pub fn contract() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/subscribe_search/flow.json");
    serde_json::from_str(&localize(&std::fs::read_to_string(path).unwrap())).unwrap()
}

/// 可推进的墙上时钟与单调时钟（微秒）。
#[derive(Default)]
pub struct TestClock {
    wall: AtomicI64,
    monotonic: AtomicI64,
}

impl TestClock {
    pub fn set(&self, at: Timestamp) {
        self.wall.store(at.as_microsecond(), Ordering::SeqCst);
        self.monotonic.store(0, Ordering::SeqCst);
    }

    pub fn advance(&self, seconds: i64) {
        self.wall.fetch_add(seconds * 1_000_000, Ordering::SeqCst);
    }

    /// 只推进单调时钟。
    pub fn spend(&self, seconds: i64) {
        self.monotonic
            .fetch_add(seconds * 1_000_000, Ordering::SeqCst);
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn elapsed(&self) -> f64 {
        self.monotonic.load(Ordering::SeqCst) as f64 / 1e6
    }
}

impl Clock for TestClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_microsecond(self.wall.load(Ordering::SeqCst)).unwrap()
    }
}

/// 搜索链的时钟：同一墙上时钟，本进程时区。
struct SearchClock(Arc<TestClock>);

impl mp_search::ports::Clock for SearchClock {
    fn now(&self) -> Timestamp {
        self.0.now()
    }

    fn tz(&self) -> TimeZone {
        TimeZone::system()
    }
}

/// 各用例共用的部件；多个消费者之间共用一份。
pub struct World {
    db: TestDb,
    pub pool: PgPool,
    pub fakes: Arc<Fakes>,
    pub downloads: Arc<Downloads>,
    pub clock: Arc<TestClock>,
    pub contract: Value,
    pub admission: ExecutionAdmission,
    /// 各次提交前核验的结论
    pub authorized: Arc<Mutex<Vec<bool>>>,
}

/// 访问某站某页时先做的事。
#[derive(Default)]
struct Happened(Mutex<HashMap<String, Vec<Value>>>);

/// 站点替身：执行 `during`、推进单调时钟，再由 [`Stage`] 应答，调用按次序记入 [`Fakes`]。
struct Sites {
    stage: Arc<Stage>,
    fakes: Arc<Fakes>,
    clock: Arc<TestClock>,
    pool: PgPool,
    stop: StopFlag,
    happened: Happened,
}

impl Sites {
    /// 取走搜索链在 [`Stage`] 里留下的调用；识别次数没有意义，Python 的媒体识别也不逐次记录。
    fn flush(&self) {
        for call in std::mem::take(&mut *self.stage.calls.lock().unwrap()) {
            if call[0] != "by_meta" {
                self.fakes.record(call);
            }
        }
    }

    async fn act(&self, action: &str) {
        if action == "stop" {
            self.stop.stop();
        } else {
            act(&self.pool, &self.clock, action).await;
        }
    }
}

/// 搜索或提交期间发生的事；其余文字按 SQL 执行。
async fn act(pool: &PgPool, clock: &Arc<TestClock>, action: &str) {
    match action {
        "cancel" => assert!(cancel(pool, clock).await),
        "takeover" => takeover(pool, clock).await,
        "panic" => panic!("站点程序出错"),
        statement => run_sql(pool, statement).await,
    }
}

/// 租约过期后由另一个执行者认领。
async fn takeover(pool: &PgPool, clock: &Arc<TestClock>) {
    clock.advance(TASK_LEASE_SECONDS + 1);
    let queue = SearchQueue::new(pool.clone(), clock.clone());
    let taken = queue.claim_next("另一个进程", TASK_LEASE_SECONDS).await;
    assert_eq!(taken.unwrap().unwrap().attempt_count, 2);
}

impl SearchSites for Sites {
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        self.stage.indexers()
    }

    fn search<'a>(
        &'a self,
        site: &'a Value,
        keyword: &'a str,
        mtype: Option<MediaType>,
        page: i64,
    ) -> BoxFuture<'a, SearchReport> {
        Box::pin(async move {
            let seconds = self.stage.scenario["search_seconds"].as_i64();
            self.clock.spend(seconds.unwrap_or(0));
            let key = format!("{}:{page}", site["id"]);
            let actions = self.happened.0.lock().unwrap().remove(&key);
            for action in actions.into_iter().flatten() {
                self.act(action.as_str().unwrap()).await;
            }
            self.flush();
            let report = SearchSites::search(&*self.stage, site, keyword, mtype, page).await;
            self.flush();
            report
        })
    }

    fn page_size(&self, site: &Value, keyword: &str) -> Option<i64> {
        self.stage.page_size(site, keyword)
    }

    fn cooldown(&self, site: &Value) -> f64 {
        self.stage.cooldown(site)
    }
}

impl PluginResources for Sites {
    fn search<'a>(
        &'a self,
        keyword: &'a str,
        mtype: Option<MediaType>,
        page: i64,
    ) -> BoxFuture<'a, Vec<TorrentInfo>> {
        let found = PluginResources::search(&*self.stage, keyword, mtype, page);
        self.flush();
        found
    }
}

/// 取消最近的批次。
pub async fn cancel(pool: &PgPool, clock: &Arc<TestClock>) -> bool {
    let batch: String =
        sqlx::query_scalar("SELECT batch_id FROM subscriptionsearchbatch ORDER BY id DESC LIMIT 1")
            .fetch_one(pool)
            .await
            .unwrap();
    let queue = SearchQueue::new(pool.clone(), clock.clone());
    queue.request_cancel(&batch).await.unwrap()
}

pub async fn run_sql(pool: &PgPool, statement: &str) {
    sqlx::query(AssertSqlSafe(statement.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

/// 在 [`Downloads`] 之上加入待确认记录、下载冷却与提交前核验。
struct FlowDownloads {
    fakes: Arc<Fakes>,
    inner: Arc<Downloads>,
    pool: PgPool,
    clock: Arc<TestClock>,
    authorized: Arc<Mutex<Vec<bool>>>,
}

impl FlowDownloads {
    fn pending(&self, field: &str) -> Vec<DownloadPendingSnapshot> {
        let listed = self.fakes.field(field);
        let listed = listed.as_array().into_iter().flatten();
        listed
            .map(|spec| {
                let media = self.inner.media(spec["target"].as_str().unwrap());
                let episodes = spec["episodes"].as_array();
                DownloadPendingSnapshot {
                    pending_key: "k".to_owned(),
                    target_key: build_pending_target_key(Some(&record_media(&media))),
                    submitted_at: "x".to_owned(),
                    expires_at: "y".to_owned(),
                    media_type: spec["media_type"].as_str().map(str::to_owned),
                    title: None,
                    year: None,
                    media_source: None,
                    media_id: None,
                    season: spec["season"].as_i64(),
                    episodes: episodes
                        .map(|items| items.iter().map(|item| item.as_i64().unwrap()).collect()),
                    downloader: None,
                    hashes: Vec::new(),
                    torrent_name: None,
                    source: None,
                    subscription_id: spec["subscription_id"].as_i64(),
                    payload: None,
                    last_checked_at: None,
                }
            })
            .collect()
    }
}

impl SubscriptionDownloads for FlowDownloads {
    fn reconcile_pending<'a>(
        &'a self,
        target_keys: Option<&'a [String]>,
        subscription_id: Option<i64>,
    ) -> BoxFuture<'a, SubscribeResult<PendingReconciliationResult>> {
        let waiting = self.pending("pending");
        let result = self.inner.reconcile_pending(target_keys, subscription_id);
        Box::pin(async move {
            Ok(PendingReconciliationResult {
                still_pending: waiting,
                ..result.await?
            })
        })
    }

    fn list_pending<'a>(
        &'a self,
        target_keys: &'a [String],
    ) -> BoxFuture<'a, Vec<DownloadPendingSnapshot>> {
        self.fakes.record(json!(["pending_list", target_keys]));
        let listed = self.pending("listed");
        Box::pin(async move { listed })
    }

    fn clear_pending<'a>(&'a self, media: &'a MediaInfo) -> BoxFuture<'a, ()> {
        self.inner.clear_pending(media)
    }

    fn cooldowns<'a>(
        &'a self,
        contexts: &'a [DownloadContext],
        source: &'a str,
        downloader: Option<&'a str>,
    ) -> BoxFuture<'a, HashMap<String, DownloadFailureSnapshot>> {
        let titles: Vec<Value> = contexts.iter().map(title).collect();
        self.fakes
            .record(json!(["cooldowns", titles, source, downloader]));
        let cooling = self.fakes.field("cooling");
        let found = contexts.iter().filter_map(|context| {
            let record = cooling.get(title(context).as_str()?)?;
            let text = |value: &Value| value.as_str().map(str::to_owned);
            let failure = DownloadFailureSnapshot {
                fingerprint: String::new(),
                error_message: text(&record[0]),
                next_retry_at: text(&record[1]),
            };
            let key = context.torrent.as_ref()?.get("search_resource_id")?;
            Some((key.as_str()?.to_owned(), failure))
        });
        let found = found.collect();
        Box::pin(async { found })
    }

    fn batch_download<'a>(
        &'a self,
        batch: DownloadBatch<'a>,
    ) -> BoxFuture<'a, SubscribeResult<BatchOutcome>> {
        // 场景给出 `submitting` 时先执行其中的动作，再像真实提交链一样在添加前核验
        let submitting = self.fakes.field("submitting");
        Box::pin(async move {
            if let Some(actions) = submitting.as_array() {
                for action in actions {
                    act(&self.pool, &self.clock, action.as_str().unwrap()).await;
                }
                let allowed = batch.governance.authorize().await;
                self.authorized.lock().unwrap().push(allowed);
                if !allowed {
                    assert!(batch.governance.cancelled(), "核验未通过后本批应停止");
                    return Ok(BatchOutcome {
                        downloaded: Vec::new(),
                        no_exists: Some(batch.no_exists),
                        contexts: batch.contexts,
                    });
                }
            }
            self.inner.batch_download(batch).await
        })
    }
}

/// 记录手动搜索的提示。
struct Notices(Arc<Fakes>);

impl SearchNotifier for Notices {
    fn notify(&self, message: &str, warning: bool) {
        let level = if warning { "warning" } else { "info" };
        self.0.record(json!([
            "notify",
            message,
            "订阅搜索",
            "system",
            "订阅",
            level
        ]));
    }
}

/// 一个进程的订阅搜索：执行准入由 [`World`] 给出。
pub struct Process {
    pub search: SubscriptionSearch,
    sites: Arc<Sites>,
}

impl Process {
    /// 丢掉没有随站点访问一起记下的识别调用，保留其余调用。
    pub fn flush(&self) {
        self.sites.flush();
    }
}

impl World {
    pub async fn new(name: &str) -> Self {
        crate::logs::install();
        let contract = contract();
        let db = TestDb::create(name).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let fakes = Fakes::new(&contract);
        let downloads = Downloads::new(&fakes, &contract);
        Self {
            db,
            pool,
            fakes,
            downloads,
            clock: Arc::default(),
            contract,
            admission: ExecutionAdmission::default(),
            authorized: Arc::default(),
        }
    }

    /// 测试数据库的地址，供另开的进程连接。
    #[allow(dead_code)]
    pub const fn db(&self) -> &TestDb {
        &self.db
    }

    /// 契约里的一个场景。
    pub fn scenario(&self, name: &str) -> Value {
        let scenarios = self.contract["scenarios"].as_array().unwrap();
        let found = scenarios.iter().find(|scenario| scenario["name"] == name);
        found.unwrap_or_else(|| panic!("没有场景 {name}")).clone()
    }

    /// 正在执行的场景。
    pub fn scenario_now(&self) -> Value {
        self.scenario(self.fakes.field("name").as_str().unwrap())
    }

    /// 清空各表、写种子行并回到起始时刻。
    pub async fn begin(&self, scenario: &Value) {
        for table in TABLES {
            run_sql(&self.pool, &format!("TRUNCATE {table} RESTART IDENTITY")).await;
        }
        run_sql(&self.pool, "DELETE FROM systemconfig").await;
        for field in ["before", "seed"] {
            for statement in scenario[field].as_array().into_iter().flatten() {
                run_sql(&self.pool, statement.as_str().unwrap()).await;
            }
        }
        for (key, value) in scenario["config"].as_object().into_iter().flatten() {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, $2::text::json)")
                .bind(key)
                .bind(value.to_string())
                .execute(&self.pool)
                .await
                .unwrap();
        }
        self.clock
            .set(self.contract["start"].as_str().unwrap().parse().unwrap());
        self.fakes.begin(scenario);
        self.downloads.begin();
        self.authorized.lock().unwrap().clear();
    }

    fn subscribe_chain(&self) -> SubscribeChain {
        let base = downloads::chain(&self.pool, &self.fakes, &self.downloads, &self.contract);
        let policy = downloads::policy(&self.contract["policy"]);
        SubscribeChain {
            service: SubscriptionService::new(
                self.pool.clone(),
                self.clock.clone(),
                self.fakes.publisher(),
                Arc::new(move || Some(policy.clone())),
            ),
            downloads: Some(Arc::new(FlowDownloads {
                fakes: Arc::clone(&self.fakes),
                inner: Arc::clone(&self.downloads),
                pool: self.pool.clone(),
                clock: Arc::clone(&self.clock),
                authorized: Arc::clone(&self.authorized),
            })),
            ..base
        }
    }

    fn search_chain(&self, scenario: &Value) -> (SearchChain, Arc<Sites>) {
        let mut scenario = scenario.clone();
        scenario["by_meta"] = self.contract["by_meta"].clone();
        let limit = scenario["settings"]["limit"].as_i64().unwrap_or(3);
        let stage = Stage::new(&scenario);
        let stop = StopFlag::default();
        let happened: HashMap<String, Vec<Value>> = scenario["during"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(key, actions)| (key.clone(), actions.as_array().unwrap().clone()))
            .collect();
        let sites = Arc::new(Sites {
            stage: Arc::clone(&stage),
            fakes: Arc::clone(&self.fakes),
            clock: Arc::clone(&self.clock),
            pool: self.pool.clone(),
            stop: stop.clone(),
            happened: Happened(Mutex::new(happened)),
        });
        let settings = SearchSettings {
            resource_pages: 1,
            max_name_limit: limit,
            multiple_name: false,
            threadpool: 1,
        };
        let mut deps = SearchDeps::new(
            sites.clone(),
            stage.clone(),
            stage.clone(),
            stage.clone(),
            Arc::new(move || settings),
        );
        deps.plugins = sites.clone();
        deps.sleeper = stage;
        deps.clock = Arc::new(SearchClock(Arc::clone(&self.clock)));
        deps.stop = stop;
        (SearchChain::new(deps), sites)
    }

    /// 按场景组合一个进程；`admission` 相同的进程不会同时处理同一订阅。
    pub fn process(&self, scenario: &Value) -> Process {
        let (search, sites) = self.search_chain(scenario);
        let clock = Arc::clone(&self.clock);
        Process {
            search: SubscriptionSearch {
                chain: self.subscribe_chain(),
                search,
                clock: self.clock.clone(),
                monotonic: Arc::new(move || clock.elapsed()),
                admission: self.admission.clone(),
                consumer: Arc::default(),
                notifier: Arc::new(Notices(Arc::clone(&self.fakes))),
                jitter: Arc::new(|| 7),
            },
            sites,
        }
    }

    pub fn queue(&self) -> SearchQueue {
        SearchQueue::new(self.pool.clone(), self.clock.clone())
    }
}
