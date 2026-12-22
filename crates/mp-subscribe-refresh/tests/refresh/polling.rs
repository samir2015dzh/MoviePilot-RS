//! 自动刷新的隔离、停机与重启：可控时钟驱动排程，`tokio` 暂停的时间驱动等待。

use std::sync::atomic::Ordering;
use std::time::Duration;

use mp_subscribe_refresh::RefreshRequest;
use mp_subscribe_refresh::poll::STOP_GRACE;
use mp_subscribe_refresh::ports::ScheduleStore;
use mp_torrent::TorrentFileCache;
use serde_json::{Value, json};

use crate::support::{Stage, Visit, contract};

/// 上海正午。
pub const NOON: f64 = 1_796_875_200.0;

/// 三个站点都已到期，没有资源；一条不缺站点限制的订阅。
fn scenario() -> Value {
    let fact = |id: i64| json!({"fact": {"id": id, "name": "站", "status": "success", "attempted": true, "retry_after": 60.0}, "candidates": []});
    let due = json!({"slot": 0, "next_due": NOON - 60.0, "failures": 0, "last_attempt": 0, "last_success": 0});
    json!({
        "seed": ["DELETE FROM site", "DELETE FROM systemconfig",
            "INSERT INTO subscribe (id, activity_key, name, type, media_source, media_id, state, username) \
             OVERRIDING SYSTEM VALUE VALUES (1, 'key-1', '电影甲', '电影', 'themoviedb', '200', 'R', 'admin')"],
        "resources": {"1": fact(1), "2": fact(2), "3": fact(3)},
        "schedule": {"version": 1, "seed": "s", "needs_match": false, "match_after": 0, "sites": {"1": due, "2": due, "3": due}},
    })
}

fn scheduled() -> RefreshRequest {
    RefreshRequest {
        scheduled: true,
        ..RefreshRequest::default()
    }
}

async fn stage(name: &str) -> Stage {
    let stage = Stage::new(name, &contract("match.json")).await;
    stage.begin(&scenario()).await;
    stage.clock.set(NOON);
    stage
}

/// 一个站点没有响应时，其他站点照常刷新并匹配；停机后限时放弃它，它的最短间隔已保存，重启不会马上重试。
#[tokio::test]
async fn a_hanging_site_does_not_block_the_others() {
    let stage = stage("poll_hanging").await;
    stage.sites.set(1, Visit::Hang);
    let host = stage.host();
    let request = scheduled();
    let run = Box::pin(stage.service.refresh(&request, &host));
    let watch = async {
        // 其余两站刷新并匹配完，只剩没有响应的站点
        for _ in 0..600 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let saved = stage.store.saved.lock().unwrap().clone().unwrap();
            let matched = saved["match_after"].as_f64().unwrap() > 0.0;
            if matched && stage.sites.visited().len() == 3 {
                break;
            }
        }
        let mut visited = stage.sites.visited();
        visited.sort_unstable();
        assert_eq!(visited, [1, 2, 3]);
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM subscribeactivity")
            .fetch_one(&stage.pool)
            .await
            .unwrap();
        assert!(rows >= 1);

        // 同一时刻的另一次触发直接合并
        let calls = stage.sites.visited().len();
        Box::pin(stage.service.refresh(&scheduled(), &stage.host()))
            .await
            .unwrap();
        assert_eq!(stage.sites.visited().len(), calls);

        host.stopped.store(true, Ordering::SeqCst);
        tokio::time::Instant::now()
    };
    let (result, stopped_at) = tokio::join!(run, watch);
    result.unwrap();
    let waited = stopped_at.elapsed();
    assert!(
        waited >= STOP_GRACE.checked_sub(Duration::from_secs(1)).unwrap(),
        "{waited:?}"
    );
    assert!(waited < STOP_GRACE + Duration::from_secs(20), "{waited:?}");

    // 重启：恢复正常的站点在预留的间隔内不再访问
    stage.sites.take();
    stage.sites.set(1, Visit::Answer);
    stage.clock.advance(1199);
    let request = scheduled();
    Box::pin(stage.service.refresh(&request, &stage.host()))
        .await
        .unwrap();
    assert!(!stage.sites.visited().contains(&1));
    stage.clock.advance(1);
    Box::pin(stage.service.refresh(&request, &stage.host()))
        .await
        .unwrap();
    assert!(stage.sites.visited().contains(&1));
}

