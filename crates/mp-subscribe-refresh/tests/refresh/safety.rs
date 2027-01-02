//! 匹配的可靠性与安全：缺集未知、期间被改动的订阅、并发与重复轮次、日志与活动里的凭据。

use std::sync::Arc;

use mp_download::existence::{ExistenceSource, ExistingMedia, ItemQuery, MediaServerQueryError};
use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use mp_subscribe::SubscriptionSnapshot;
use mp_subscribe::lookup::BoxFuture;
use mp_subscribe_refresh::{MatchBatch, RefreshRequest};
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::chain_support::Port;
use crate::polling::NOON;
use crate::support::{LEAK, Stage, Visit, contract, groups};

/// 一条第 1 季缺 4 集的订阅。
const SHOW: &str = "INSERT INTO subscribe (id, activity_key, name, year, type, media_source, media_id, season, \
    state, username, total_episode, lack_episode, manual_total_episode) OVERRIDING SYSTEM VALUE VALUES \
    (1, 'key-1', '剧甲', '2023', '电视剧', 'themoviedb', '100', 1, 'R', 'admin', 4, 4, 1)";

fn scenario() -> Value {
    json!({
        "seed": ["DELETE FROM site", "DELETE FROM systemconfig", SHOW],
        "batches": [{"take": [0]}, {"take": [0]}, {"take": [0]}],
        "resources": {
            "1": {
                "fact": {"id": 1, "name": "甲站", "status": "success", "attempted": true, "retry_after": 60.0},
                "candidates": [episode(1)],
            },
        },
        "indexers": [{"id": 1, "name": "甲站", "domain": "a.example"}],
    })
}

fn episode(number: i64) -> Value {
    let title = format!("剧甲 S01E0{number} 1080p");
    let enclosure = "https://a.example/download?passkey=SECRETKEY";
    json!({"torrent": {"site": 1, "site_name": "甲站", "title": title, "enclosure": enclosure, "site_cookie": "uid=SECRETKEY"},
           "media": "themoviedb:100", "fails": 0, "source": null})
}

fn batch(contract: &Value) -> MatchBatch<'static> {
    let raw = json!([["a.example", [episode(1)]]]);
    MatchBatch {
        candidates: groups(&raw, &contract["media"]),
        source: "automatic",
        ..MatchBatch::default()
    }
}

fn submissions(calls: &[Value]) -> usize {
    calls.iter().filter(|call| call[0] == "submission").count()
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// 查询媒体库的同时执行一条语句，再按场景应答。
struct Interfering {
    port: Port,
    pool: PgPool,
    statement: &'static str,
}

impl ExistenceSource for Interfering {
    fn server_names(&self) -> Vec<String> {
        self.port.server_names()
    }

    fn get_item_id<'a>(
        &'a self,
        query: &'a ItemQuery,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        self.port.get_item_id(query)
    }

    fn media_exists<'a>(
        &'a self,
        media: &'a MediaInfo,
        itemid: Option<&'a str>,
        server: Option<&'a str>,
        raise_on_query_failure: bool,
    ) -> BoxFuture<'a, Result<Option<ExistingMedia>, MediaServerQueryError>> {
        Box::pin(async move {
            sqlx::query(self.statement)
                .execute(&self.pool)
                .await
                .unwrap();
            self.port
                .media_exists(media, itemid, server, raise_on_query_failure)
                .await
        })
    }

    fn recognize_media<'a>(
        &'a self,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        self.port
            .recognize_media(mtype, media_source, media_id, episode_group)
    }
}

/// 匹配期间被暂停、删除或换成其他作品的订阅不提交下载，也不写入进度或完成。
#[tokio::test]
async fn changes_during_the_match_stop_the_download() {
    let contract = contract("match.json");
    let stage = Stage::new("refresh_changes", &contract).await;
    for statement in [
        "UPDATE subscribe SET state = 'S'",
        "DELETE FROM subscribe",
        "UPDATE subscribe SET media_id = '110'",
        "UPDATE subscribe SET season = 2",
    ] {
        stage.begin(&scenario()).await;
        let mut round = stage.service.round.clone();
        round.chain.existence = Some(Arc::new(Interfering {
            port: stage.port(),
            pool: stage.pool.clone(),
            statement,
        }));
        Box::pin(round.run(batch(&contract), &stage.host()))
            .await
            .unwrap();
        let calls = stage.fakes.take();
        assert_eq!(submissions(&calls), 0, "{statement} {calls:?}");
        let written = "SELECT (SELECT count(*) FROM subscribehistory) + \
             (SELECT count(*) FROM subscribe WHERE note::text NOT IN ('null', '[]'))";
        assert_eq!(count(&stage.pool, written).await, 0, "{statement}");
    }
}

