//! 刷新测试的公共部分：按场景应答的站点、内存里的排程、可控时钟与由替身组合出的刷新服务。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_download::batch::BatchOutcome;
use mp_download::pending::PendingReconciliationResult;
use mp_download::submission::DownloadContext;
use mp_download::submission::context::TorrentInfo;
use mp_history::download_pending::DownloadPendingSnapshot;
use mp_meta::{ParseOptions, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_rss::torrents::{CacheKind, SiteFact, SiteRefresh};
use mp_runtime::clock::Clock;
use mp_subscribe::SubscribeResult;
use mp_subscribe::candidates::CandidateGroups;
use mp_subscribe::chain::{DownloadBatch, SubscriptionDownloads};
use mp_subscribe::lookup::BoxFuture;
use mp_subscribe::metadata::CheckHost;
use mp_subscribe::round::ActivityService;
use mp_subscribe_refresh::ports::{RefreshSites, ScheduleStore};
use mp_subscribe_refresh::{MatchRound, MatchShared, RefreshService};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::chain_support::{Fakes, Port};
use crate::downloads::{self, Downloads};
use crate::scenario::{self, FixedClock};
use crate::test_db::TestDb;

pub fn contract(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/subscribe_refresh")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 契约里的一个候选。
pub fn candidate(spec: &Value, media: &Value) -> DownloadContext {
    let torrent = TorrentInfo::from_dict(spec["torrent"].as_object().unwrap());
    let title = torrent.title().unwrap_or_default();
    let subtitle = torrent.description();
    let meta = parse_metainfo(&title, subtitle.as_deref(), None, &ParseOptions::default());
    let key = spec["media"].as_str();
    let media = key.map(|key| {
        let mut media = MediaInfo::from_dict(media[key].as_object().unwrap()).unwrap();
        media.clear();
        media
    });
    let source = spec["source"].as_str();
    let source = source.or_else(|| Some(key?.split_once(':')?.0));
    DownloadContext {
        meta: Some(meta),
        candidate_recognized: media.is_some(),
        media,
        torrent: Some(torrent),
        media_recognize_fail_count: spec["fails"].as_i64().unwrap_or(0),
        match_source: source.unwrap_or("unknown").to_owned(),
        ..DownloadContext::default()
    }
}

pub fn candidates(specs: &Value, media: &Value) -> Vec<DownloadContext> {
    let specs = specs.as_array().unwrap().iter();
    specs.map(|spec| candidate(spec, media)).collect()
}

pub fn groups(raw: &Value, media: &Value) -> CandidateGroups {
    let raw = raw.as_array().unwrap().iter();
    raw.map(|group| {
        let domain = group[0].as_str().unwrap().to_owned();
        (domain, candidates(&group[1], media))
    })
    .collect()
}

/// 在 [`Downloads`] 之前记下提交时各资源的匹配依据。
struct Observed {
    fakes: Arc<Fakes>,
    inner: Arc<Downloads>,
}

impl SubscriptionDownloads for Observed {
    fn reconcile_pending<'a>(
        &'a self,
        target_keys: Option<&'a [String]>,
        subscription_id: Option<i64>,
    ) -> BoxFuture<'a, SubscribeResult<PendingReconciliationResult>> {
        self.inner.reconcile_pending(target_keys, subscription_id)
    }

    fn list_pending<'a>(
        &'a self,
        target_keys: &'a [String],
    ) -> BoxFuture<'a, Vec<DownloadPendingSnapshot>> {
        self.inner.list_pending(target_keys)
    }

    fn clear_pending<'a>(&'a self, media: &'a MediaInfo) -> BoxFuture<'a, ()> {
        self.inner.clear_pending(media)
    }

    fn batch_download<'a>(
        &'a self,
        batch: DownloadBatch<'a>,
    ) -> BoxFuture<'a, SubscribeResult<BatchOutcome>> {
        let view = |context: &DownloadContext| {
            let torrent = context.torrent.as_ref().unwrap();
            let media = context.media.as_ref().unwrap();
            let (source, id) = media.identity().unwrap();
            json!([
                torrent.title(),
                torrent
                    .get("pri_order")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                context.match_source,
                context.candidate_recognized,
                context.media_info_is_target,
                source,
                id,
                media.get("episode_group"),
            ])
        };
        let views: Vec<Value> = batch.contexts.iter().map(view).collect();
        self.fakes.record(json!(["contexts", views]));
        self.inner.batch_download(batch)
    }
}

/// 站点一次刷新的行为。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Visit {
    /// 按场景应答。
    Answer,
    /// 一直没有响应。
    Hang,
    /// 任务恐慌。
    Panic,
}

