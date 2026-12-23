//! 写 Emby 与媒体目录的条件：对拍里看不出来的部分，正反两面都有。对照 crate 说明里的条件表。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

mod support;

use std::sync::Arc;
use std::time::Duration;

use mp_plugin::ApiReply;
use serde_json::{Map, Value, json};
use support::{Harness, LIMIT, Options, image_route, jpeg, list, lock, reply};
use tokio::sync::Semaphore;

const TITLE: &str = "合成剧";

fn series() -> Value {
    json!({"Id": "s1", "Type": "Series", "Name": TITLE, "ProductionYear": 2024, "ProviderIds": {"Tmdb": "101"}, "ImageTags": {}})
}

fn held(number: i64) -> Value {
    json!({
        "Id": format!("e{number}"), "Type": "Episode", "SeriesId": "s1", "Name": format!("旧标题{number}"), "Overview": "旧简介",
        "ParentIndexNumber": 1, "IndexNumber": number, "LockData": false, "LockedFields": [], "ImageTags": {"Primary": "scraped"},
        "Path": format!("/media/{TITLE}/Season 1/{TITLE} - S01E{number:02}.mkv"),
    })
}

fn library(count: i64) -> Value {
    std::iter::once(series())
        .chain((1..=count).map(held))
        .collect()
}

/// 剧集组的一季，`ids` 是 TMDB 分集编号。
fn season(ids: impl IntoIterator<Item = i64>) -> Value {
    let episodes = ids.into_iter().enumerate().map(|(order, id)| {
        json!({
            "id": id, "order": order, "name": format!("新标题{id}"), "overview": "新简介", "still_path": format!("/a{id}.jpg"),
            "vote_average": 8.0,
        })
    });
    json!([{"order": 1, "episodes": episodes.collect::<Value>()}])
}

fn config(extra: &Value) -> Value {
    let mut config = json!({"enabled": true, "notify": true, "autorun": true, "delay": 0});
    merge(&mut config, extra);
    config
}

fn merge(into: &mut Value, extra: &Value) {
    let extra = extra.as_object().expect("对象").clone();
    into.as_object_mut().expect("对象").extend(extra);
}

/// 三集、一个对得上的剧集组；`extra` 覆盖同名的部分。
fn scenario(extra: &Value) -> Value {
    let mut scenario = json!({
        "config": config(&json!({})),
        "items": library(3),
        "groups": [{"id": "g1", "name": "甲"}],
        "seasons": {"g1": season(11..=13)},
    });
    merge(&mut scenario, extra);
    scenario
}

fn media() -> Value {
    json!({"type": "电视剧", "title": TITLE, "year": "2024", "media_source": "themoviedb", "media_id": "101"})
}

fn record(groups: &Value) -> Value {
    json!({"tmdb:101": {"episode_groups": groups, "mediainfo_dict": media()}})
}

async fn harness(label: &'static str, extra: &Value) -> Harness {
    let options = Options {
        label,
        ..Options::default()
    };
    Harness::new(&scenario(extra), options).await
}

/// 各集现在的标题与主图标签。
fn state(harness: &Harness) -> Vec<(String, String)> {
    let stand = lock(&harness.emby.0);
    let episodes = stand.items.values().filter(|item| item["Id"] != "s1");
    let text = |value: &Value| value.as_str().unwrap_or("没有").to_owned();
    episodes
        .map(|item| (text(&item["Name"]), text(&item["ImageTags"]["Primary"])))
        .collect()
}

fn set_fault(harness: &Harness, request: &str, answer: Value) {
    lock(&harness.emby.0)
        .faults
        .insert(request.to_owned(), answer);
}

fn clear_faults(harness: &Harness) {
    lock(&harness.emby.0).faults.clear();
}

/// 反复查看，直到成立。
async fn until(what: &str, ready: impl Fn() -> bool) {
    let wait = async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let done = tokio::time::timeout(LIMIT, wait).await;
    assert!(done.is_ok(), "没有等到：{what}");
}

const GET_2: &str = "GET /emby/Users/user-1/Items/e2";
const SEARCH: &str = "GET /emby/Items";
const EPISODES: &str = "GET /emby/Shows/s1/Episodes";

