//! 共享关系客户端与按需查找协调的并发行为：在途合并、上限、取消、有界缓存与停机。中心服务由本机服务代替，
//! 不访问外网。

#[path = "support/mapping.rs"]
mod mapping_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use mapping_support::{MappingServer, TablePort, query, relation};
use mp_recognize::mapping::client::{
    CACHE_LIMIT, ConfigSource, INFLIGHT_LIMIT, MappingConfig, MediaMappingClient,
};
use mp_recognize::mapping::lookup::{
    LookupError, MATCH_LIMIT, MATCH_TIMEOUT, MappingMatcher, MediaMappingLookup, RECORD_LIMIT,
    RECORD_TTL,
};
use mp_recognize::mapping::tasks::BackgroundTasks;
use mp_recognize::mapping::{MediaMapping, MediaMappingPort, MediaMappingQuery};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::time::{Instant, advance};

/// 豆瓣剧集第 1 季的查询。
fn item(id: usize) -> MediaMappingQuery {
    query(&json!({"media_source": "douban", "media_id": id.to_string(), "type": "tv", "season": 1}))
}

fn mapping(id: usize) -> MediaMapping {
    let table =
        json!({format!("douban:{id}"): {"tmdb_id": 100 + id, "tmdb_type": "tv", "tmdb_season": 1}});
    relation(&table, &item(id)).unwrap()
}

/// 中心服务返回该条目关系的应答。
fn found(id: usize, delay_ms: u64) -> Value {
    json!({
        "status": 200, "delay_ms": delay_ms,
        "json": {"code": 0, "data": {"item": mapping(id).to_value()}},
    })
}

fn empty(delay_ms: u64) -> Value {
    json!({"status": 200, "delay_ms": delay_ms, "json": {"code": 0, "data": {"item": null}}})
}

/// 等到条件成立；超过 10 秒视为失败。
async fn until(what: &str, condition: impl Fn() -> bool) {
    let started = std::time::Instant::now();
    while !condition() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "等待超时：{what}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

// ---------------------------------------------------------------------------
// 中心服务客户端
// ---------------------------------------------------------------------------

#[tokio::test]
async fn same_key_queries_share_one_request() {
    let server = MappingServer::start().await;
    server.configure(vec![found(1, 100)]);
    let client = MediaMappingClient::new(server.config(), BackgroundTasks::default());
    let calls: Vec<_> = (0..20)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move { client.query(&item(1)).await })
        })
        .collect();
    for call in calls {
        assert_eq!(call.await.unwrap(), Some(mapping(1)));
    }
    assert_eq!(client.query(&item(1)).await, Some(mapping(1)));
    assert_eq!(server.received(), 1);
}

#[tokio::test]
async fn requests_beyond_the_limit_are_skipped_and_not_cached() {
    let server = MappingServer::start().await;
    server.configure(vec![empty(300)]);
    let client = MediaMappingClient::new(server.config(), BackgroundTasks::default());
    let calls: Vec<_> = (1..=INFLIGHT_LIMIT)
        .map(|id| {
            let client = client.clone();
            tokio::spawn(async move { client.query(&item(id)).await })
        })
        .collect();
    until("占满在途名额", || server.received() == INFLIGHT_LIMIT).await;
    let extra = INFLIGHT_LIMIT + 1;
    assert_eq!(client.query(&item(extra)).await, None);
    assert_eq!(server.received(), INFLIGHT_LIMIT);
    for call in calls {
        assert_eq!(call.await.unwrap(), None);
    }
    server.configure(vec![found(extra, 0)]);
    assert_eq!(client.query(&item(extra)).await, Some(mapping(extra)));
}

