//! 并发分发、取消、停止与失败隔离。

mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mp_download::submission::TorrentInfo;
use mp_meta::MediaType;
use mp_search::error::SearchError;
use mp_search::pagination::{PageSearch, SitePages};
use mp_search::ports::{AcquireError, BudgetClaim, Observation, SearchSites, SiteBudget, StopFlag};
use mp_search::{ProviderRequest, SearchChain, SearchDeps, SearchSettings};
use mp_site_access::{SearchOutcome, SearchReport};
use mp_torrent::transport::BoxFuture;
use serde_json::{Value, json};
use support::Stage;

/// 每个站点的应答方式。
#[derive(Clone, Copy)]
enum Act {
    /// 若干毫秒后返回一条资源
    After(u64),
    /// 永不返回
    Hang,
    /// 站点失败
    Fail,
    /// 请求内部崩溃
    Panic,
}

#[derive(Default)]
struct Sites {
    acts: HashMap<i64, Act>,
    page_size: Option<i64>,
    order: Mutex<Vec<(i64, i64)>>,
    running: Arc<AtomicUsize>,
    peak: AtomicUsize,
}

struct Running(Arc<AtomicUsize>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl SearchSites for Sites {
    fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        let mut ids: Vec<i64> = self.acts.keys().copied().collect();
        ids.sort_unstable();
        Box::pin(async move {
            Ok(ids
                .into_iter()
                .map(|id| json!({"id": id, "name": format!("站点{id}")}))
                .collect())
        })
    }

    fn search<'a>(
        &'a self,
        site: &'a Value,
        _keyword: &'a str,
        _mtype: Option<MediaType>,
        page: i64,
    ) -> BoxFuture<'a, SearchReport> {
        Box::pin(async move {
            let id = site["id"].as_i64().unwrap();
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            let _running = Running(Arc::clone(&self.running));
            self.peak.fetch_max(now, Ordering::SeqCst);
            self.order.lock().unwrap().push((id, page));
            let mut report = SearchReport {
                torrents: Vec::new(),
                attempted: true,
                outcome: SearchOutcome::Success,
                error: None,
                raw_count: Some(1),
                has_more: None,
            };
            match self.acts[&id] {
                Act::After(wait) => tokio::time::sleep(Duration::from_millis(wait)).await,
                Act::Hang => std::future::pending().await,
                Act::Panic => panic!("合成的崩溃"),
                Act::Fail => {
                    report.outcome = SearchOutcome::Error;
                    report.error = Some("失败".to_owned());
                    return report;
                }
            }
            let torrent = json!({"site": id, "site_name": format!("站点{id}"), "title": format!("T{id}-{page}")});
            report.torrents.push(torrent.as_object().unwrap().clone());
            report
        })
    }

    fn page_size(&self, _site: &Value, _keyword: &str) -> Option<i64> {
        self.page_size
    }

    fn cooldown(&self, _site: &Value) -> f64 {
        0.0
    }
}

fn sites(acts: &[(i64, Act)]) -> Sites {
    Sites {
        acts: acts.iter().copied().collect(),
        ..Sites::default()
    }
}

struct Bench {
    sites: Arc<Sites>,
    stage: Arc<Stage>,
    stop: StopFlag,
    chain: SearchChain,
}

fn bench(sites: Sites, threadpool: usize, pages: i64) -> Bench {
    let sites = Arc::new(sites);
    let stage = Stage::new(&json!({"budget": {}}));
    let mut deps = SearchDeps::new(
        Arc::clone(&sites) as _,
        Arc::clone(&stage) as _,
        Arc::clone(&stage) as _,
        Arc::clone(&stage) as _,
        Arc::new(move || SearchSettings {
            resource_pages: pages,
            max_name_limit: 3,
            multiple_name: false,
            threadpool,
        }),
    );
    let stop = StopFlag::default();
    deps.stop = stop.clone();
    Bench {
        sites,
        stage,
        stop,
        chain: SearchChain::new(deps),
    }
}

const REQUEST: ProviderRequest<'static> = ProviderRequest {
    keyword: "词",
    media: None,
    sites: &[],
    page: 0,
    by_imdb_id: false,
    mtype: None,
};

fn titles(torrents: &[TorrentInfo]) -> Vec<String> {
    torrents.iter().filter_map(TorrentInfo::title).collect()
}

impl Bench {
    fn calls(&self, kind: &str) -> Vec<Value> {
        let calls = self.stage.calls.lock().unwrap();
        calls
            .iter()
            .filter(|call| call[0] == kind)
            .cloned()
            .collect()
    }

