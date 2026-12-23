//! 对拍之外的行为：移除标签的条件、与“下载任务分类与标签”（#99）的配合、出错时的处理、事件与仪表盘。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

mod support;

use mp_runtime::event::EventType;
use serde_json::{Value, json};
use support::{Client, Harness, ID, QB, Setup, TestSites, hash, torrent, with};

fn config(more: &Value) -> Value {
    let base = json!({"enable": true, "enable_notify": true, "cron": "0/30 * * * *", "listen_download_event": true, "下载器一_enable": true, "下载器一_enable_tagging": true});
    with(base, more)
}

fn private(index: u64, host: &str, tags: &str) -> Value {
    let url = format!("https://{host}/announce?passkey=contract-passkey");
    with(
        torrent(index, "Private"),
        &json!({"tags": tags, "tracker": url, "trackers": [{"url": "** [DHT] **", "status": 0}, {"url": url, "status": 2}]}),
    )
}

fn setup(torrents: Vec<Value>, more: &Value) -> Setup {
    let site = |key: &str, name: &str| (key.to_owned(), name.to_owned(), format!("https://{key}/"));
    Setup {
        clients: vec![Client::new(QB, torrents)],
        sites: TestSites {
            sites: vec![
                site("alpha.example", "甲站"),
                site("系统.example", "新名"),
                site("beta.example", "乙站"),
            ],
            ..TestSites::default()
        },
        config: config(more),
        ..Setup::default()
    }
}

/// 各任务现在的标签。
fn tags(h: &Harness) -> Vec<String> {
    let qb = h.qb();
    qb.torrents
        .iter()
        .map(|item| item["tags"].as_str().expect("标签").to_owned())
        .collect()
}

fn paths(writes: &[Value]) -> Vec<&str> {
    writes
        .iter()
        .filter_map(|write| write["path"].as_str())
        .collect()
}

/// 只移除同前缀、同站点的其他写法；用户的、别的站点的、主程序的和用来排除的都留着。
#[tokio::test]
async fn only_own_site_tags_are_removed() {
    let torrents = vec![
        private(
            1,
            "t.alpha.example",
            "PT, 站点/alpha, 站点/乙站, 站点/我的, 刷流/alpha, alpha, 甲站, 已整理, MOVIEPILOT",
        ),
        private(2, "t.系统.example", "PT, 站点/系统"),
        private(3, "t.beta.example", "PT, 站点/beta"),
    ];
    let h = Harness::new(
        "dhtags",
        setup(torrents, &json!({"exclude_tags": "站点/beta"})),
    )
    .await;
    h.round().await;
    assert_eq!(
        tags(&h),
        [
            "MOVIEPILOT, PT, alpha, 刷流/alpha, 已整理, 甲站, 站点/乙站, 站点/我的, 站点/甲站",
            "PT, 站点/新名, 站点/系统",
            "PT, 站点/beta, 站点/乙站",
        ]
    );
    h.writes();
    h.round().await;
    assert_eq!(h.writes(), Vec::<Value>::new());
    h.finish().await;
}

/// 非全选标签只在确实全选时移除；大小不全的不动；与主程序的标签同名时不移除。
#[tokio::test]
async fn the_not_all_tag_needs_proof() {
    let torrents = |tag: &str| {
        let with_tag = |index: u64, more: Value| {
            with(
                torrent(index, "One"),
                &with(json!({"tags": format!("BT, {tag}")}), &more),
            )
        };
        vec![
            with_tag(1, json!({})),
            with_tag(2, json!({"size": 1})),
            with_tag(3, json!({"size": null})),
            with_tag(4, json!({"total_size": null})),
            with(torrent(5, "One"), &json!({"size": null})),
        ]
    };
    let h = Harness::new("dhnotall", setup(torrents("非全"), &json!({}))).await;
    h.round().await;
    assert_eq!(tags(&h), ["BT", "BT, 非全", "BT, 非全", "BT, 非全", "BT"]);
    h.finish().await;
    let h = Harness::new(
        "dhnotallsys",
        setup(
            torrents("MOVIEPILOT"),
            &json!({"not_select_all_tag": "MOVIEPILOT"}),
        ),
    )
    .await;
    h.round().await;
    assert_eq!(h.writes(), Vec::<Value>::new());
    h.finish().await;
}