/// 列出之后、轮到之前被暂停或删除的订阅不处理。
#[tokio::test]
async fn paused_or_deleted_subscriptions_are_skipped() {
    let contract = contract("match.json");
    let stage = Stage::new("refresh_paused", &contract).await;
    let second = SHOW
        .replace("(1, 'key-1', '剧甲'", "(2, 'key-2', '剧丙'")
        .replace("'100'", "'110'");
    for statement in [
        "UPDATE subscribe SET state = 'S' WHERE id = 1",
        "DELETE FROM subscribe WHERE id = 1",
    ] {
        let mut case = scenario();
        case["seed"].as_array_mut().unwrap().push(json!(second));
        stage.begin(&case).await;
        let mut round = stage.service.round.clone();
        round.chain.existence = Some(Arc::new(Interfering {
            port: stage.port(),
            pool: stage.pool.clone(),
            statement,
        }));
        // 列表按编号倒序或正序都可能，这里让先处理的一条改掉另一条
        let raw = json!([["a.example", [episode(1), {
            "torrent": {"site": 1, "site_name": "甲站", "title": "剧丙 S01E01"},
            "media": "themoviedb:110", "fails": 0, "source": null}]]]);
        let batch = MatchBatch {
            candidates: groups(&raw, &contract["media"]),
            source: "automatic",
            ..MatchBatch::default()
        };
        Box::pin(round.run(batch, &stage.host())).await.unwrap();
        let calls = stage.fakes.take();
        let submitted: Vec<_> = calls.iter().filter(|c| c[0] == "submission").collect();
        assert!(
            submitted.iter().all(|call| call[1] == "剧丙 S01E01"),
            "{statement} {submitted:?}"
        );
    }
}

/// 匹配前重新识别的结论与失败次数写回缓存，满三次的不再识别；数据源没响应时不计次数。
#[tokio::test]
async fn recognition_attempts_are_remembered() {
    let contract = contract("match.json");
    let stage = Stage::new("refresh_recognition", &contract).await;
    let raw = |fails: i64| {
        let unknown = |title: &str| {
            json!({"torrent": {"site": 1, "site_name": "甲站", "title": title},
                   "media": null, "fails": fails, "source": null})
        };
        json!([[
            "a.example",
            [episode(1), unknown("剧甲 S01E02"), unknown("无名剧 S01E03")]
        ]])
    };
    let run = async |fails: i64, offline: bool| {
        let mut case = scenario();
        case["offline"] = json!(offline);
        stage.begin(&case).await;
        let batch = MatchBatch {
            candidates: groups(&raw(fails), &contract["media"]),
            source: "automatic",
            ..MatchBatch::default()
        };
        let round = &stage.service.round;
        Box::pin(round.run(batch, &stage.host())).await.unwrap();
        std::mem::take(&mut *stage.sites.remembered.lock().unwrap())
    };
    let found = ("剧甲 S01E02".to_owned(), true, 0);
    let missed = |count| ("无名剧 S01E03".to_owned(), false, count);
    assert_eq!(run(1, false).await, [found.clone(), missed(2)]);
    assert_eq!(run(1, true).await, [found]);
    assert!(run(3, false).await.is_empty());
}

