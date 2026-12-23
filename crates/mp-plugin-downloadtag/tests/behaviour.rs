//! 契约之外的行为：分批、上限、停止、出错时的处理与“立即运行一次”。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

mod support;

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use mp_plugin_downloadtag::host::{ResourceSites, Sites};
use serde_json::{Value, json};
use support::webui::Qb;
use support::{Harness, Setup, TestSites};

const NAME: &str = "下载器一";
const BACKFILL: &str = "DownloadSiteTag";

fn hash(index: usize) -> String {
    format!("{index:040x}")
}

fn torrent(index: usize) -> Value {
    json!({
        "hash": hash(index), "name": format!("Resource.{index}.2020"), "size": 1000 + index, "added_on": index,
        "tags": "", "category": "", "trackers": [{"url": "https://tracker.alpha.example/announce?passkey=x", "tier": 0}],
    })
}

fn config(extra: Value) -> Value {
    let mut config = json!({"enabled": true, "enabled_tag": true, "downloaders": [NAME], "tracker_mappings_str": ""});
    let (Value::Object(all), Value::Object(extra)) = (&mut config, extra) else {
        unreachable!()
    };
    all.extend(extra);
    config
}

fn setup(torrents: Vec<Value>, config: Value) -> Setup {
    Setup {
        clients: vec![(
            NAME.to_owned(),
            Qb {
                torrents,
                ..Qb::default()
            },
            true,
        )],
        sites: TestSites {
            sites: vec![("alpha.example".to_owned(), "甲站".to_owned())],
            ..TestSites::default()
        },
        config,
        ..Setup::default()
    }
}

/// 超过一批的任务都处理到；同一域名只查一次站点。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_batches_are_handled() {
    let h = Harness::new(
        "batches",
        setup((0..450).map(torrent).collect(), config(json!({}))),
    )
    .await;
    h.run(BACKFILL).await;
    let tagged = h
        .client(NAME)
        .qb()
        .torrents
        .iter()
        .filter(|item| item["tags"] == "甲站")
        .count();
    assert_eq!(tagged, 450);
    assert_eq!(*h.sites.lookups.lock().expect("锁"), ["alpha.example"]);
    h.finish().await;
}

/// 一次最多识别 500 个新资源名，其余下一次接着识别；识别过的不再识别。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recognition_is_capped() {
    let settings = config(
        json!({"enabled_tag": false, "enabled_media_tag": true, "enabled_media_recognize": true}),
    );
    let h = Harness::new("capped", setup((0..510).map(torrent).collect(), settings)).await;
    h.run(BACKFILL).await;
    assert_eq!(
        std::mem::take(&mut *h.media.calls.lock().expect("锁")).len(),
        500
    );
    h.run(BACKFILL).await;
    assert_eq!(h.media.calls.lock().expect("锁").len(), 10);
    assert_eq!(
        h.data().await["MediaTitleCacheV2"]
            .as_object()
            .map(serde_json::Map::len),
        Some(510)
    );
    h.finish().await;
}

/// 下载器连续写入失败时放弃这一轮，不逐个重试几百个任务。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_failures_stop_the_run() {
    let mut setup = setup((0..20).map(torrent).collect(), config(json!({})));
    setup.clients[0]
        .1
        .fail
        .push(("torrents/addTags".to_owned(), u64::MAX, 409));
    let h = Harness::new("failures", setup).await;
    h.run(BACKFILL).await;
    let requests = h.requests();
    let writes = requests
        .iter()
        .filter(|item| item["path"] == "torrents/addTags")
        .count();
    assert_eq!(writes, 5);
    h.finish().await;
}

/// 停用时，正在进行的补全很快停下。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabling_stops_a_running_backfill() {
    let h = Harness::new(
        "stopping",
        setup((0..5000).map(torrent).collect(), config(json!({}))),
    )
    .await;
    h.scheduler
        .start("DownloadSiteTag_DownloadSiteTag", None)
        .await;
    h.wait_requests(10).await;
    assert!(
        h.runtime
            .set_enabled(support::ID, false)
            .await
            .expect("停用")
    );
    h.settled().await;
    let tagged = h
        .client(NAME)
        .qb()
        .torrents
        .iter()
        .filter(|item| item["tags"] == "甲站")
        .count();
    assert!(tagged < 5000, "没有停下");
    h.requests();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(h.requests(), Vec::<Value>::new());
    h.finish().await;
}

/// 站点资源读不出来时不处理站点标签，其他照常；站点名里有逗号时不会每轮重写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sites_unavailable_and_names_with_commas() {
    let mut broken = setup(vec![torrent(1)], config(json!({"enabled_media_tag": true})));
    broken.sites.broken = true;
    broken.history =
        vec![json!({"title": "一, 二", "torrent_site": "甲站", "download_hash": hash(1)})];
    let h = Harness::new("nosite", broken).await;
    h.run(BACKFILL).await;
    h.run(BACKFILL).await;
    let requests = h.requests();
    let paths: Vec<&str> = requests
        .iter()
        .filter_map(|item| item["path"].as_str())
        .collect();
    assert_eq!(
        paths,
        ["torrents/info", "torrents/addTags", "torrents/info"]
    );
    assert_eq!(h.client(NAME).qb().torrent(&hash(1))["tags"], "一, 二");
    h.finish().await;
}

