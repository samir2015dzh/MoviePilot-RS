//! 自动删种的每个条件都从正反两面验证：满足时删除，只差这一个条件时不删；数据文件按预期留着。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

mod support;

use mp_runtime::event::EventType;
use serde_json::{Value, json};
use support::webui::Qb;
use support::{Client, Harness, QB, Setup, delete_only, hash, now, torrent, with};

async fn harness(label: &str, torrents: Vec<Value>, config: &Value, files: &[&str]) -> Harness {
    let setup = Setup {
        clients: vec![Client::new(QB, torrents)],
        config: delete_only(config),
        files: files.iter().map(|file| (*file).to_owned()).collect(),
        ..Setup::default()
    };
    Harness::new(label, setup).await
}

/// 每一项只改一处的任务；第一个是没有改过的，应当被删除，其余都应当留着。
fn variants(base: &Value, changes: &[Value]) -> Vec<Value> {
    let changed = changes
        .iter()
        .zip(2..)
        .map(|(change, index)| with(with(base.clone(), &json!({"hash": hash(index)})), change));
    [base.clone()].into_iter().chain(changed).collect()
}

/// 与触发方式无关的条件，每一项都使任务不能删。
fn unfit() -> Vec<Value> {
    let mut changes: Vec<Value> = [
        "downloading",
        "stalledDL",
        "pausedDL",
        "stoppedDL",
        "queuedDL",
        "forcedDL",
        "checkingDL",
        "metaDL",
        "allocating",
        "checkingUP",
        "checkingResumeData",
        "moving",
        "error",
        "unknown",
        "",
        "将来的新状态",
    ]
    .iter()
    .map(|state| json!({"state": state}))
    .collect();
    changes.extend([
        json!({"tags": "BT, 刷流"}),
        json!({"tags": "刷流"}),
        json!({"hash": ""}),
        json!({"hash": "all"}),
        json!({"hash": null}),
        json!({"save_path": ""}),
        json!({"save_path": null}),
        json!({"save_path": "/"}),
        json!({"save_path": "tv"}),
        json!({"save_path": "{root}/tv/../tv"}),
        json!({"save_path": "{root}/没有挂载"}),
        json!({"save_path": "{root}/空目录"}),
        json!({"save_path": "{root}/movie"}),
        json!({"save_path": "{root}/tv/Show"}),
        json!({"content_path": ""}),
        json!({"content_path": null}),
        json!({"content_path": "/"}),
        json!({"content_path": "tv/Show"}),
        json!({"content_path": "{root}/tv"}),
        json!({"content_path": "{root}/tv/../tv/Show"}),
        json!({"content_path": "{root}/movie/Show"}),
        json!({"content_path": "{root}/movie/Gone", "save_path": "{root}/movie"}),
        json!({"added_on": null}),
        json!({"added_on": 0}),
        json!({"added_on": -1}),
        json!({"added_on": now().as_second() - 59}),
        json!({"added_on": now().as_second() + 3600}),
    ]);
    changes
}

const FILES: [&str; 4] = [
    "tv/Show/1.mkv",
    "tv/other.mkv",
    "movie/Show/1.mkv",
    "空目录/",
];

// ---------------------------------------------------------------------------
// 源文件删除事件
// ---------------------------------------------------------------------------

/// 只差一个条件就不删。
#[tokio::test]
async fn source_event_conditions() {
    let mut changes = unfit();
    changes.extend(
        [
            "", "show", "Show ", "Sho", "*", "Sho?", "[S]how", "/", "tv/Show",
        ]
        .map(|name| json!({"name": name})),
    );
    let torrents = variants(&torrent(1, "Show"), &changes);
    let count = torrents.len();
    let h = harness(
        "dhsource",
        torrents,
        &json!({"exclude_tags": "刷流"}),
        &FILES,
    )
    .await;
    h.root.remove("tv/Show");
    h.source("tv/Show/1.mkv").await;
    assert_eq!(h.deleted(), [(1, false)]);
    assert_eq!(h.qb().torrents.len(), count - 1);
    assert_eq!(h.root.files(), ["movie/Show/1.mkv", "tv/other.mkv"]);
    assert!(h.logged(&[
        "自动删种：Show",
        &hash(1),
        "原因：源文件删除事件",
        "不删除数据"
    ]));
    assert!(h.logged(&["不删除任务 Show", "数据路径与事件里的不是同一处"]));
    assert!(h.logged(&["不删除任务 Show", "没有添加时间"]));
    h.finish().await;
}