/// 媒体库查询失败时缺集未知：不下载、不完成，订阅保持原样；恢复后正常下载。
#[tokio::test]
async fn unknown_missing_episodes_never_download() {
    let contract = contract("match.json");
    let stage = Stage::new("refresh_unknown", &contract).await;
    let mut case = scenario();
    case["library"] = json!({"themoviedb:100": "fail"});
    stage.begin(&case).await;
    let run = || Box::pin(stage.service.round.run(batch(&contract), &Silent));
    run().await.unwrap();
    let calls = stage.fakes.take();
    assert!(
        calls
            .iter()
            .all(|c| c[0] != "batch" && c[0] != "completion_check")
    );
    let unchanged = "SELECT count(*) FROM subscribe WHERE lack_episode = 4 AND state = 'R'";
    assert_eq!(count(&stage.pool, unchanged).await, 1);
    let failed = "SELECT count(*) FROM subscribeactivity WHERE status = 'failed'";
    assert_eq!(count(&stage.pool, failed).await, 1);

    // 识别失败也不能当作没有缺集
    case["library"] = json!({});
    case["media"] = json!({"themoviedb:100": "error"});
    stage.fakes.begin(&case);
    run().await.unwrap();
    assert_eq!(submissions(&stage.fakes.take()), 0);

    case["media"] = json!({});
    stage.fakes.begin(&case);
    run().await.unwrap();
    assert_eq!(submissions(&stage.fakes.take()), 1);
}

struct Silent;

impl mp_subscribe::metadata::CheckHost for Silent {}

/// 同一资源不重复提交：再次匹配、并发匹配与搜索占用时都只下载一次。
#[tokio::test]
async fn resources_are_submitted_once() {
    let contract = contract("match.json");
    let stage = Stage::new("refresh_once", &contract).await;
    stage.begin(&scenario()).await;
    let round = &stage.service.round;

    // 搜索（#82）正在处理同一条订阅
    let lease = round
        .shared
        .admission
        .try_acquire(1, "search", 60.0)
        .unwrap();
    Box::pin(round.run(batch(&contract), &Silent))
        .await
        .unwrap();
    assert_eq!(submissions(&stage.fakes.take()), 0);
    assert!(lease.release());

    // 两轮同时开始，第二轮等第一轮结束后按新的缺集判断
    let other = round.clone();
    let (first, second) = tokio::join!(
        Box::pin(round.run(batch(&contract), &Silent)),
        Box::pin(other.run(batch(&contract), &Silent)),
    );
    first.unwrap();
    second.unwrap();
    let calls = stage.fakes.take();
    assert_eq!(submissions(&calls), 1, "{calls:?}");

    Box::pin(round.run(batch(&contract), &Silent))
        .await
        .unwrap();
    assert_eq!(submissions(&stage.fakes.take()), 0);
    // 准入全部归还
    assert!(
        round
            .shared
            .admission
            .try_acquire(1, "search", 60.0)
            .is_some()
    );
}

/// 被停机打断的一轮：在途订阅不再提交，后面的订阅不处理，准入全部归还。
#[tokio::test]
async fn stopping_submits_nothing_more() {
    let contract = contract("match.json");
    let stage = Stage::new("refresh_stop", &contract).await;
    stage.begin(&scenario()).await;
    let host = stage.host();
    host.stopped
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let round = &stage.service.round;
    Box::pin(round.run(batch(&contract), &host)).await.unwrap();
    assert_eq!(submissions(&stage.fakes.take()), 0);

    // 手动刷新在站点之间停下，不进入匹配
    let host = crate::support::Host {
        stop_at: Some("正在刷新站点资源（1/1）".to_owned()),
        ..stage.host()
    };
    let request = RefreshRequest::default();
    Box::pin(stage.service.refresh(&request, &host))
        .await
        .unwrap();
    let calls = stage.fakes.take();
    assert_eq!(submissions(&calls), 0);
    assert_eq!(
        count(&stage.pool, "SELECT count(*) FROM subscribeactivity").await,
        0
    );
}