/// 按场景应答的站点，记录每次访问的时刻。
pub struct Sites {
    pub fakes: Arc<Fakes>,
    pub media: Value,
    pub all: Value,
    pub clock: Arc<TestClock>,
    pub visits: Mutex<Vec<(i64, Timestamp)>>,
    pub behaviour: Mutex<HashMap<i64, Visit>>,
    /// 写回缓存的重新识别结论：标题、是否识别出来与失败次数。
    pub remembered: Mutex<Vec<(String, bool, i64)>>,
}

impl Sites {
    pub fn set(&self, site_id: i64, visit: Visit) {
        self.behaviour.lock().unwrap().insert(site_id, visit);
    }

    /// 访问过的站点编号。
    pub fn visited(&self) -> Vec<i64> {
        self.visits.lock().unwrap().iter().map(|v| v.0).collect()
    }

    /// 取走访问记录。
    pub fn take(&self) -> Vec<(i64, Timestamp)> {
        std::mem::take(&mut *self.visits.lock().unwrap())
    }

    fn resource(&self, id: i64) -> Option<Value> {
        self.fakes.field("resources").get(id.to_string()).cloned()
    }
}

fn status(name: &str) -> &'static str {
    let known = ["success", "failed", "deferred", "unknown", "timeout"];
    known.into_iter().find(|known| *known == name).unwrap()
}

/// 事实的内部形式。
fn site_fact(fact: &Value) -> SiteFact {
    let count = |name: &str| fact[name].as_u64().map(|n| usize::try_from(n).unwrap());
    SiteFact {
        id: fact["id"].clone(),
        name: fact["name"].clone(),
        status: status(fact["status"].as_str().unwrap()),
        attempted: fact["attempted"] == true,
        retry_after: fact["retry_after"].as_f64().unwrap(),
        candidates: count("candidates"),
        new_candidates: count("new_candidates"),
        seconds: fact["seconds"].as_f64(),
    }
}

/// 带有各种凭据的错误文本，任何日志与活动里都不得出现。
pub const LEAK: &str =
    "error for url (https://a.example/rss?passkey=SECRETKEY&uid=1) magnet:?xt=urn:btih:SECRETKEY";

impl RefreshSites for Sites {
    fn indexers<'a>(&'a self, sites: &'a [i64]) -> BoxFuture<'a, Result<Vec<Value>, String>> {
        self.fakes.record(json!(["indexers", sites]));
        if self.fakes.field("indexers_error") == true {
            return Box::pin(async { Err(LEAK.to_owned()) });
        }
        let configured = self.fakes.field("config")["RssSites"].clone();
        let selected = if sites.is_empty() {
            configured
        } else {
            json!(sites)
        };
        let selected = selected.as_array().cloned().unwrap_or_default();
        let listed = match self.fakes.field("indexers") {
            Value::Null => self.all.clone(),
            listed => listed,
        };
        let mut listed = listed.as_array().unwrap().clone();
        listed.retain(|site| selected.is_empty() || selected.contains(&site["id"]));
        Box::pin(async move { Ok(listed) })
    }

    fn refresh<'a>(
        &'a self,
        indexer: &'a Value,
        kind: CacheKind,
    ) -> BoxFuture<'a, Result<SiteRefresh, String>> {
        let id = indexer["id"].as_i64().unwrap();
        let kind = match kind {
            CacheKind::Spider => "spider",
            CacheKind::Rss => "rss",
        };
        self.fakes.record(json!(["refresh_site", id, kind]));
        self.visits.lock().unwrap().push((id, self.clock.now()));
        let behaviour = self.behaviour.lock().unwrap().get(&id).copied();
        Box::pin(async move {
            match behaviour.unwrap_or(Visit::Answer) {
                Visit::Answer => {}
                Visit::Hang => std::future::pending::<()>().await,
                Visit::Panic => panic!("{LEAK}"),
            }
            let found = self.resource(id).unwrap();
            if found == "error" {
                return Err(LEAK.to_owned());
            }
            Ok(SiteRefresh {
                domain: indexer["domain"].as_str().unwrap().to_owned(),
                contexts: candidates(&found["candidates"], &self.media),
                fact: site_fact(&found["fact"]),
            })
        })
    }

    fn candidates(&self, _kind: CacheKind) -> BoxFuture<'_, Result<CandidateGroups, String>> {
        self.fakes.record(json!(["candidates"]));
        let failed = self.fakes.field("candidates_error") == true;
        Box::pin(async move {
            if failed {
                return Err("缓存读取失败".to_owned());
            }
            let sites = self.all.as_array().unwrap().iter();
            Ok(sites
                .filter_map(|site| {
                    let found = self.resource(site["id"].as_i64().unwrap())?;
                    let specs = found.get("candidates")?;
                    let domain = site["domain"].as_str().unwrap().to_owned();
                    Some((domain, candidates(specs, &self.media)))
                })
                .collect())
        })
    }

    fn remember<'a>(
        &'a self,
        contexts: &'a [DownloadContext],
        _kind: CacheKind,
    ) -> BoxFuture<'a, Result<usize, String>> {
        let seen = contexts.iter().map(|context| {
            let title = context.torrent.as_ref().and_then(TorrentInfo::title);
            (
                title.unwrap_or_default(),
                context.candidate_recognized,
                context.media_recognize_fail_count,
            )
        });
        self.remembered.lock().unwrap().extend(seen);
        Box::pin(async { Ok(contexts.len()) })
    }
}