/// 条目查不到、不是分集或内容不对时只跳过这一集，手动执行算失败。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unexpected_items_are_skipped() {
    let mut movie = held(2);
    movie["Type"] = json!("Movie");
    let mut odd = held(2);
    odd["LockedFields"] = json!("Name");
    for answer in [json!(500), json!("<html>"), json!([1]), movie, odd] {
        let setup = json!({"config": config(&json!({"autorun": false})), "data": record(&json!([{"id": "g1"}]))});
        let harness = harness("odd", &setup).await;
        set_fault(&harness, GET_2, answer.clone());
        let (success, message) = reply(&harness.start("g1").await);
        assert_eq!(
            (success, message.as_str()),
            (false, "执行失败, 请查看插件日志"),
            "{answer}"
        );
        assert_eq!(harness.titles(), ["【剧集组处理结果: 失败】"]);
        assert_eq!(
            harness.emby.writes(),
            ["e1", "e1/Images/Primary", "e3", "e3/Images/Primary"]
        );
        // 好了以后再执行一次，只补没有写成的
        clear_faults(&harness);
        harness.emby.clear_log();
        assert!(reply(&harness.start("g1").await).0);
        assert_eq!(harness.emby.writes(), ["e2", "e2/Images/Primary"]);
        harness.finish().await;
    }
}

/// 不能确定是哪一部剧，或者分集列表可能不全时，什么都不写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anything_unsure_leaves_the_series_alone() {
    let mut nameless = series();
    nameless["ProviderIds"] = json!({});
    let found = |total: &Value| json!({"Items": [nameless], "TotalRecordCount": total});
    let mut items = list(&library(3));
    items[0] = nameless.clone();
    let mut listed = Map::new();
    listed.insert("Items".to_owned(), items[1..].iter().cloned().collect());
    let cases = [
        // 没有编号时要看全部搜索结果，才知道是不是唯一
        (SEARCH, found(&json!(1)), true),
        (SEARCH, found(&json!(60)), false),
        (SEARCH, found(&Value::Null), false),
        (SEARCH, json!("<html>"), false),
        (SEARCH, json!(302), false),
        (
            EPISODES,
            json!({"Items": items[1..], "TotalRecordCount": 3}),
            true,
        ),
        (
            EPISODES,
            json!({"Items": items[1..], "TotalRecordCount": 4}),
            false,
        ),
        (EPISODES, listed.into(), false),
        (
            EPISODES,
            json!({"Items": [1, 2, 3], "TotalRecordCount": 3}),
            false,
        ),
        (EPISODES, json!("[]"), false),
    ];
    for (request, answer, written) in cases {
        let harness = harness("unsure", &json!({"items": items})).await;
        set_fault(&harness, request, answer.clone());
        harness.transfer(&media()).await;
        assert_eq!(
            !harness.emby.writes().is_empty(),
            written,
            "{request} {answer}"
        );
        assert_eq!(!harness.titles().is_empty(), written);
        harness.finish().await;
    }
}

/// 图没有传成时，条目已经写好并锁定，下次只接着传图；都做完之后不再写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_next_run_continues_where_the_last_one_failed() {
    let harness = harness("resume", &json!({})).await;
    set_fault(&harness, "POST /emby/Items/e1", json!(500));
    set_fault(&harness, "POST /emby/Items/e2/Images/Primary", json!(500));
    harness.transfer(&media()).await;
    let scraped = "scraped".to_owned();
    let expected = [
        ("旧标题1".to_owned(), scraped.clone()),
        ("新标题12".to_owned(), scraped),
        ("新标题13".to_owned(), "uploaded-1".to_owned()),
    ];
    assert_eq!(state(&harness), expected);
    assert_eq!(harness.emby.item("e2")["LockData"], true);
    clear_faults(&harness);
    harness.emby.clear_log();
    harness.transfer(&media()).await;
    assert_eq!(
        harness.emby.writes(),
        ["e1", "e1/Images/Primary", "e2/Images/Primary"]
    );
    harness.emby.clear_log();
    assert_eq!(harness.titles().len(), 2);
    harness.transfer(&media()).await;
    assert_eq!((harness.emby.writes(), harness.titles()), (vec![], vec![]));
    harness.finish().await;
}