    /// 等待在途请求全部结束。
    async fn settled(&self) {
        for _ in 0..100 {
            if self.sites.running.load(Ordering::SeqCst) == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("在途请求没有中止");
    }

    fn progress_ended(&self) -> bool {
        self.stage.progress().as_array().unwrap().last() == Some(&json!(["end"]))
    }
}

#[tokio::test(start_paused = true)]
async fn sites_run_in_parallel_up_to_the_limit() {
    let acts: Vec<(i64, Act)> = (1..=5).map(|id| (id, Act::After(100))).collect();
    let bench = bench(sites(&acts), 2, 1);
    let started = tokio::time::Instant::now();
    let found = bench
        .chain
        .search_all_sites(REQUEST, &mut |_| {})
        .await
        .unwrap();
    assert_eq!(found.len(), 5);
    assert_eq!(bench.sites.peak.load(Ordering::SeqCst), 2);
    // 五个站点、两个名额、每站 100 毫秒：三轮。
    assert_eq!(started.elapsed().as_millis() / 10, 30);

    let bench = self::bench(sites(&acts), 0, 1);
    bench
        .chain
        .search_all_sites(REQUEST, &mut |_| {})
        .await
        .unwrap();
    assert_eq!(bench.sites.peak.load(Ordering::SeqCst), 5, "0 表示不限制");
}

#[tokio::test(start_paused = true)]
async fn results_are_published_as_sites_finish() {
    let bench = bench(
        sites(&[
            (1, Act::After(500)),
            (2, Act::After(10)),
            (3, Act::After(100)),
        ]),
        0,
        1,
    );
    let mut order = Vec::new();
    let found = bench
        .chain
        .search_all_sites(REQUEST, &mut |event| {
            if event.fields["type"] == "append" {
                order.push(event.fields["site_id"].as_i64().unwrap());
            }
        })
        .await
        .unwrap();
    assert_eq!(order, [2, 3, 1]);
    assert_eq!(titles(&found), ["T2-0", "T3-0", "T1-0"]);
}

#[tokio::test(start_paused = true)]
async fn failing_sites_do_not_affect_others() {
    let bench = bench(
        sites(&[
            (1, Act::Fail),
            (2, Act::After(10)),
            (3, Act::Panic),
            (4, Act::After(20)),
        ]),
        2,
        1,
    );
    let mut events = 0;
    let found = bench
        .chain
        .search_all_sites(REQUEST, &mut |_| events += 1)
        .await
        .unwrap();
    assert_eq!(titles(&found), ["T2-0", "T4-0"]);
    assert_eq!(events, 5, "失败和崩溃的站点也计入进度");
    assert!(bench.progress_ended());

    // 订阅搜索：崩溃的请求归还租约，其余站点照常收口。
    let budgeted = bench
        .chain
        .clone()
        .with_budget(Arc::clone(&bench.stage) as _);
    let found = budgeted
        .search_all_sites(REQUEST, &mut |_| {})
        .await
        .unwrap();
    assert_eq!(titles(&found), ["T2-0", "T4-0"]);
    assert_eq!(bench.calls("abandon"), [json!(["abandon", 3, "t3"])]);
    assert_eq!(bench.calls("finish").len(), 3);
}

#[tokio::test(start_paused = true)]
async fn pages_of_one_site_are_serial_and_queue_behind_other_sites() {
    let mut fake = sites(&[
        (1, Act::After(10)),
        (2, Act::After(10)),
        (3, Act::After(10)),
    ]);
    fake.page_size = Some(1);
    let bench = bench(fake, 1, 2);
    bench
        .chain
        .search_all_sites(REQUEST, &mut |_| {})
        .await
        .unwrap();
    assert_eq!(
        *bench.sites.order.lock().unwrap(),
        [(1, 0), (2, 0), (3, 0), (1, 1), (2, 1), (3, 1)]
    );
}

#[tokio::test(start_paused = true)]
async fn dropping_the_search_cancels_requests_and_returns_leases() {
    let bench = bench(
        sites(&[
            (1, Act::After(10)),
            (2, Act::Hang),
            (3, Act::Hang),
            (4, Act::Hang),
        ]),
        2,
        1,
    );
    let chain = bench
        .chain
        .clone()
        .with_budget(Arc::clone(&bench.stage) as _);
    let mut found = Vec::new();
    let mut sink = |event: mp_search::ProviderEvent| found.extend(titles(&event.items));
    let search = chain.search_all_sites(REQUEST, &mut sink);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), search)
            .await
            .is_err()
    );
    bench.settled().await;
    assert_eq!(found, ["T1-0"]);
    assert!(bench.progress_ended());
    let mut abandoned = bench.calls("abandon");
    abandoned.sort_by_key(|call| call[1].as_i64());
    assert_eq!(
        abandoned,
        [json!(["abandon", 2, "t2"]), json!(["abandon", 3, "t3"])]
    );
    assert_eq!(bench.calls("finish").len(), 1);
    // 排队中的站点不再请求，也没有认领租约。
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(bench.sites.order.lock().unwrap().len(), 3);
    assert_eq!(bench.calls("acquire").len(), 3);
}