/// 进程在站点请求途中退出（整轮任务被丢弃）：重启后不立即访问同一站点。
#[tokio::test]
async fn a_crash_keeps_the_minimum_interval() {
    let stage = stage("poll_crash").await;
    for site in [1, 2, 3] {
        stage.sites.set(site, Visit::Hang);
    }
    let service = stage.service.clone();
    let host = stage.host();
    let task = tokio::spawn(async move { service.refresh(&scheduled(), &host).await });
    while stage.sites.visited().len() < 2 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let first: Vec<i64> = stage.sites.take().into_iter().map(|v| v.0).collect();
    assert_eq!(first.len(), 2, "同时最多访问两个站点");

    for site in [1, 2, 3] {
        stage.sites.set(site, Visit::Answer);
    }
    Box::pin(stage.service.refresh(&scheduled(), &stage.host()))
        .await
        .unwrap();
    let again = stage.sites.visited();
    assert!(
        again.iter().all(|id| !first.contains(id)),
        "{first:?} {again:?}"
    );
    assert_eq!(again.len(), 1);
}

/// 出错与恐慌的站点按失败冷却，正常站点按时间片继续；冷却在重启（重新读取快照）后仍然有效。
#[tokio::test]
async fn failing_sites_cool_down_alone() {
    let stage = stage("poll_cooldown").await;
    let mut case = scenario();
    case["resources"]["1"] = json!("error");
    stage.fakes.begin(&case);
    stage.sites.set(2, Visit::Panic);
    // 每次调用都从保存的快照重建排程，等于每分钟重启一次
    for _ in 0..12 * 60 {
        Box::pin(stage.service.refresh(&scheduled(), &stage.host()))
            .await
            .unwrap();
        stage.clock.advance(60);
    }
    let visits = stage.sites.take();
    let of = |site: i64| -> Vec<i64> {
        let visits = visits.iter().filter(|v| v.0 == site);
        visits.map(|v| v.1.as_second()).collect()
    };
    for site in [1, 2, 3] {
        assert!(of(site).windows(2).all(|pair| pair[1] - pair[0] >= 1200));
    }
    assert!((18..=26).contains(&of(3).len()), "{}", of(3).len());
    for site in [1, 2] {
        let count = of(site).len();
        assert!((5..=10).contains(&count), "站点 {site} 访问 {count} 次");
    }
    let saved = stage.store.saved.lock().unwrap().clone().unwrap();
    assert!(saved["sites"]["1"]["failures"].as_i64().unwrap() >= 5);
    assert_eq!(saved["sites"]["3"]["failures"], 0);
}

/// 排程读不出来或保存不了时不访问任何站点：否则会丢失冷却状态并重复请求。
#[tokio::test]
async fn an_unreadable_schedule_visits_nothing() {
    let stage = stage("poll_broken").await;
    stage.store.broken.store(true, Ordering::SeqCst);
    let result = Box::pin(stage.service.refresh(&scheduled(), &stage.host())).await;
    assert!(result.unwrap_err().contains("磁盘故障"));
    assert!(stage.sites.visited().is_empty());
}

/// 快照写在种子缓存目录；内容损坏时重建，读取出错时报告失败。
#[test]
fn schedules_are_kept_next_to_the_torrent_cache() {
    let dir = std::env::temp_dir().join(format!("mp-refresh-schedule-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cache = TorrentFileCache::new(dir.clone());
    assert_eq!(ScheduleStore::load(&cache).unwrap(), None);
    let snapshot = json!({"version": 1, "seed": "s", "sites": {"1": {"slot": 1.5}}});
    ScheduleStore::save(&cache, &snapshot).unwrap();
    assert_eq!(ScheduleStore::load(&cache).unwrap(), Some(snapshot));
    cache
        .set("__subscribe_refresh_schedule__", b"\x80\x04 broken")
        .unwrap();
    assert_eq!(ScheduleStore::load(&cache).unwrap(), None);
    let _ = std::fs::remove_dir_all(&dir);
}