/// 日志写进对应订阅的文件；日志、活动与返回的错误都不含站点 Cookie、passkey 与下载地址。
#[tokio::test]
async fn logs_are_scoped_and_free_of_secrets() {
    let dir = std::env::temp_dir().join(format!("mp-refresh-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (layer, handle) = mp_log::LogBuilder::new().console(std::io::sink()).build();
    handle.configure(&mp_log::LogConfig {
        debug: true,
        log_level: "DEBUG".into(),
        max_file_size_bytes: 5 * 1024 * 1024,
        backup_count: 3,
        console_format: mp_log::DEFAULT_CONSOLE_FORMAT.into(),
        file_format: mp_log::DEFAULT_FILE_FORMAT.into(),
        queue_size: 10_000,
        log_path: dir.clone(),
    });
    let contract = contract("match.json");
    let stage = Stage::new("refresh_log", &contract).await;
    let mut case = scenario();
    case["indexers"] = json!([{"id": 1, "name": "甲站", "domain": "a.example"}, {"id": 2, "name": "乙站", "domain": "b.example"}]);
    case["resources"]["2"] = json!("error");
    stage.begin(&case).await;
    {
        // 进程级日志层：否则并行用例的线程先走到日志点时，`tracing` 会把它缓存成关闭，这里就收不到
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
        let request = RefreshRequest::default();
        Box::pin(stage.service.refresh(&request, &Silent))
            .await
            .unwrap();
        case["resources"]["1"] = json!("error");
        stage.fakes.begin(&case);
        let error = Box::pin(stage.service.refresh(&request, &Silent))
            .await
            .unwrap_err();
        assert!(!error.contains("SECRETKEY"), "{error}");
        assert!(LEAK.contains("SECRETKEY"));

        // 按时间片的自动刷新，出错与恐慌
        stage.sites.set(1, Visit::Panic);
        let request = RefreshRequest {
            scheduled: true,
            ..request
        };
        for now in [NOON, NOON + 301.0] {
            stage.clock.set(now);
            Box::pin(stage.service.refresh(&request, &Silent))
                .await
                .unwrap();
        }
        assert_eq!(stage.sites.visited().len(), 6);
    }
    assert!(handle.flush(std::time::Duration::from_secs(5)));
    let scoped = std::fs::read_to_string(dir.join("subscriptions/1.log")).unwrap_or_default();
    let shared = std::fs::read_to_string(dir.join("moviepilot.log")).unwrap_or_default();
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    for text in [
        "开始 RSS 资源检查：剧甲",
        "本轮新增下载 1 个",
        "本轮 RSS 检查结束：completed",
    ] {
        assert!(scoped.contains(text), "{text}\n{scoped}");
        assert!(!shared.contains(text), "{text}\n{shared}");
    }
    assert!(shared.contains("站点 乙站 刷新失败"), "{shared}");
    assert!(shared.contains("站点 1 自动刷新失败"), "{shared}");
    let activities: Vec<String> =
        sqlx::query_scalar("SELECT subscribeactivity::text FROM subscribeactivity")
            .fetch_all(&stage.pool)
            .await
            .unwrap();
    assert!(!activities.is_empty());
    let saved = stage
        .store
        .saved
        .lock()
        .unwrap()
        .clone()
        .unwrap()
        .to_string();
    for text in [&scoped, &shared, &saved, &activities.join("\n")] {
        assert!(!text.contains("SECRETKEY"), "{text}");
    }
}

/// 列出订阅时已限定状态与媒体类型。
#[tokio::test]
async fn only_active_subscriptions_are_listed() {
    let contract = contract("match.json");
    let stage = Stage::new("refresh_listed", &contract).await;
    stage.begin(&scenario()).await;
    let chain = &stage.service.round.chain;
    let ids = |found: Vec<SubscriptionSnapshot>| found.iter().map(|s| s.id).collect::<Vec<_>>();
    assert_eq!(ids(chain.searchable(None).await.unwrap()), [1]);
    assert!(chain.searchable(Some("电影")).await.unwrap().is_empty());
    // 订阅各自指定站点时取并集；只要有一条不限站点，就刷新全部站点。
    let scope = async |first: Value, second: Value| {
        sqlx::query("DELETE FROM subscribe WHERE id > 1")
            .execute(&stage.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE subscribe SET sites = $1")
            .bind(first)
            .execute(&stage.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO subscribe (id, name, type, state, sites) OVERRIDING SYSTEM VALUE \
             VALUES (2, '第二条', '电视剧', 'R', $1)",
        )
        .bind(second)
        .execute(&stage.pool)
        .await
        .unwrap();
        chain.subscribed_sites(None).await.unwrap()
    };
    assert_eq!(
        scope(json!([3, 1]), json!([2, 3])).await,
        Some(vec![1, 2, 3])
    );
    assert_eq!(scope(json!([3, 1]), json!([])).await, Some(Vec::new()));
    assert_eq!(scope(Value::Null, json!([2])).await, Some(Vec::new()));
    for state in ["N", "S"] {
        sqlx::query("UPDATE subscribe SET state = $1")
            .bind(state)
            .execute(&stage.pool)
            .await
            .unwrap();
        assert!(chain.searchable(None).await.unwrap().is_empty());
        assert_eq!(chain.subscribed_sites(None).await.unwrap(), None);
    }
}