#[tokio::test(start_paused = true)]
async fn dropping_a_stream_publishes_no_completion() {
    let bench = bench(sites(&[(1, Act::After(10)), (2, Act::Hang)]), 0, 1);
    let media = json!({"type": "电影", "title": "词", "names": ["词"], "tmdb_id": 1});
    let plan = mp_search::MediaSearchPlan {
        media: support::media(&media).unwrap(),
        ..mp_search::MediaSearchPlan::default()
    };
    let mut stages = Vec::new();
    let mut sink = |event: serde_json::Map<String, Value>| stages.push(event["stage"].clone());
    let search = bench.chain.stream(&plan, &mut sink);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), search)
            .await
            .is_err()
    );
    bench.settled().await;
    assert_eq!(stages, ["searching", "searching"]);
    assert!(bench.progress_ended());
}

#[tokio::test(start_paused = true)]
async fn stopping_the_service_keeps_received_results() {
    let bench = bench(sites(&[(1, Act::After(10)), (2, Act::Hang)]), 0, 1);
    let stop = bench.stop.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        stop.stop();
    });
    let chain = bench
        .chain
        .clone()
        .with_budget(Arc::clone(&bench.stage) as _);
    let found = chain.search_all_sites(REQUEST, &mut |_| {}).await.unwrap();
    assert_eq!(titles(&found), ["T1-0"]);
    bench.settled().await;
    assert_eq!(bench.calls("abandon"), [json!(["abandon", 2, "t2"])]);
}

/// 认领总是失败的预算。
struct Refusing(AcquireError);

impl SiteBudget for Refusing {
    fn pending_site_ids(&self) -> Option<Vec<i64>> {
        None
    }

    fn acquire(&self, _: i64, _: f64) -> BoxFuture<'_, Result<BudgetClaim, AcquireError>> {
        Box::pin(async { Err(self.0.clone()) })
    }

    fn record_request(&self, _: i64, _: usize) {}

    fn record_success(&self, _: i64) {}

    fn has_successful_site(&self) -> bool {
        false
    }

    fn finish<'a>(
        &'a self,
        _: &'a BudgetClaim,
        _: &'a Observation,
        _: f64,
    ) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }

    fn record_release_failure(&self) {}

    fn abandon(&self, _: BudgetClaim) {}
}

#[tokio::test(start_paused = true)]
async fn budget_errors_end_the_whole_search() {
    for (error, cancelled) in [
        (AcquireError::Cancelled, true),
        (AcquireError::Failed("数据库不可用".to_owned()), false),
    ] {
        let bench = bench(sites(&[(1, Act::After(10)), (2, Act::After(10))]), 0, 1);
        let chain = bench.chain.clone().with_budget(Arc::new(Refusing(error)));
        let result = chain.search_all_sites(REQUEST, &mut |_| {}).await;
        assert_eq!(matches!(result, Err(SearchError::Cancelled)), cancelled);
        assert_eq!(matches!(result, Err(SearchError::Budget(_))), !cancelled);
        assert!(bench.sites.order.lock().unwrap().is_empty());
        assert!(bench.progress_ended());
    }
}

fn paged(fail_at: i64) -> SitePages<i64> {
    let search: PageSearch<i64> = Arc::new(move |_, page| {
        Box::pin(async move {
            if page == fail_at {
                Err(SearchError::Page("越界".to_owned()))
            } else {
                Ok(vec![page])
            }
        })
    });
    SitePages::start(
        vec!["站点".to_owned()],
        vec![0, 1, 2],
        1,
        search,
        Box::new(|_, _| true),
        StopFlag::default(),
    )
}

#[tokio::test]
async fn a_failing_later_page_keeps_earlier_ones() {
    let mut pages = paged(1);
    let first = pages.next().await.unwrap().unwrap();
    assert_eq!((first.items, first.continued), (vec![0], true));
    let last = pages.next().await.unwrap().unwrap();
    assert_eq!((last.page, last.items, last.continued), (1, vec![], false));
    assert!(pages.next().await.unwrap().is_none());

    assert!(matches!(paged(0).next().await, Err(SearchError::Page(_))));
}