/// 与 #99 同时处理一个下载器时不互相改来改去。
#[tokio::test]
async fn shares_tags_with_the_site_tag_plugin() {
    let neighbour = |more: Value| {
        let base = json!({"enabled": true, "enabled_tag": true, "downloaders": [QB], "site_prefix": "站点/"});
        with(base, &more)
    };
    let keyword_first = json!({"site_name_priority": false});
    let no_prefix = json!({"tag_prefix": ""});
    let cases = [
        // 前缀相同：不移除对方的“前缀加站点名称”。
        (
            &keyword_first,
            Some(neighbour(json!({}))),
            "PT, 站点/甲站",
            "PT, 站点/alpha, 站点/甲站",
        ),
        (&keyword_first, None, "PT, 站点/甲站", "PT, 站点/alpha"),
        (
            &keyword_first,
            Some(neighbour(json!({"enabled": false}))),
            "PT, 站点/甲站",
            "PT, 站点/alpha",
        ),
        (
            &keyword_first,
            Some(neighbour(json!({"enabled_tag": false}))),
            "PT, 站点/甲站",
            "PT, 站点/alpha",
        ),
        (
            &keyword_first,
            Some(neighbour(json!({"downloaders": ["别的"]}))),
            "PT, 站点/甲站",
            "PT, 站点/alpha",
        ),
        (
            &keyword_first,
            Some(neighbour(json!({"site_prefix": "PT-"}))),
            "PT, 站点/甲站",
            "PT, 站点/alpha",
        ),
        // 本插件没有前缀而对方有：对方会移除不带前缀的站点名称，不添加。
        (
            &no_prefix,
            Some(neighbour(json!({}))),
            "PT, 站点/甲站",
            "PT, 站点/甲站",
        ),
        (
            &no_prefix,
            Some(neighbour(json!({"site_prefix": ""}))),
            "PT",
            "PT, 甲站",
        ),
        (&no_prefix, None, "PT", "PT, 甲站"),
    ];
    for (index, (more, other, before, after)) in cases.into_iter().enumerate() {
        let mut setup = setup(vec![private(1, "t.alpha.example", before)], more);
        setup.others = other
            .into_iter()
            .map(|config| ("DownloadSiteTag".to_owned(), config))
            .collect();
        let h = Harness::new(&format!("dhshare{index}"), setup).await;
        h.round().await;
        assert_eq!(tags(&h), [after], "第 {index} 组");
        h.writes();
        h.round().await;
        assert_eq!(h.writes(), Vec::<Value>::new(), "第 {index} 组");
        h.finish().await;
    }
}

/// 添加失败就不移除旧标签；查询 Tracker 或站点失败时不写相应的标签。
#[tokio::test]
async fn failures_never_lose_tags() {
    let mut one = setup(
        vec![
            private(1, "t.alpha.example", "PT, 站点/alpha"),
            private(2, "t.alpha.example", ""),
        ],
        &json!({}),
    );
    one.clients[0].qb.fail = vec![
        ("torrents/addTags".to_owned(), 0, 1),
        ("torrents/trackers".to_owned(), 0, 1),
    ];
    let h = Harness::new("dhtagfail", one).await;
    h.round().await;
    assert_eq!(paths(&h.writes()), ["addTags"]);
    assert_eq!(tags(&h), ["PT, 站点/alpha", ""]);
    h.round().await;
    assert_eq!(tags(&h), ["PT, 站点/甲站", "PT, 站点/甲站"]);
    h.finish().await;

    let mut broken = setup(
        vec![private(1, "t.alpha.example", "站点/alpha")],
        &json!({}),
    );
    broken.sites.broken = true;
    let h = Harness::new("dhsitefail", broken).await;
    h.round().await;
    assert_eq!(tags(&h), ["PT, 站点/alpha"]);
    h.finish().await;
}

/// 个别任务失败时继续；连续失败五个就停下这个下载器，不再做种、删种，通知里写明。
#[tokio::test]
async fn repeated_failures_stop_the_downloader() {
    for (failures, writes, started) in [(4, 8, 4), (5, 5, 0)] {
        let torrents = (1..=8)
            .map(|index| {
                with(
                    torrent(index, "One"),
                    &json!({"tags": "", "state": "stoppedUP"}),
                )
            })
            .collect();
        let mut setup = setup(torrents, &json!({"下载器一_enable_seeding": true}));
        setup.clients[0].qb.fail = vec![("torrents/addTags".to_owned(), 0, failures)];
        let h = Harness::new(&format!("dhstop{failures}"), setup).await;
        h.round().await;
        let all = h.writes();
        let count = |path: &str| all.iter().filter(|write| write["path"] == path).count();
        assert_eq!(count("addTags"), writes);
        // 打标签失败的任务照样可以做种。
        assert!(count("start") >= started, "{all:?}");
        let text = h.messages()[0]["text"].as_str().expect("正文").to_owned();
        assert_eq!(text.contains("执行失败"), failures == 5, "{text}");
        assert_eq!(count("start") == 0, failures == 5);
        h.finish().await;
    }
}