/// 各种已完成状态与丢失文件的都能删。
#[tokio::test]
async fn source_event_states() {
    let states = [
        "uploading",
        "stalledUP",
        "pausedUP",
        "stoppedUP",
        "queuedUP",
        "forcedUP",
        "missingFiles",
    ];
    let torrents = states
        .iter()
        .zip(1..)
        .map(|(state, index)| with(torrent(index, "Show"), &json!({"state": state})))
        .collect();
    let h = harness("dhstates", torrents, &json!({}), &FILES).await;
    h.root.remove("tv/Show");
    h.source("tv/Show/1.mkv").await;
    let deleted: Vec<u64> = h.deleted().iter().map(|(index, _)| *index).collect();
    assert_eq!(deleted, [1, 2, 3, 4, 5, 6, 7]);
    h.finish().await;
}

/// 还有数据文件时，延迟删种不删；提前删种只删任务。只剩残留时才连残留一起删。
#[tokio::test]
async fn data_files_decide() {
    let files = [
        "tv/Show/1.mkv",
        "tv/Show/2.mkv",
        "tv/Show/3.mkv.!qB",
        "tv/other.mkv",
    ];
    for (early, expected) in [(false, vec![]), (true, vec![(1, false)])] {
        let strategy = if early { "EARLY" } else { "DELAYED" };
        let config = json!({"event_delete_torrent_strategy": strategy});
        let h = harness(
            &format!("dhdata{early}"),
            vec![torrent(1, "Show")],
            &config,
            &files,
        )
        .await;
        // 源文件还在：事件过时了，哪种策略都不删。
        h.source("tv/Show/1.mkv").await;
        assert_eq!(h.deleted(), [], "{strategy}");
        assert!(h.logged(&["事件里的源文件现在还在"]));
        h.root.remove("tv/Show/1.mkv");
        h.source("tv/Show/1.mkv").await;
        assert_eq!(h.deleted(), expected, "{strategy}");
        assert_eq!(h.root.files(), &files[1..], "{strategy}");
        if !early {
            h.root.remove("tv/Show/2.mkv");
            h.source("tv/Show/2.mkv").await;
            assert_eq!(h.deleted(), [(1, true)]);
            assert_eq!(h.root.files(), ["tv/other.mkv"]);
            assert!(h.logged(&["自动删种：Show", "连同残留数据"]));
        }
        h.finish().await;
    }
}

/// 保存目录是空的，可能没有挂载；里面还有别的文件时才能确认。
#[tokio::test]
async fn an_empty_save_directory_proves_nothing() {
    for (extra, expected) in [(None, vec![]), (Some("tv/other.mkv"), vec![(1, false)])] {
        let files: Vec<&str> = ["tv/Show/1.mkv"].into_iter().chain(extra).collect();
        let h = harness(
            &format!("dhempty{}", files.len()),
            vec![torrent(1, "Show")],
            &json!({}),
            &files,
        )
        .await;
        h.root.remove("tv/Show");
        h.source("tv/Show/1.mkv").await;
        assert_eq!(h.deleted(), expected);
        h.finish().await;
    }
}

/// 下载器里的路径先按映射换成本机路径；没有映射、映射到别处的都不删。
#[tokio::test]
async fn paths_are_mapped_first() {
    let remote = with(
        torrent(1, "Show"),
        &json!({"save_path": "/downloads/tv", "content_path": "/downloads/tv/Show"}),
    );
    let client = |name: &str, index: u64, mapping: Value| Client {
        conf: json!({"path_mapping": mapping}),
        ..Client::new(
            name,
            vec![with(remote.clone(), &json!({"hash": hash(index)}))],
        )
    };
    let mut config = delete_only(&json!({}));
    for name in ["没有映射", "映射到别处"] {
        config = with(
            config,
            &json!({format!("{name}_enable"): true, format!("{name}_enable_delete"): true}),
        );
    }
    let h = Harness::new(
        "dhmapping",
        Setup {
            clients: vec![
                client(QB, 1, json!([["{root}", "/downloads"]])),
                client("没有映射", 2, json!([])),
                client("映射到别处", 3, json!([["{root}/movie", "/downloads"]])),
            ],
            config,
            files: FILES.iter().map(|file| (*file).to_owned()).collect(),
            ..Setup::default()
        },
    )
    .await;
    h.root.remove("tv/Show");
    h.source("tv/Show/1.mkv").await;
    assert_eq!(h.deleted(), [(1, false)]);
    h.finish().await;
}