/// 上次没有传完，但所有者后来自己换了图：不盖掉。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unfinished_upload_does_not_replace_a_new_picture() {
    let harness = harness("ownpic", &json!({})).await;
    set_fault(&harness, "POST /emby/Items/e2/Images/Primary", json!(500));
    harness.transfer(&media()).await;
    clear_faults(&harness);
    lock(&harness.emby.0).items["e2"]["ImageTags"]["Primary"] = json!("owner");
    harness.emby.clear_log();
    harness.transfer(&media()).await;
    assert_eq!(harness.emby.writes(), Vec::<String>::new());
    // 删掉图之后会补上
    lock(&harness.emby.0).items["e2"]["ImageTags"] = json!({});
    harness.transfer(&media()).await;
    assert_eq!(harness.emby.writes(), ["e2/Images/Primary"]);
    harness.finish().await;
}

/// 连着三集失败就停下这一个 Emby，别的照常处理。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_server_is_left_after_three_episodes() {
    let faults: Map<String, Value> = (1..=5)
        .map(|number| (format!("POST /emby/Items/e{number}"), json!(500)))
        .collect();
    let setup = scenario(
        &json!({"items": library(5), "seasons": {"g1": season(11..=15)}, "faults": faults}),
    );
    let options = Options {
        second: true,
        label: "streak",
        ..Options::default()
    };
    let harness = Harness::new(&setup, options).await;
    harness.transfer(&media()).await;
    assert_eq!(harness.emby.writes(), ["e1", "e2", "e3"]);
    assert_eq!(harness.other.writes().len(), 10);
    // 两个服务器的条目编号相同，各记各的
    let data = harness.data().await;
    let images = &data["tmdb:101"]["image_state"];
    assert_eq!(images["客厅"]["e1"], json!({"still": "/a11.jpg"}));
    assert_eq!(
        images["家里"]["e1"],
        json!({"still": "/a11.jpg", "pending": "scraped"})
    );
    harness.finish().await;
}

/// 1×1 的 PNG。
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\0\0\0\0\x3a\x7e\x9b\x55\0\0\0\x0aIDATx\x9cc\x60\0\0\0\x02\0\x01\x48\xaf\xa4\x71\0\0\0\0IEND\xaeB\x60\x82";

/// 只从配置的域名取，不跟随重定向，有大小上限，是图片才写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_real_pictures_are_used() {
    let huge = [jpeg("huge"), vec![0; 20 * 1024 * 1024]].concat();
    let images = [
        ("good".to_owned(), jpeg("good")),
        ("png".to_owned(), PNG.to_vec()),
        ("huge".to_owned(), huge),
        (
            "svg".to_owned(),
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec(),
        ),
        ("cut".to_owned(), jpeg("cut")[..12].to_vec()),
    ];
    let cases = [
        (json!({"image": "good"}), Some("image/jpeg")),
        (json!({"image": "png"}), Some("image/png")),
        (json!({"image": "huge"}), None),
        (json!({"image": "svg"}), None),
        (json!({"image": "cut"}), None),
        (
            json!({"text": "<html>请登录</html>", "content_type": "image/jpeg"}),
            None,
        ),
        (json!({"status": 404, "image": "good"}), None),
        (
            json!({"status": 302, "image": "good", "headers": {"location": "/t/p/original/other.jpg"}}),
            None,
        ),
    ];
    let setup = json!({"items": library(1), "seasons": {"g1": season([11])}});
    let harness = harness("picture", &setup).await;
    harness.proxy.set_images(images.into_iter().collect());
    for (answer, kind) in cases {
        lock(&harness.emby.0).items["e1"] = held(1);
        // 每次都当作没有传过
        harness
            .save("tmdb:101", &record(&json!([{"id": "g1"}]))["tmdb:101"])
            .await;
        let other = image_route("/other.jpg", &json!({"image": "good"}));
        harness
            .proxy
            .configure(&[image_route("/a11.jpg", &answer), other], None);
        harness.emby.clear_log();
        harness.transfer(&media()).await;
        assert_eq!(
            harness.downloads(),
            ["https://image.tmdb.org/t/p/original/a11.jpg"],
            "{answer}"
        );
        let log = lock(&harness.emby.0).log.clone();
        let upload = log
            .iter()
            .find(|entry| entry["request"] == "POST /emby/Items/e1/Images/Primary");
        assert_eq!(
            upload.and_then(|entry| entry["type"].as_str()),
            kind,
            "{answer}"
        );
        assert_eq!(harness.emby.item("e1")["Name"], "新标题11");
    }
    harness.finish().await;
}