#[tokio::test]
async fn cancelled_query_releases_its_waiters_and_slot() {
    let server = MappingServer::start().await;
    server.configure(vec![found(1, 600)]);
    let client = MediaMappingClient::new(server.config(), BackgroundTasks::default());
    let owner = tokio::spawn({
        let client = client.clone();
        async move { client.query(&item(1)).await }
    });
    until("查询发出", || server.received() == 1).await;
    let waiter = tokio::spawn({
        let client = client.clone();
        async move { client.query(&item(1)).await }
    });
    tokio::task::yield_now().await;
    owner.abort();
    assert!(owner.await.unwrap_err().is_cancelled());
    assert_eq!(waiter.await.unwrap(), None);
    // 取消不是服务故障：不冷却、不缓存，下一次照常查询。
    server.configure(vec![found(1, 0)]);
    assert_eq!(client.query(&item(1)).await, Some(mapping(1)));
}

#[tokio::test]
async fn share_during_a_query_only_updates_the_cache() {
    let server = MappingServer::start().await;
    server.configure(vec![empty(150)]);
    let client = MediaMappingClient::new(server.config(), BackgroundTasks::default());
    let owner = tokio::spawn({
        let client = client.clone();
        async move { client.query(&item(1)).await }
    });
    until("查询发出", || server.received() == 1).await;
    client.share(mapping(1));
    assert_eq!(client.query(&item(1)).await, Some(mapping(1)));
    assert_eq!(owner.await.unwrap(), None);
    assert_eq!(server.received(), 1);
}

#[tokio::test]
async fn cache_keeps_the_most_recently_used_entries() {
    let server = MappingServer::start().await;
    server.configure(vec![json!({"status": 500, "json": {}})]);
    let client = MediaMappingClient::new(server.config(), BackgroundTasks::default());
    // 先让服务故障进入冷却，后面的分享只写缓存，不发请求。
    assert_eq!(client.query(&item(1)).await, None);
    client.share(mapping(1));
    client.share(mapping(2));
    assert_eq!(client.query(&item(1)).await, Some(mapping(1)));
    for id in 3..=CACHE_LIMIT + 1 {
        client.share(mapping(id));
    }
    assert_eq!(client.query(&item(1)).await, Some(mapping(1)));
    assert_eq!(client.query(&item(2)).await, None);
    assert_eq!(
        client.query(&item(CACHE_LIMIT + 1)).await,
        Some(mapping(CACHE_LIMIT + 1))
    );
    assert_eq!(server.received(), 1);
}

#[tokio::test]
async fn stopped_tasks_send_no_reports() {
    let server = MappingServer::start().await;
    server.configure(vec![empty(0)]);
    let tasks = BackgroundTasks::default();
    let client = MediaMappingClient::new(server.config(), tasks.clone());
    tasks.close();
    // 没有占住在途名额：条数超过上限后查询仍能发出。
    for id in 1..=INFLIGHT_LIMIT + 1 {
        client.share(mapping(id));
        assert_eq!(client.query(&item(id)).await, Some(mapping(id)));
    }
    assert_eq!(server.received(), 0);
    assert_eq!(client.query(&item(99)).await, None);
    assert_eq!(server.received(), 1);
}