/// 关掉任何一个开关都不删。
#[tokio::test]
async fn every_switch_must_be_on() {
    let h = harness("dhswitches", vec![torrent(1, "Show")], &json!({}), &FILES).await;
    h.root.remove("tv/Show");
    for key in [
        "enable",
        "listen_source_file_event",
        "下载器一_enable",
        "下载器一_enable_delete",
    ] {
        h.configure(delete_only(&json!({key: false}))).await;
        if matches!(key, "下载器一_enable" | "下载器一_enable_delete") {
            // 没有任何启用的任务时插件不算启用，开着组件才会收到事件。
            h.configure(delete_only(
                &json!({key: false, "enable_dashboard_widget": true}),
            ))
            .await;
            h.source("tv/Show/1.mkv").await;
        } else {
            h.send(
                EventType::DownloadFileDeleted,
                &json!({"src": "{root}/tv/Show/1.mkv"}),
            )
            .await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(h.writes(), Vec::<Value>::new(), "{key}");
    }
    h.configure(delete_only(&json!({}))).await;
    h.source("tv/Show/1.mkv").await;
    assert_eq!(h.deleted(), [(1, false)]);
    h.finish().await;
}

/// 事件里没有路径、路径不正常时不处理。
#[tokio::test]
async fn odd_source_paths_are_ignored() {
    let h = harness("dhoddsrc", vec![torrent(1, "Show")], &json!({}), &FILES).await;
    h.root.remove("tv/Show");
    for src in [json!(""), json!(null), json!(5)] {
        let kind = EventType::DownloadFileDeleted;
        if src == 5 {
            h.deletion(kind, &json!({"src": src})).await;
        } else {
            h.send(kind, &json!({"src": src})).await;
        }
    }
    for src in [
        "Show",
        "tv/Show/1.mkv",
        "{root}/tv/../tv/Show/1.mkv",
        "/Show/1.mkv",
        "/",
    ] {
        h.deletion(EventType::DownloadFileDeleted, &json!({"src": src}))
            .await;
        assert_eq!(h.deleted(), [], "{src}");
    }
    h.source("tv/Show/1.mkv").await;
    assert_eq!(h.deleted(), [(1, false)]);
    h.finish().await;
}

// ---------------------------------------------------------------------------
// 下载任务删除事件
// ---------------------------------------------------------------------------

fn snapshot(more: &Value) -> Value {
    let base = json!({
        "downloader": QB, "hash": hash(999), "title": "Show", "size": 1001.0, "save_path": "{root}/tv", "content_path": "{root}/tv/Show",
        "path": "{root}/tv/Show",
    });
    with(base, more)
}

#[tokio::test]
async fn task_event_conditions() {
    let mut changes = unfit();
    changes.extend([
        json!({"name": "show"}),
        json!({"name": ""}),
        json!({"total_size": 1000}),
        json!({"total_size": null}),
        json!({"total_size": 0}),
    ]);
    let torrents = variants(&torrent(1, "Show"), &changes);
    let h = harness("dhtask", torrents, &json!({"exclude_tags": "刷流"}), &FILES).await;
    let kind = EventType::DownloadDeleted;
    // 数据还在：无论哪种策略都不删。
    h.deletion(kind, &json!({"torrents": [snapshot(&json!({}))]}))
        .await;
    assert_eq!(h.deleted(), []);
    h.root.remove("tv/Show");
    // 快照只差一项。
    for change in [
        json!({"title": ""}),
        json!({"title": null}),
        json!({"title": "别的"}),
        json!({"size": 1.0}),
        json!({"size": null}),
        json!({"size": 0}),
        json!({"content_path": "", "path": ""}),
        json!({"content_path": null, "path": null}),
        json!({"content_path": "{root}/movie/Show"}),
        json!({"content_path": "{root}/tv"}),
        json!({"content_path": "Show"}),
        json!({"content_path": "", "path": "{root}/tv/Other"}),
    ] {
        h.deletion(kind, &json!({"torrents": [snapshot(&change)]}))
            .await;
        assert_eq!(h.deleted(), [], "{change}");
    }
    // 任务只差一项的都留着；快照不止一个时逐个看。
    let other = snapshot(&json!({"title": "别的"}));
    h.deletion(
        kind,
        &json!({"torrents": [null, "不是对象", other, snapshot(&json!({}))]}),
    )
    .await;
    assert_eq!(h.deleted(), [(1, false)]);
    assert!(h.logged(&["自动删种：Show", "原因：下载任务删除事件", "不删除数据"]));
    assert_eq!(h.root.files(), ["movie/Show/1.mkv", "tv/other.mkv"]);
    h.finish().await;
}

/// 没有 `content_path` 时用 `path`；只剩残留时连残留一起删；提前删种也不会删掉还有数据的。
#[tokio::test]
async fn task_event_leftovers() {
    let files = ["tv/Show/1.mkv", "tv/Show/2.mkv.!qB", "tv/other.mkv"];
    let config = json!({"event_delete_torrent_strategy": "EARLY"});
    let h = harness("dhtaskleft", vec![torrent(1, "Show")], &config, &files).await;
    let data = json!({"torrents": [snapshot(&json!({"content_path": ""}))]});
    h.deletion(EventType::DownloadDeleted, &data).await;
    assert_eq!(h.deleted(), []);
    h.root.remove("tv/Show/1.mkv");
    h.deletion(EventType::DownloadDeleted, &data).await;
    assert_eq!(h.deleted(), [(1, true)]);
    assert_eq!(h.root.files(), ["tv/other.mkv"]);
    h.finish().await;
}

/// 没有任务信息的事件不处理。
#[tokio::test]
async fn empty_task_events_are_ignored() {
    let h = harness(
        "dhtaskempty",
        vec![torrent(1, "Show")],
        &json!({}),
        &["tv/other.mkv"],
    )
    .await;
    for torrents in [
        json!(null),
        json!([]),
        json!([null]),
        json!("all"),
        json!([[]]),
    ] {
        h.send(
            EventType::DownloadDeleted,
            &json!({"hash": hash(1), "torrents": torrents}),
        )
        .await;
    }
    assert!(h.logged(&["删除事件的信息不全"]) && !h.logged(&["删除事件处理完成"]));
    h.deletion(
        EventType::DownloadDeleted,
        &json!({"torrents": [snapshot(&json!({}))]}),
    )
    .await;
    assert_eq!(h.deleted(), [(1, false)]);
    h.finish().await;
}

// ---------------------------------------------------------------------------
// 删除前重新查询
// ---------------------------------------------------------------------------

/// 列表查到之后任务变了，就不删。
#[tokio::test]
async fn tasks_are_checked_again() {
    let changes = [
        json!({"state": "downloading"}),
        json!({"state": "moving"}),
        json!({"tags": "BT, 刷流"}),
        json!({"added_on": 1_750_000_000}),
        json!({"added_on": null}),
        json!({"name": "Renamed"}),
        json!({"content_path": "/elsewhere/Show"}),
        json!({"save_path": ""}),
        json!({"hash": hash(500)}),
    ];
    let count = changes.len() as u64;
    let torrents = (1..=count + 1)
        .map(|index| torrent(index, "Show"))
        .collect();
    let mut client = Client::new(QB, torrents);
    for (index, change) in (1..).zip(changes) {
        // 第一次是列表，之后每个任务各查一次。
        let skip = usize::try_from(index).expect("编号");
        client.qb.before.push((
            "torrents/info".to_owned(),
            skip,
            Box::new(move |qb: &mut Qb| {
                let item = qb.torrent(&hash(index));
                *item = with(item.clone(), &change);
            }),
        ));
    }
    let h = Harness::new(
        "dhrecheck",
        Setup {
            clients: vec![client],
            config: delete_only(&json!({"exclude_tags": "刷流"})),
            files: FILES.iter().map(|file| (*file).to_owned()).collect(),
            ..Setup::default()
        },
    )
    .await;
    h.root.remove("tv/Show");
    h.source("tv/Show/1.mkv").await;
    assert_eq!(h.deleted(), [(count + 1, false)]);
    assert!(h.logged(&["任务已经不在下载器里"]) && h.logged(&["任务已经重新添加过"]));
    assert!(h.logged(&["已经不满足删除条件"]));
    h.finish().await;
}

/// 重新查询失败、数据文件又出现、源文件又出现时都不删。
#[tokio::test]
async fn files_are_checked_again() {
    for (index, (file, fail)) in [
        (Some("tv/Show/2.mkv"), false),
        (Some("tv/Show/1.mkv"), false),
        (None, true),
        (None, false),
    ]
    .into_iter()
    .enumerate()
    {
        let h = harness(
            &format!("dhagain{index}"),
            vec![torrent(1, "Show")],
            &json!({}),
            &FILES,
        )
        .await;
        h.root.remove("tv/Show");
        if fail {
            h.qb().fail.push(("torrents/info".to_owned(), 1, 1));
        }
        if let Some(file) = file {
            let path = h.root.path().join(file);
            let hook = Box::new(move |_: &mut Qb| {
                std::fs::create_dir_all(path.parent().expect("目录")).expect("建目录");
                std::fs::write(&path, "新的数据").expect("建文件");
            });
            h.qb().before.push(("torrents/info".to_owned(), 1, hook));
        }
        h.source("tv/Show/1.mkv").await;
        let expected = if file.is_none() && !fail {
            vec![(1, false)]
        } else {
            vec![]
        };
        assert_eq!(h.deleted(), expected, "{file:?} {fail}");
        assert_eq!(h.qb().count("torrents/info"), 2);
        h.finish().await;
    }
}

/// 列表查询失败时什么都不做；下载器拒绝删除时不计入数量。
#[tokio::test]
async fn failures_delete_nothing() {
    let h = harness("dhfail", vec![torrent(1, "Show")], &json!({}), &FILES).await;
    h.root.remove("tv/Show");
    h.qb().fail = vec![
        ("torrents/info".to_owned(), 0, 1),
        ("torrents/delete".to_owned(), 0, 1),
    ];
    h.source("tv/Show/1.mkv").await;
    assert_eq!(h.deleted(), []);
    h.source("tv/Show/1.mkv").await;
    assert_eq!(h.deleted(), [(1, false)]);
    assert_eq!(h.messages(), Vec::<Value>::new());
    assert!(h.logged(&["WARN", "自动删种失败：Show"]));
    assert_eq!(h.qb().torrents.len(), 1);
    h.source("tv/Show/1.mkv").await;
    assert_eq!(h.deleted(), [(1, false)]);
    assert_eq!(h.messages().len(), 1);
    h.finish().await;
}

// ---------------------------------------------------------------------------
// 丢失文件
// ---------------------------------------------------------------------------

fn missing(index: u64, name: &str) -> Value {
    with(torrent(index, name), &json!({"state": "missingFiles"}))
}

/// 一百个正常的任务，使上限到 10 个。
fn healthy() -> impl Iterator<Item = Value> {
    (1000..1100).map(|index| torrent(index, "Healthy"))
}

/// 两轮都丢失才删，只删任务；只差一个条件的都留着。
#[tokio::test]
async fn missing_conditions() {
    let mut torrents = vec![missing(1, "Gone")];
    torrents.extend([
        with(missing(2, "Gone"), &json!({"tags": "刷流"})),
        missing(3, "Healthy"),
        with(missing(4, "Gone"), &json!({"content_path": ""})),
        with(missing(5, "Gone"), &json!({"content_path": "{root}/tv"})),
        with(
            missing(6, "Gone"),
            &json!({"save_path": "{root}/没有挂载", "content_path": "{root}/没有挂载/Gone"}),
        ),
        with(
            missing(7, "Gone"),
            &json!({"save_path": "{root}/空目录", "content_path": "{root}/空目录/Gone"}),
        ),
        with(missing(8, "Gone"), &json!({"added_on": 0})),
        with(missing(9, "Gone"), &json!({"hash": ""})),
    ]);
    torrents.extend(healthy());
    let files = ["tv/Healthy/1.mkv", "tv/other.mkv", "空目录/"];
    let h = harness(
        "dhmissing",
        torrents,
        &json!({"exclude_tags": "刷流"}),
        &files,
    )
    .await;
    h.round().await;
    assert_eq!(h.deleted(), []);
    h.wait(9);
    h.round().await;
    assert_eq!(h.deleted(), []);
    h.wait(1);
    h.round().await;
    assert_eq!(h.deleted(), [(1, false)]);
    assert!(h.logged(&["自动删种：Gone", &hash(1), "原因：丢失文件", "不删除数据"]));
    assert!(h.logged(&["不删除任务 Healthy", "本机还能看到它的文件"]));
    assert_eq!(h.root.files(), &files[..2]);
    h.wait(60);
    h.round().await;
    assert_eq!((h.deleted(), h.alerts()), (vec![], vec![]));
    h.finish().await;
}

/// 中间恢复过、查询失败过、关过开关的，都从头再看。
#[tokio::test]
async fn a_break_starts_over() {
    let torrents: Vec<Value> = [missing(1, "Gone")].into_iter().chain(healthy()).collect();
    let h = harness("dhbreak", torrents, &json!({}), &["tv/other.mkv"]).await;
    for step in ["恢复", "查询失败", "关掉删种", "重新添加", "删除前恢复"] {
        h.round().await;
        h.wait(11);
        match step {
            "恢复" => {
                h.qb().torrent(&hash(1))["state"] = json!("stalledUP");
                h.round().await;
                h.qb().torrent(&hash(1))["state"] = json!("missingFiles");
            }
            "查询失败" => {
                h.qb().fail.push(("torrents/info".to_owned(), 0, 1));
                h.round().await;
            }
            "关掉删种" => {
                let config =
                    json!({"下载器一_enable_delete": false, "下载器一_enable_seeding": true});
                h.configure(delete_only(&config)).await;
                h.round().await;
                h.configure(delete_only(&json!({}))).await;
            }
            "重新添加" => h.qb().torrent(&hash(1))["added_on"] = json!(1_750_000_000),
            _ => {
                let hook =
                    Box::new(|qb: &mut Qb| qb.torrent(&hash(1))["state"] = json!("stalledUP"));
                h.qb().before.push(("torrents/info".to_owned(), 1, hook));
            }
        }
        h.round().await;
        assert_eq!(h.deleted(), [], "{step}");
        // 清掉这一步留下的记录。
        h.qb().torrent(&hash(1))["state"] = json!("stalledUP");
        h.round().await;
        h.qb().torrent(&hash(1))["state"] = json!("missingFiles");
    }
    h.round().await;
    h.wait(11);
    h.round().await;
    assert_eq!(h.deleted(), [(1, false)]);
    h.finish().await;
}

/// 太多任务同时丢失文件时一个都不删，只提醒一次；减少以后从头再看。
#[tokio::test]
async fn too_many_missing_tasks() {
    let torrents: Vec<Value> = (1..=11)
        .map(|index| missing(index, "Gone"))
        .chain(healthy())
        .collect();
    let h = harness("dhmany", torrents, &json!({}), &["tv/other.mkv"]).await;
    for _ in 0..3 {
        h.round().await;
        h.wait(11);
    }
    assert_eq!(h.deleted(), []);
    let alerts = h.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(
        alerts[0].1.contains("下载器[下载器一]") && alerts[0].1.contains("11 个丢失文件"),
        "{alerts:?}"
    );
    let messages = h.messages();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(
        messages[0]["text"]
            .as_str()
            .expect("正文")
            .contains("自动删种已停下"),
        "{messages:?}"
    );
    // 恢复了一个，剩十个，刚好不超过上限。
    h.qb().torrent(&hash(11))["state"] = json!("stalledUP");
    h.round().await;
    assert_eq!(h.deleted(), []);
    h.wait(11);
    h.round().await;
    assert_eq!(h.deleted().len(), 10);
    assert_eq!(h.alerts(), []);
    h.finish().await;
}

/// 事件触发的运行不处理别的丢失文件的任务，也不算作一轮。
#[tokio::test]
async fn events_leave_other_missing_tasks_alone() {
    let torrents: Vec<Value> = [torrent(2, "Show"), missing(1, "Gone")]
        .into_iter()
        .chain(healthy())
        .collect();
    let h = harness("dhmissevent", torrents, &json!({}), &FILES).await;
    h.root.remove("tv/Show");
    h.source("tv/Show/1.mkv").await;
    assert_eq!(h.deleted(), [(2, false)]);
    h.wait(11);
    h.source("tv/Show/1.mkv").await;
    h.send(EventType::DownloadAdded, &json!({"hash": hash(1)}))
        .await;
    h.round().await;
    assert_eq!(h.deleted(), []);
    h.wait(11);
    h.round().await;
    assert_eq!(h.deleted(), [(1, false)]);
    h.finish().await;
}

/// 总开关关着时，“立即运行一次”不删种；打开时与定时服务算作同样的一轮。
#[tokio::test]
async fn running_once_respects_the_main_switch() {
    let torrents: Vec<Value> = [missing(1, "Gone")].into_iter().chain(healthy()).collect();
    let h = harness("dhonce", torrents, &json!({}), &["tv/other.mkv"]).await;
    h.round().await;
    h.wait(11);
    h.configure(delete_only(&json!({"enable": false, "run_once": true})))
        .await;
    h.once().await;
    assert_eq!(h.deleted(), []);
    // 关着的这一次没有看，之前的记录也不算数。
    h.configure(delete_only(&json!({}))).await;
    h.round().await;
    assert_eq!(h.deleted(), []);
    h.wait(11);
    h.round().await;
    assert_eq!(h.deleted(), [(1, false)]);
    h.finish().await;
}