/// 没有哈希的添加事件不处理，不会变成处理全部任务。
#[tokio::test]
async fn an_added_event_needs_a_hash() {
    let h = Harness::new(
        "dhadded",
        setup(
            vec![with(torrent(1, "One"), &json!({"tags": ""}))],
            &json!({}),
        ),
    )
    .await;
    for data in [
        json!({}),
        json!({"hash": null}),
        json!({"hash": ""}),
        json!({"hash": "all"}),
        json!({"hash": hash(2)}),
    ] {
        h.send(EventType::DownloadAdded, &data).await;
        assert_eq!(h.writes(), Vec::<Value>::new(), "{data}");
    }
    h.send(
        EventType::DownloadAdded,
        &json!({"hash": hash(1).to_uppercase()}),
    )
    .await;
    assert_eq!(tags(&h), ["BT"]);
    h.finish().await;
}

/// 总开关关着时“立即运行一次”照样打标签、做种，之后开关复位。
#[tokio::test]
async fn running_once_works_while_disabled() {
    let paused = with(
        torrent(1, "One"),
        &json!({"tags": "", "state": "stoppedUP"}),
    );
    let more = json!({"enable": false, "run_once": true, "下载器一_enable_seeding": true});
    let h = Harness::new("dhonceoff", setup(vec![paused], &more)).await;
    h.once().await;
    assert_eq!(paths(&h.writes()), ["addTags", "start"]);
    assert_eq!(h.config().await["run_once"], false);
    h.finish().await;
}

/// 没有启用任何任务时“立即运行一次”只复位开关。
#[tokio::test]
async fn running_once_without_tasks() {
    let more = json!({"run_once": true, "下载器一_enable": false});
    let h = Harness::new("dhoncenone", setup(vec![torrent(1, "One")], &more)).await;
    assert_eq!(h.config().await["run_once"], false);
    assert!(h.logged(&["任务配置无效，立即运行一次未执行"]));
    assert_eq!(h.qb().count("torrents/info"), 0);
    h.finish().await;
}

/// 写错的 cron 与数字只忽略这一项，插件照常加载。
#[tokio::test]
async fn wrong_values_are_ignored() {
    let more = json!({"cron": "不是表达式", "dashboard_widget_size": "宽", "dashboard_widget_refresh": [], "enable_dashboard_widget": true, "dashboard_widget_target_downloaders": [QB]});
    let h = Harness::new("dhwrong", setup(vec![torrent(1, "One")], &more)).await;
    assert!(h.logged(&["ERROR", "定时执行周期 不是表达式 无效"]));
    let board = h
        .runtime
        .dashboard(ID, "active_torrent_下载器一")
        .await
        .expect("组件");
    assert_eq!(
        (&board["cols"]["md"], &board["attrs"]["refresh"]),
        (&json!(12), &Value::Null)
    );
    h.send(EventType::DownloadAdded, &json!({"hash": hash(1)}))
        .await;
    assert_eq!(h.qb().count("torrents/info"), 3);
    h.finish().await;
}

/// 一大批源文件删除事件共用一次查询；剩余空间也不会每次刷新都查。
#[tokio::test]
async fn queries_are_shared() {
    let more = json!({
        "listen_source_file_event": true, "下载器一_enable_tagging": false, "下载器一_enable_delete": true, "enable_dashboard_speed_widget": true,
        "dashboard_speed_widget_target_downloaders": [QB],
    });
    let mut setup = setup(vec![torrent(1, "One")], &more);
    setup.clients[0].qb.transfer = json!({"dl_info_speed": 1});
    setup.clients[0].qb.server_state = json!({"free_space_on_disk": 1024});
    let h = Harness::new("dhshared", setup).await;
    for index in 0..5 {
        h.source(&format!("tv/Other/{index}.mkv")).await;
        h.runtime
            .dashboard(ID, "speed_下载器一")
            .await
            .expect("组件");
    }
    let count = |path: &str| h.qb().count(path);
    assert_eq!(
        (
            count("torrents/info"),
            count("transfer/info"),
            count("sync/maindata")
        ),
        (1, 5, 1)
    );
    h.finish().await;
}