/// 内存里的排程快照。
#[derive(Default)]
pub struct Store {
    pub saved: Mutex<Option<Value>>,
    pub broken: AtomicBool,
}

impl ScheduleStore for Store {
    fn load(&self) -> Result<Option<Value>, String> {
        if self.broken.load(Ordering::SeqCst) {
            return Err("磁盘故障".to_owned());
        }
        Ok(self.saved.lock().unwrap().clone())
    }

    fn save(&self, snapshot: &Value) -> Result<(), String> {
        if self.broken.load(Ordering::SeqCst) {
            return Err("磁盘故障".to_owned());
        }
        *self.saved.lock().unwrap() = Some(snapshot.clone());
        Ok(())
    }
}

/// 可控时钟（微秒）。
#[derive(Default)]
pub struct TestClock(AtomicI64);

impl TestClock {
    #[allow(clippy::cast_possible_truncation)]
    pub fn set(&self, seconds: f64) {
        self.0.store((seconds * 1e6) as i64, Ordering::SeqCst);
    }

    pub fn advance(&self, seconds: i64) {
        self.0.fetch_add(seconds * 1_000_000, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_microsecond(self.0.load(Ordering::SeqCst)).unwrap()
    }
}

/// 记录进度；进度文字以 `stop_at` 开头时开始停机。
pub struct Host {
    pub fakes: Arc<Fakes>,
    pub stop_at: Option<String>,
    pub stopped: AtomicBool,
}

impl CheckHost for Host {
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>) {
        self.fakes.record(json!(["progress", value, text, data]));
        if self.stop_at.as_ref().is_some_and(|at| text.starts_with(at)) {
            self.stopped.store(true, Ordering::SeqCst);
        }
    }
}

/// 一套刷新服务与它的全部替身。
pub struct Stage {
    _db: TestDb,
    pub pool: PgPool,
    pub fakes: Arc<Fakes>,
    pub downloads: Arc<Downloads>,
    pub sites: Arc<Sites>,
    pub store: Arc<Store>,
    pub clock: Arc<TestClock>,
    pub service: RefreshService,
}

impl Stage {
    pub async fn new(name: &str, contract: &Value) -> Self {
        let db = TestDb::create(name).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let fakes = Fakes::new(contract);
        let downloads = Downloads::new(&fakes, contract);
        let mut chain = downloads::chain(&pool, &fakes, &downloads, contract);
        chain.downloads = Some(Arc::new(Observed {
            fakes: Arc::clone(&fakes),
            inner: Arc::clone(&downloads),
        }));
        let clock = Arc::new(TestClock::default());
        let sites = Arc::new(Sites {
            fakes: Arc::clone(&fakes),
            media: contract["media"].clone(),
            all: contract["sites"].clone(),
            clock: Arc::clone(&clock),
            visits: Mutex::default(),
            behaviour: Mutex::default(),
            remembered: Mutex::default(),
        });
        let store = Arc::new(Store::default());
        let service = RefreshService {
            round: MatchRound {
                chain,
                activity: ActivityService::new(pool.clone(), Arc::new(FixedClock)),
                shared: MatchShared::default(),
                sites: sites.clone(),
                kind: CacheKind::Spider,
            },
            sites: sites.clone(),
            store: store.clone(),
            clock: clock.clone(),
            timezone: TimeZone::get("Asia/Shanghai").unwrap(),
            kind: CacheKind::Spider,
        };
        Self {
            _db: db,
            pool,
            fakes,
            downloads,
            sites,
            store,
            clock,
            service,
        }
    }

    /// 清空各表并进入场景。
    pub async fn begin(&self, scenario: &Value) {
        scenario::reset(&self.pool, scenario).await;
        self.fakes.begin(scenario);
        self.downloads.begin();
        self.sites.take();
        self.sites.behaviour.lock().unwrap().clear();
        self.store.broken.store(false, Ordering::SeqCst);
        *self.store.saved.lock().unwrap() =
            Some(scenario["schedule"].clone()).filter(|saved| !saved.is_null());
    }

    pub fn host(&self) -> Host {
        Host {
            fakes: Arc::clone(&self.fakes),
            stop_at: None,
            stopped: AtomicBool::new(false),
        }
    }

    /// 媒体库替身换成给定端口。
    pub fn port(&self) -> Port {
        Port(Arc::clone(&self.fakes))
    }
}