/// 读不出下载历史时跳过，不把原始任务认成辅种；插件数据坏掉时也不覆盖。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_history_changes_nothing() {
    let h = Harness::new("nohistory", setup(vec![torrent(1)], config(json!({})))).await;
    sqlx::query("ALTER TABLE downloadhistory RENAME TO downloadhistory_away")
        .execute(&h.pool)
        .await
        .expect("改名");
    h.run(BACKFILL).await;
    let requests = h.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(h.client(NAME).qb().torrent(&hash(1))["tags"], "");
    h.finish().await;
}

/// Tracker 条目的层级不是数字时只跳过这一条。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn odd_tracker_tiers_are_skipped() {
    let mut task = torrent(1);
    let real = task["trackers"][0].take();
    task["trackers"] =
        json!([{"url": "** [DHT] **", "tier": ""}, {"url": "https://[bad", "tier": 0}, real]);
    let h = Harness::new("tiers", setup(vec![task], config(json!({})))).await;
    h.run(BACKFILL).await;
    assert_eq!(h.client(NAME).qb().torrent(&hash(1))["tags"], "甲站");
    h.finish().await;
}

/// 保存配置时勾选“立即运行一次”：开关写回，几秒后执行一次；停用的插件也执行。cron 写错不影响。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_once_from_the_settings_page() {
    let h = Harness::new(
        "once",
        setup(
            vec![torrent(1)],
            config(json!({"enabled": false, "interval_cron": "每天"})),
        ),
    )
    .await;
    assert_eq!(h.requests(), Vec::<Value>::new());
    h.configure(config(
        json!({"enabled": false, "onlyonce": true, "interval_cron": "每天"}),
    ))
    .await;
    assert_eq!(h.config().await["onlyonce"], false);
    h.wait_requests(3).await;
    assert_eq!(h.client(NAME).qb().torrent(&hash(1))["tags"], "甲站");
    h.finish().await;
}

/// cron 写错时只少补全这一个服务，清理照常登记。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_cron_only_drops_its_service() {
    let settings = config(json!({"enabled_del_tags": true, "interval_cron": "99 99 * * *"}));
    let h = Harness::new("badcron", setup(vec![torrent(1)], settings)).await;
    let jobs: Vec<Option<String>> = h.scheduler.list().into_iter().map(|job| job.id).collect();
    assert_eq!(jobs, [Some("DownloadSiteTag_DeleteUnusedTags".to_owned())]);
    h.finish().await;
}

/// 没有站点资源（没有认证组件）时等同于没有站点。
#[tokio::test]
async fn no_site_resources_means_no_sites() {
    let sites = ResourceSites::default();
    assert_eq!(sites.names().await, Ok(Vec::new()));
    assert_eq!(sites.name_of("alpha.example").await, Ok(None));
    let _: Arc<dyn Sites> = Arc::new(sites);
}

/// 收集日志文字。
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<String>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                write!(self.0, "{}={value:?} ", field.name()).expect("写入");
            }
        }
        let mut text = Text(String::new());
        event.record(&mut text);
        self.0.lock().expect("锁").push_str(&text.0);
    }
}

/// Tracker 地址里的 passkey 与下载器密码不进日志，也不写进插件数据。
#[tokio::test]
async fn credentials_stay_out_of_the_logs() {
    use tracing_subscriber::layer::SubscriberExt as _;

    let captured = Captured::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(captured.clone()));
    let mut tasks: Vec<Value> = (0..4).map(torrent).collect();
    for (task, host) in tasks.iter_mut().zip([
        "tracker.alpha.example",
        "none.example",
        "[bad",
        "tracker.alpha.example",
    ]) {
        task["trackers"][0]["url"] =
            json!(format!("https://{host}/announce?passkey=secret-passkey"));
    }
    let settings = config(
        json!({"enabled_del_tags": true, "enabled_media_tag": true, "enabled_media_recognize": true, "enabled_category": true}),
    );
    let mut setup = setup(tasks, settings);
    setup.clients[0].1.fail = vec![
        ("torrents/addTags".to_owned(), 1, 409),
        ("torrents/trackers".to_owned(), 1, 500),
    ];
    let h = Harness::new("secrets", setup).await;
    h.run(BACKFILL).await;
    let data = h.data().await.to_string();
    h.finish().await;
    let logs = captured.0.lock().expect("锁").clone();
    assert!(logs.contains("补全任务的标签与分类完成"), "{logs}");
    for text in [&logs, &data] {
        assert!(
            !text.contains("secret-passkey") && !text.contains("contract-password"),
            "{text}"
        );
    }
}