#[tokio::test]
async fn stopping_cancels_reports_in_flight() {
    let server = MappingServer::start().await;
    server.configure(vec![empty(400)]);
    let tasks = BackgroundTasks::default();
    let client = MediaMappingClient::new(server.config(), tasks.clone());
    for id in 1..=INFLIGHT_LIMIT {
        client.share(mapping(id));
    }
    until("上报发出", || server.received() == INFLIGHT_LIMIT).await;
    assert_eq!(client.query(&item(99)).await, None);
    assert_eq!(server.received(), INFLIGHT_LIMIT);
    tasks.close();
    server.configure(vec![found(99, 0)]);
    let started = std::time::Instant::now();
    while client.query(&item(99)).await.is_none() {
        assert!(started.elapsed() < Duration::from_secs(10), "名额没有释放");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    // 被取消的上报不改动本地结果，也不进入冷却。
    assert_eq!(client.query(&item(1)).await, Some(mapping(1)));
}

#[tokio::test]
async fn disabled_client_sends_nothing() {
    let server = MappingServer::start().await;
    server.configure(vec![found(1, 0)]);
    for (server_host, enabled) in [(String::new(), true), (server.url.clone(), false)] {
        let config = MappingConfig {
            server_host,
            enabled,
            proxy: None,
        };
        let config: ConfigSource = Arc::new(move || config.clone());
        let client = MediaMappingClient::new(config, BackgroundTasks::default());
        client.share(mapping(1));
        assert_eq!(client.query(&item(1)).await, None);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.received(), 0);
}

// ---------------------------------------------------------------------------
// 按需查找协调（虚拟时钟）
// ---------------------------------------------------------------------------

/// 由信号量放行的匹配；编号为偶数的条目没有结果。
struct Matcher {
    calls: Arc<AtomicUsize>,
    gate: Arc<Semaphore>,
}

impl Matcher {
    /// `open` 为真时不等放行。
    fn new(open: bool) -> Self {
        let permits = if open { Semaphore::MAX_PERMITS } else { 0 };
        Self {
            calls: Arc::default(),
            gate: Arc::new(Semaphore::new(permits)),
        }
    }

    fn matcher(&self) -> MappingMatcher {
        let (calls, gate) = (Arc::clone(&self.calls), Arc::clone(&self.gate));
        Arc::new(move |query| {
            calls.fetch_add(1, Ordering::SeqCst);
            let gate = Arc::clone(&gate);
            Box::pin(async move {
                let _permit = gate.acquire().await.map_err(|error| error.to_string())?;
                let id: usize = query.media_id().parse().unwrap();
                Ok((id % 2 == 1).then(|| mapping(id)))
            })
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

fn spawn_lookup(
    lookup: &MediaMappingLookup,
    id: usize,
) -> tokio::task::JoinHandle<Result<Option<MediaMapping>, LookupError>> {
    let lookup = lookup.clone();
    tokio::spawn(async move { lookup.lookup(&item(id)).await })
}

/// 让就绪的任务都运行到等待点。
async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn same_item_is_matched_once() {
    let matcher = Matcher::new(false);
    let lookup = MediaMappingLookup::new(None, matcher.matcher(), BackgroundTasks::default());
    let calls: Vec<_> = (0..10).map(|_| spawn_lookup(&lookup, 1)).collect();
    settle().await;
    assert_eq!(matcher.calls(), 1);
    matcher.gate.add_permits(1);
    for call in calls {
        assert_eq!(call.await.unwrap(), Ok(Some(mapping(1))));
    }
}

#[tokio::test(start_paused = true)]
async fn disconnected_request_does_not_cancel_the_match() {
    let matcher = Matcher::new(false);
    let lookup = MediaMappingLookup::new(None, matcher.matcher(), BackgroundTasks::default());
    let call = spawn_lookup(&lookup, 1);
    settle().await;
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    matcher.gate.add_permits(1);
    settle().await;
    assert_eq!(lookup.lookup(&item(1)).await, Ok(Some(mapping(1))));
    assert_eq!(matcher.calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn matches_beyond_the_limit_are_busy() {
    let matcher = Matcher::new(false);
    let lookup = MediaMappingLookup::new(None, matcher.matcher(), BackgroundTasks::default());
    let calls: Vec<_> = (1..=MATCH_LIMIT)
        .map(|id| spawn_lookup(&lookup, id))
        .collect();
    settle().await;
    let extra = MATCH_LIMIT + 1;
    assert_eq!(lookup.lookup(&item(extra)).await, Err(LookupError::Busy));
    // 已在途的条目不受上限影响，合并等待。
    let merged = spawn_lookup(&lookup, 1);
    matcher.gate.add_permits(100);
    for (index, call) in calls.into_iter().enumerate() {
        let id = index + 1;
        assert_eq!(call.await.unwrap(), Ok((id % 2 == 1).then(|| mapping(id))));
    }
    assert_eq!(merged.await.unwrap(), Ok(Some(mapping(1))));
    assert_eq!(lookup.lookup(&item(extra)).await, Ok(Some(mapping(extra))));
    assert_eq!(matcher.calls(), MATCH_LIMIT + 1);
}

#[tokio::test(start_paused = true)]
async fn slow_match_fails_and_is_not_recorded() {
    let matcher = Matcher::new(false);
    let lookup = MediaMappingLookup::new(None, matcher.matcher(), BackgroundTasks::default());
    let started = Instant::now();
    assert_eq!(lookup.lookup(&item(1)).await, Err(LookupError::Failed));
    assert_eq!(started.elapsed().as_secs(), MATCH_TIMEOUT.as_secs());
    matcher.gate.add_permits(1);
    assert_eq!(lookup.lookup(&item(1)).await, Ok(Some(mapping(1))));
    assert_eq!(matcher.calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn conclusions_expire_after_ten_minutes() {
    let matcher = Matcher::new(true);
    let lookup = MediaMappingLookup::new(None, matcher.matcher(), BackgroundTasks::default());
    for (id, expected) in [(1, Some(mapping(1))), (2, None)] {
        let before = matcher.calls();
        assert_eq!(lookup.lookup(&item(id)).await, Ok(expected.clone()));
        advance(RECORD_TTL.saturating_sub(Duration::from_secs(1))).await;
        assert_eq!(lookup.lookup(&item(id)).await, Ok(expected.clone()));
        assert_eq!(matcher.calls(), before + 1);
        advance(Duration::from_secs(1)).await;
        assert_eq!(lookup.lookup(&item(id)).await, Ok(expected));
        assert_eq!(matcher.calls(), before + 2);
    }
}

#[tokio::test(start_paused = true)]
async fn records_keep_the_most_recently_used_entries() {
    let matcher = Matcher::new(true);
    let lookup = MediaMappingLookup::new(None, matcher.matcher(), BackgroundTasks::default());
    for id in 1..=RECORD_LIMIT {
        lookup.lookup(&item(id)).await.unwrap();
    }
    lookup.lookup(&item(1)).await.unwrap();
    assert_eq!(matcher.calls(), RECORD_LIMIT);
    lookup.lookup(&item(RECORD_LIMIT + 1)).await.unwrap();
    lookup.lookup(&item(1)).await.unwrap();
    assert_eq!(matcher.calls(), RECORD_LIMIT + 1);
    lookup.lookup(&item(2)).await.unwrap();
    assert_eq!(matcher.calls(), RECORD_LIMIT + 2);
}

#[tokio::test(start_paused = true)]
async fn stopping_makes_lookups_unavailable() {
    let matcher = Matcher::new(false);
    let tasks = BackgroundTasks::default();
    let lookup = MediaMappingLookup::new(None, matcher.matcher(), tasks.clone());
    let calls: Vec<_> = (1..=MATCH_LIMIT)
        .map(|id| spawn_lookup(&lookup, id))
        .collect();
    settle().await;
    tasks.close();
    for call in calls {
        assert_eq!(call.await.unwrap(), Err(LookupError::Unavailable));
    }
    // 在途名额已释放：再查得到的是不可用，不是已满。
    assert_eq!(lookup.lookup(&item(9)).await, Err(LookupError::Unavailable));
    assert_eq!(matcher.calls(), MATCH_LIMIT);
}

#[tokio::test(start_paused = true)]
async fn shared_relation_wins_over_local_records() {
    let matcher = Matcher::new(true);
    let table = json!({"douban:2": {"tmdb_id": 102, "tmdb_type": "tv", "tmdb_season": 1}});
    let port = TablePort::new(table);
    let lookup = MediaMappingLookup::new(
        Some(port.clone()),
        matcher.matcher(),
        BackgroundTasks::default(),
    );
    assert_eq!(lookup.lookup(&item(2)).await, Ok(Some(mapping(2))));
    assert_eq!(matcher.calls(), 0);
    assert_eq!(lookup.lookup(&item(4)).await, Ok(None));
    assert_eq!(lookup.lookup(&item(4)).await, Ok(None));
    assert_eq!(matcher.calls(), 1);
    // 有本地结论时仍先问共享关系。
    assert_eq!(port.take().len(), 3);
}