/// 分集图的路径与设置里的域名不对时，一个请求也不发。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn odd_picture_addresses_are_never_requested() {
    for (domain, still) in [
        ("image.tmdb.org", "//evil.example/a.jpg"),
        ("image.tmdb.org", "/../a.jpg"),
        ("image.tmdb.org", "https://evil.example/a.jpg"),
        ("evil.example/x?", "/a11.jpg"),
        ("user:pass@image.tmdb.org", "/a11.jpg"),
    ] {
        let mut seasons = season([11]);
        seasons[0]["episodes"][0]["still_path"] = json!(still);
        let setup = json!({"items": library(1), "seasons": {"g1": seasons}});
        let harness = harness("address", &setup).await;
        lock(&harness.settings).image_domain = domain.to_owned();
        harness.transfer(&media()).await;
        assert_eq!(
            harness.downloads(),
            Vec::<String>::new(),
            "{domain} {still}"
        );
        assert_eq!(harness.emby.writes(), ["e1"], "{domain} {still}");
        harness.finish().await;
    }
}

/// 停机时做完手上的请求就停，不再写后面的。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_ends_before_the_next_episode() {
    let harness = harness("stop", &json!({})).await;
    let gate = Arc::new(Semaphore::new(0));
    lock(&harness.emby.0).gate = Some((GET_2.to_owned(), Arc::clone(&gate)));
    let transfer = async {
        // 停机时正在处理的事件可能报错，只看写了什么
        let event = json!({"meta": {}, "mediainfo": media()});
        let kind = mp_runtime::event::EventType::TransferComplete;
        let _ = harness
            .bus
            .send_event_strict(kind, Some(event), None, None)
            .await;
    };
    let stop = async {
        until("第一集写完", || harness.emby.writes().len() == 2).await;
        tokio::join!(harness.runtime.stop(), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            gate.add_permits(9);
        });
    };
    tokio::join!(transfer, stop);
    let written = harness.emby.writes();
    assert!(
        written.iter().all(|write| !write.starts_with("e3")),
        "{written:?}"
    );
    harness.finish().await;
}

/// 同一部剧同时只有一个在刮削：重复点击直接说明，不排队、不重复写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_click_is_refused_while_running() {
    let setup = json!({"config": config(&json!({"autorun": false})), "data": record(&json!([{"id": "g1"}]))});
    let harness = harness("click", &setup).await;
    let gate = Arc::new(Semaphore::new(0));
    lock(&harness.emby.0).gate = Some((GET_2.to_owned(), Arc::clone(&gate)));
    let second = async {
        until("第一集写完", || harness.emby.writes().len() == 2).await;
        let answer = reply(&harness.start("g1").await);
        gate.add_permits(9);
        answer
    };
    let (first, second) = tokio::join!(harness.start("g1"), second);
    assert_eq!(reply(&first), (true, "刮削剧集组, 执行成功!".to_owned()));
    assert_eq!(second, (false, "正在刮削中，请稍等!".to_owned()));
    assert_eq!(harness.emby.writes().len(), 6);
    assert_eq!((harness.alerts().len(), harness.titles().len()), (2, 1));
    // 做完以后可以再来
    assert!(reply(&harness.start("g1").await).0);
    harness.finish().await;
}

/// 很慢时接口先应答，后台接着做完，结果看系统消息。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_runs_answer_before_they_finish() {
    let setup = json!({"config": config(&json!({"autorun": false})), "data": record(&json!([{"id": "g1"}]))});
    let options = Options {
        reply_within: Some(Duration::from_millis(50)),
        label: "slow",
        ..Options::default()
    };
    let harness = Harness::new(&scenario(&setup), options).await;
    let gate = Arc::new(Semaphore::new(0));
    lock(&harness.emby.0).gate = Some((GET_2.to_owned(), Arc::clone(&gate)));
    let answer = reply(&harness.start("g1").await);
    assert_eq!(
        answer,
        (true, "已在后台刮削，完成后会有系统消息".to_owned())
    );
    // 执行期间忽略这部剧：做完也不会把数据写回来
    let query = json!({"media_source": "themoviedb", "media_id": "101"});
    assert!(reply(&harness.call("delete_media_database", &query).await).0);
    gate.add_permits(9);
    until("成功的系统消息", || {
        lock(&harness.host.alerts).len() == 2
    })
    .await;
    let alerts = harness.alerts();
    assert_eq!(
        alerts[1],
        ("剧集组刮削".to_owned(), "刮削剧集组, 执行成功!".to_owned())
    );
    assert_eq!(harness.emby.writes().len(), 6);
    assert_eq!(harness.data().await, json!({}));
    harness.finish().await;
}

/// 一批入库只刮削一次，用最后一次的内容。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_of_transfers_runs_once() {
    let harness = harness("batch", &json!({"config": config(&json!({"delay": 4}))})).await;
    harness.transfer(&media()).await;
    *lock(&harness.groups.groups) = json!([{"id": "g1", "name": "甲"}, {"id": "g1", "name": "甲"}]);
    harness.transfer(&media()).await;
    assert_eq!(harness.emby.writes(), Vec::<String>::new());
    until("通知", || !lock(&harness.host.messages).is_empty()).await;
    assert_eq!(harness.emby.writes().len(), 6);
    let messages = harness.messages();
    assert_eq!(messages.len(), 1);
    assert!(
        messages[0]["text"]
            .as_str()
            .expect("正文")
            .ends_with("剧集组数: 2")
    );
    harness.finish().await;
}

/// 改配置后等着的不再执行；数据还在，可以手动执行，也可以重新整理。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_config_drops_what_is_waiting() {
    let harness = harness("drop", &json!({"config": config(&json!({"delay": 2}))})).await;
    harness.transfer(&media()).await;
    harness.configure(&config(&json!({"autorun": false}))).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(harness.emby.writes(), Vec::<String>::new());
    assert!(reply(&harness.start("g1").await).0);
    assert_eq!(harness.emby.writes().len(), 6);
    harness.finish().await;
}

/// 手动选过的剧集组以后接着用，不会被另一个对得上的盖掉；没有选过又分不清时不写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_chosen_group_is_kept() {
    let groups = json!([{"id": "g1", "name": "甲"}, {"id": "g2", "name": "乙"}]);
    let setup =
        json!({"groups": groups, "seasons": {"g1": season(11..=13), "g2": season(21..=23)}});
    let harness = harness("chosen", &setup).await;
    harness.transfer(&media()).await;
    assert_eq!(harness.emby.writes(), Vec::<String>::new());
    assert!(reply(&harness.start("g2").await).0);
    assert_eq!(harness.emby.item("e1")["Name"], "新标题21");
    harness.emby.clear_log();
    // 新入库的一集还是旧内容
    lock(&harness.emby.0).items["e3"] = held(3);
    harness.transfer(&media()).await;
    assert_eq!(harness.emby.writes(), ["e3"]);
    assert_eq!(harness.emby.item("e3")["Name"], "新标题23");
    // 选过的那个没有了，就当作没有选过；写过的条目已经锁定，要打开选项才改
    harness.transfer(&media()).await;
    harness
        .configure(&config(&json!({"ignorelock": true})))
        .await;
    *lock(&harness.groups.groups) = json!([{"id": "g1", "name": "甲"}]);
    harness.transfer(&media()).await;
    assert_eq!(harness.emby.item("e1")["Name"], "新标题11");
    harness.finish().await;
}

fn folder(number: i64, suffix: &str) -> String {
    format!("library/{TITLE}/Season 1/{TITLE} - S01E{number:02}{suffix}")
}

/// 写媒体目录的条件；反面都没有新文件，也不改 Emby 的图。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pictures_go_next_to_a_visible_video_only() {
    let base =
        json!({"local_image_mode": "local_only", "local_image_mapping": "/media=ROOT/library"});
    let video = folder(1, ".mkv");
    let cases: [(&str, Value, &str, Vec<String>, bool); 8] = [
        ("写入", json!({}), "", vec![video.clone()], true),
        (
            "大写后缀",
            json!({}),
            "/media/a.MKV",
            vec!["library/a.MKV".into()],
            true,
        ),
        (
            "不是视频",
            json!({}),
            "/media/a.txt",
            vec!["library/a.txt".into()],
            false,
        ),
        (
            "路径有上级目录",
            json!({}),
            "/media/x/../a.mkv",
            vec!["library/a.mkv".into(), "library/x/b.mkv".into()],
            false,
        ),
        (
            "别的存储",
            json!({"local_image_storage": "rclone"}),
            "",
            vec![video.clone()],
            false,
        ),
        (
            "覆盖同名图",
            json!({"local_image_overwrite": true}),
            "",
            vec![video.clone(), folder(1, ".jpg")],
            true,
        ),
        (
            "同名但格式不同",
            json!({"local_image_overwrite": true}),
            "",
            vec![video.clone(), folder(1, ".png")],
            false,
        ),
        ("没有目录", json!({}), "", vec![], false),
    ];
    for (name, extra, path, files, written) in cases {
        let mut settings = base.clone();
        merge(&mut settings, &extra);
        let mut items = library(1);
        if !path.is_empty() {
            items[1]["Path"] = json!(path);
        }
        let setup = json!({"config": config(&settings), "items": items, "seasons": {"g1": season([11])}, "files": files});
        let harness = harness("folder", &setup).await;
        let before = harness.files();
        harness.transfer(&media()).await;
        let after = harness.files();
        let new = after.values().any(|content| content == "a11.jpg");
        assert_eq!(new, written, "{name} {after:?}");
        assert_eq!(before != after, written, "{name}");
        assert_eq!(harness.leftovers(), 0, "{name}");
        assert_eq!(harness.emby.writes(), ["e1"], "{name}");
        harness.finish().await;
    }
}

/// 目录里的符号链接不能把图带到映射的目录外面。
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn links_do_not_lead_out_of_the_mapped_folder() {
    for (target, written) in [("elsewhere", false), ("library/real", true)] {
        let mut items = library(1);
        items[1]["Path"] = json!("/media/link/a.mkv");
        let settings =
            json!({"local_image_mode": "local_only", "local_image_mapping": "/media=ROOT/library"});
        let setup = json!({
            "config": config(&settings), "items": items, "seasons": {"g1": season([11])},
            "files": [format!("{target}/a.mkv"), "library/b.mkv"],
        });
        let harness = harness("link", &setup).await;
        let root = harness.root.0.clone();
        std::os::unix::fs::symlink(root.join(target), root.join("library/link")).expect("链接");
        harness.transfer(&media()).await;
        assert_eq!(
            root.join(target).join("a.jpg").exists(),
            written,
            "{target}"
        );
        harness.finish().await;
    }
}

/// 不完整的事件与参数不出错，也不写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_input_does_nothing() {
    let harness = harness(
        "input",
        &json!({"data": {"坏的": [1], "tmdb:5": "不是 JSON"}}),
    )
    .await;
    for mediainfo in [
        Value::Null,
        json!("x"),
        json!({}),
        json!({"type": "电视剧"}),
        json!({"type": "电视剧", "media_source": "themoviedb", "media_id": "abc"}),
        json!({"type": 5, "media_source": "themoviedb", "media_id": "101"}),
    ] {
        harness.transfer(&mediainfo).await;
    }
    for (api, query, missing) in [
        ("start_rt", json!({}), "media_source"),
        (
            "start_rt",
            json!({"media_source": "themoviedb"}),
            "media_id",
        ),
        (
            "start_rt",
            json!({"media_source": "themoviedb", "media_id": "101"}),
            "group_id",
        ),
        (
            "delete_media_database",
            json!({"media_source": "themoviedb"}),
            "media_id",
        ),
    ] {
        assert_eq!(harness.call(api, &query).await, ApiReply::Missing(missing));
    }
    assert_eq!(harness.emby.writes(), Vec::<String>::new());
    assert_eq!(lock(&harness.groups.calls).clone(), Vec::<String>::new());
    assert_eq!(
        harness.data().await,
        json!({"坏的": [1], "tmdb:5": "不是 JSON"})
    );
    harness.finish().await;
}
