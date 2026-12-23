//! 每一处会移除标签、删除标签定义、设置分类的地方，逐个条件验证：用户的、系统的和其他插件的内容都不能丢。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

mod support;

use serde_json::{Value, json};
use support::webui::Qb;
use support::{Harness, Setup, TestSites};

const NAME: &str = "下载器一";

fn hash(index: u64) -> String {
    format!("{index:040x}")
}

fn torrent(index: u64, tags: &str, category: &str) -> Value {
    json!({
        "hash": hash(index), "name": format!("Resource.{index}"), "size": 1000 + index, "added_on": index,
        "tags": tags, "category": category, "auto_tmm": false, "trackers": [],
    })
}

fn record(index: u64, title: &str, kind: &str) -> Value {
    json!({
        "title": title, "type": kind, "torrent_site": "甲站", "media_source": "themoviedb", "media_id": index.to_string(),
        "download_hash": hash(index),
    })
}

fn config(extra: Value) -> Value {
    let mut config = json!({
        "enabled": true, "enabled_tag": true, "enabled_media_tag": true, "downloaders": [NAME], "tracker_mappings_str": "",
    });
    let (Value::Object(all), Value::Object(extra)) = (&mut config, extra) else {
        unreachable!()
    };
    all.extend(extra);
    config
}

fn sites() -> TestSites {
    TestSites {
        sites: vec![
            ("alpha.example".to_owned(), "甲站".to_owned()),
            ("beta.example".to_owned(), "乙站".to_owned()),
        ],
        ..TestSites::default()
    }
}

async fn harness(label: &str, qb: Qb, config: Value, history: Vec<Value>) -> Harness {
    let setup = Setup {
        clients: vec![(NAME.to_owned(), qb, true)],
        sites: sites(),
        media: json!({"recognize": {}, "genres": {}}),
        history,
        config,
        data: json!({}),
    };
    Harness::new(label, setup).await
}

fn paths(requests: &[Value]) -> Vec<&str> {
    let paths = requests.iter().filter_map(|item| item["path"].as_str());
    paths.collect()
}

fn owned(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

const BACKFILL: &str = "DownloadSiteTag";
const CLEAN: &str = "DeleteUnusedTags";

// ---------------------------------------------------------------------------
// 从任务移除标签（removeTags）
// ---------------------------------------------------------------------------

/// 只换掉与站点名、剧名完全相同的旧形式，相近的、系统的和用户的都留着。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_keeps_every_other_tag() {
    let tags =
        "甲站, 电影一, 刷流-甲站, 甲站2, 站点/甲站, 看过的电影一, 手工, MOVIEPILOT, 已整理, H&R";
    let qb = Qb {
        torrents: vec![torrent(1, tags, "")],
        ..Qb::default()
    };
    let prefixes = json!({"site_prefix": "站点-", "media_prefix": "剧名-"});
    let h = harness(
        "replace",
        qb,
        config(prefixes),
        vec![record(1, "电影一", "电影")],
    )
    .await;
    h.run(BACKFILL).await;
    let left = h.client(NAME).qb().torrent(&hash(1))["tags"].clone();
    let mut left: Vec<&str> = left.as_str().expect("标签").split(", ").collect();
    left.sort_unstable();
    let mut wanted = vec![
        "站点-甲站",
        "剧名-电影一",
        "刷流-甲站",
        "甲站2",
        "站点/甲站",
        "看过的电影一",
        "手工",
        "MOVIEPILOT",
        "已整理",
        "H&R",
    ];
    wanted.sort_unstable();
    assert_eq!(left, wanted);
    h.finish().await;
}

/// 新标签没加上时，旧标签不能动。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_tag_stays_when_the_new_one_fails() {
    let qb = Qb {
        torrents: vec![torrent(1, "甲站, 手工", "")],
        fail: vec![("torrents/addTags".to_owned(), 1, 409)],
        ..Qb::default()
    };
    let settings = config(json!({"enabled_media_tag": false, "site_prefix": "站点-"}));
    let h = harness("addfails", qb, settings, vec![record(1, "电影一", "电影")]).await;
    h.run(BACKFILL).await;
    assert_eq!(paths(&h.requests()), ["torrents/info", "torrents/addTags"]);
    assert_eq!(h.client(NAME).qb().torrent(&hash(1))["tags"], "甲站, 手工");
    // 下一轮补上。
    h.run(BACKFILL).await;
    assert_eq!(
        h.client(NAME).qb().torrent(&hash(1))["tags"],
        "手工, 站点-甲站"
    );
    h.finish().await;
}

/// 系统标签恰好与站点名或剧名相同时也不移除。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_tags_are_never_removed() {
    let qb = Qb {
        torrents: vec![torrent(1, "系统, 已整理", "")],
        ..Qb::default()
    };
    let mut history = record(1, "已整理", "电影");
    history["torrent_site"] = json!("系统");
    let prefixes = json!({"site_prefix": "站点-", "media_prefix": "剧名-"});
    let h = harness("system", qb, config(prefixes), vec![history]).await;
    h.run(BACKFILL).await;
    assert_eq!(paths(&h.requests()), ["torrents/info", "torrents/addTags"]);
    assert_eq!(
        h.client(NAME).qb().torrent(&hash(1))["tags"],
        "剧名-已整理, 已整理, 站点-系统, 系统"
    );
    h.finish().await;
}

/// 开关关着的那一种标签不动；没有配置前缀时不移除任何标签。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_removed_without_switch_or_prefix() {
    let cases = [
        json!({"enabled_tag": false, "enabled_media_tag": false, "site_prefix": "站点-", "media_prefix": "剧名-"}),
        json!({}),
    ];
    for (index, extra) in cases.into_iter().enumerate() {
        let qb = Qb {
            torrents: vec![torrent(1, "甲站, 电影一, 手工", "")],
            ..Qb::default()
        };
        let h = harness(
            &format!("off{index}"),
            qb,
            config(extra),
            vec![record(1, "电影一", "电影")],
        )
        .await;
        h.run(BACKFILL).await;
        assert_eq!(paths(&h.requests()), ["torrents/info"]);
        assert_eq!(
            h.client(NAME).qb().torrent(&hash(1))["tags"],
            "甲站, 电影一, 手工"
        );
        h.finish().await;
    }
}

/// 站点名与剧名相同时，要写的标签不会又被当成旧形式移除。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wanted_tag_is_not_treated_as_old() {
    let qb = Qb {
        torrents: vec![torrent(1, "甲站", "")],
        ..Qb::default()
    };
    // 剧名不带前缀，恰好也叫“甲站”。
    let h = harness(
        "same",
        qb,
        config(json!({"site_prefix": "站点-"})),
        vec![record(1, "甲站", "电影")],
    )
    .await;
    h.run(BACKFILL).await;
    h.run(BACKFILL).await;
    assert_eq!(
        h.client(NAME).qb().torrent(&hash(1))["tags"],
        "甲站, 站点-甲站"
    );
    assert_eq!(
        paths(&h.requests()),
        ["torrents/info", "torrents/addTags", "torrents/info"]
    );
    h.finish().await;
}

/// 添加事件只加标签，从不移除。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_only_adds_tags() {
    let qb = Qb {
        torrents: vec![torrent(1, "甲站, 电影一, 手工", "")],
        ..Qb::default()
    };
    let prefixes = json!({"site_prefix": "站点-", "media_prefix": "剧名-"});
    let h = harness("eventadd", qb, config(prefixes), Vec::new()).await;
    h.added(event(1, "电影")).await;
    assert_eq!(paths(&h.requests()), ["torrents/info", "torrents/addTags"]);
    assert_eq!(
        h.client(NAME).qb().torrent(&hash(1))["tags"],
        "剧名-电影一, 手工, 甲站, 电影一, 站点-甲站"
    );
    h.finish().await;
}

fn event(index: u64, kind: &str) -> Value {
    json!({
        "hash": hash(index), "downloader": NAME,
        "context": {"torrent_info": {"site_name": "甲站"}, "media_info": {"title": "电影一", "type": kind, "genre_ids": []}},
    })
}

// ---------------------------------------------------------------------------
// 删除标签定义（deleteTags）
// ---------------------------------------------------------------------------

/// 只删本插件写法的：前缀加已知站点名，或前缀加已知剧名（下载历史与识别缓存）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_only_deletes_own_tags() {
    let mine = [
        "站点-甲站",
        "站点-乙站",
        "剧名-电影一",
        "剧名-识别过的",
        "剧名-别名",
    ];
    let others = [
        "甲站",
        "电影一",
        "站点-",
        "站点-没有的站",
        "剧名-没有的剧",
        "刷流",
        "刷流-甲站",
        "手工",
        "MOVIEPILOT",
        "已整理",
        "系统",
        "H&R",
        "站点/甲站",
    ];
    let tags = mine.iter().chain(&others).map(|tag| (*tag).to_owned());
    let qb = Qb {
        torrents: vec![torrent(1, "站点-甲站, 用着的", "")],
        tags: tags.collect(),
        ..Qb::default()
    };
    let settings =
        config(json!({"enabled_del_tags": true, "site_prefix": "站点-", "media_prefix": "剧名-"}));
    let setup = Setup {
        clients: vec![(NAME.to_owned(), qb, true)],
        sites: sites(),
        media: json!({}),
        history: vec![record(9, "电影一", "电影")],
        config: settings,
        data: json!({"MediaTitleCacheV2": {"键": {"title": "识别过的", "names": ["别名"]}, "未知": {}}}),
    };
    let h = Harness::new("cleanown", setup).await;
    h.run(BACKFILL).await;
    let requests = h.requests();
    let deleted: Vec<&Value> = requests
        .iter()
        .filter(|item| item["path"] == "torrents/deleteTags")
        .collect();
    assert_eq!(deleted.len(), 1);
    let mut gone: Vec<&str> = deleted[0]["form"]["tags"]
        .as_str()
        .expect("标签")
        .split(',')
        .collect();
    gone.sort_unstable();
    assert_eq!(
        gone,
        ["剧名-别名", "剧名-电影一", "剧名-识别过的", "站点-乙站"]
    );
    for tag in others {
        assert!(h.client(NAME).qb().tags.contains(tag), "{tag} 被删了");
    }
    h.finish().await;
}

/// 没有前缀时，别名标签可能是用户自己打的，不当作本插件的；开关关着的那一种也不删。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_respects_switches_and_aliases() {
    let qb = Qb {
        torrents: vec![torrent(1, "", "")],
        tags: ["甲站", "识别过的", "别名"].map(str::to_owned).into(),
        ..Qb::default()
    };
    let setup = Setup {
        clients: vec![(NAME.to_owned(), qb, true)],
        sites: sites(),
        config: config(json!({"enabled_del_tags": true, "enabled_tag": false})),
        data: json!({"MediaTitleCacheV2": {"键": {"title": "识别过的", "names": ["别名"]}}}),
        ..Setup::default()
    };
    let h = Harness::new("cleanoff", setup).await;
    h.run(BACKFILL).await;
    assert_eq!(
        h.client(NAME).qb().tags,
        ["别名", "甲站"].map(str::to_owned).into()
    );
    h.finish().await;
}

/// 拿不准时一个都不删：查询失败、没有任务、任务缺标签信息、读不到站点。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_gives_up_when_unsure() {
    let plain = || Qb {
        torrents: vec![torrent(1, "甲站", ""), torrent(2, "", "")],
        tags: owned(&["甲站", "乙站"]).into_iter().collect(),
        ..Qb::default()
    };
    // 第二次任务列表（清理时的那一次）失败：前一次正常。
    let mut broken = plain();
    broken.before.push((
        "torrents/tags".to_owned(),
        Box::new(|qb| qb.fail.push(("torrents/info".to_owned(), 2, 500))),
    ));
    let mut emptied = plain();
    emptied.before.push((
        "torrents/tags".to_owned(),
        Box::new(|qb| qb.torrents.clear()),
    ));
    let mut unclear = plain();
    unclear.before.push((
        "torrents/tags".to_owned(),
        Box::new(|qb| {
            qb.torrent(&hash(2))
                .as_object_mut()
                .expect("任务")
                .shift_remove("tags");
        }),
    ));
    let mut refused = plain();
    refused.fail.push(("torrents/tags".to_owned(), 2, 500));
    let cases = [
        ("broken", broken, false),
        ("emptied", emptied, false),
        ("unclear", unclear, false),
        ("refused", refused, false),
        ("nosites", plain(), true),
    ];
    for (label, qb, no_sites) in cases {
        let mut setup = Setup {
            clients: vec![(NAME.to_owned(), qb, true)],
            sites: sites(),
            config: config(json!({"enabled_del_tags": true, "enabled_media_tag": false})),
            history: vec![record(1, "电影一", "电影")],
            ..Setup::default()
        };
        setup.sites.broken = no_sites;
        let h = Harness::new(label, setup).await;
        h.run(BACKFILL).await;
        let requests = h.requests();
        assert!(paths(&requests).contains(&"torrents/tags"), "{label}");
        assert!(
            !paths(&requests).contains(&"torrents/deleteTags"),
            "{label}"
        );
        assert!(h.client(NAME).qb().tags.contains("乙站"), "{label}");
        h.finish().await;
    }
}

/// 没有打开开关时，补全与定时服务都不删标签定义。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_is_opt_in() {
    let qb = Qb {
        torrents: vec![torrent(1, "", "")],
        tags: owned(&["乙站"]).into_iter().collect(),
        ..Qb::default()
    };
    let h = harness("optin", qb, config(json!({})), Vec::new()).await;
    h.run(BACKFILL).await;
    h.run(CLEAN).await; // 没有登记，不会执行。
    assert_eq!(paths(&h.requests()), ["torrents/info", "torrents/trackers"]);
    h.finish().await;
}

// ---------------------------------------------------------------------------
// 设置分类（setCategory）
// ---------------------------------------------------------------------------

/// 已有分类的任务不改，不论是否开着自动种子管理；事件与补全都一样。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_category_is_kept() {
    let mut managed = torrent(2, "", "主程序分类");
    managed["auto_tmm"] = json!(true);
    let qb = Qb {
        torrents: vec![torrent(1, "", "手工分类"), managed],
        categories: owned(&["手工分类", "主程序分类", "电影"]),
        ..Qb::default()
    };
    let history = vec![record(1, "电影一", "电影"), record(2, "电影二", "电影")];
    let h = harness(
        "keepcat",
        qb,
        config(json!({"enabled_category": true})),
        history,
    )
    .await;
    h.added(event(1, "电影")).await;
    h.added(event(2, "电影")).await;
    h.run(BACKFILL).await;
    assert!(!paths(&h.requests()).contains(&"torrents/setCategory"));
    assert_eq!(
        h.client(NAME).qb().torrent(&hash(1))["category"],
        "手工分类"
    );
    assert_eq!(
        h.client(NAME).qb().torrent(&hash(2))["category"],
        "主程序分类"
    );
    h.finish().await;
}

/// 扫描开始之后用户才设的分类也不覆盖；任务期间被删除时不再设置。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn category_is_checked_again_before_writing() {
    let mut qb = Qb {
        torrents: vec![torrent(1, "", ""), torrent(2, "", "")],
        categories: owned(&["电影", "手工分类"]),
        ..Qb::default()
    };
    qb.before.push((
        "torrents/addTags".to_owned(),
        Box::new(|qb| {
            qb.torrent(&hash(1))["category"] = json!("手工分类");
            qb.remove(&hash(2));
        }),
    ));
    let history = vec![record(1, "电影一", "电影"), record(2, "电影二", "电影")];
    let h = harness(
        "recheck",
        qb,
        config(json!({"enabled_category": true})),
        history,
    )
    .await;
    h.run(BACKFILL).await;
    let requests = h.requests();
    assert_eq!(
        paths(&requests),
        [
            "torrents/info",
            "torrents/addTags",
            "torrents/info",
            "torrents/addTags",
            "torrents/info"
        ]
    );
    assert_eq!(
        h.client(NAME).qb().torrent(&hash(1))["category"],
        "手工分类"
    );
    h.finish().await;
}

/// 重新查询失败时不设置。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn category_is_skipped_when_the_check_fails() {
    let mut qb = Qb {
        torrents: vec![torrent(1, "", "")],
        categories: owned(&["电影"]),
        ..Qb::default()
    };
    qb.before.push((
        "torrents/addTags".to_owned(),
        Box::new(|qb| qb.fail.push(("torrents/info".to_owned(), 2, 500))),
    ));
    let h = harness(
        "checkfail",
        qb,
        config(json!({"enabled_category": true})),
        vec![record(1, "电影一", "电影")],
    )
    .await;
    h.run(BACKFILL).await;
    assert!(!paths(&h.requests()).contains(&"torrents/setCategory"));
    assert_eq!(h.client(NAME).qb().torrent(&hash(1))["category"], "");
    h.finish().await;
}

/// 查不到 TMDB 类型时不归到电视，恢复后再设置。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn category_waits_for_tmdb() {
    let qb = Qb {
        torrents: vec![torrent(1, "", "")],
        categories: owned(&["电视", "动漫"]),
        ..Qb::default()
    };
    let h = harness(
        "tmdb",
        qb,
        config(json!({"enabled_category": true})),
        vec![record(1, "动漫一", "电视剧")],
    )
    .await;
    *h.media.answers.lock().expect("锁") = json!({"genres": {"1": "error"}});
    h.run(BACKFILL).await;
    assert_eq!(h.client(NAME).qb().torrent(&hash(1))["category"], "");
    assert_eq!(
        h.client(NAME).qb().torrent(&hash(1))["tags"],
        "动漫一, 甲站"
    );
    *h.media.answers.lock().expect("锁") = json!({"genres": {"1": [16]}});
    h.run(BACKFILL).await;
    assert_eq!(h.client(NAME).qb().torrent(&hash(1))["category"], "动漫");
    h.finish().await;
}

/// 开关关着时不设分类，事件与补全都一样。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn category_is_opt_in() {
    let qb = Qb {
        torrents: vec![torrent(1, "", "")],
        categories: owned(&["电影"]),
        ..Qb::default()
    };
    let h = harness(
        "catoff",
        qb,
        config(json!({})),
        vec![record(1, "电影一", "电影")],
    )
    .await;
    h.added(event(1, "电影")).await;
    h.run(BACKFILL).await;
    assert!(!paths(&h.requests()).contains(&"torrents/setCategory"));
    h.finish().await;
}

/// 设置分类失败又新建不了时，这个任务保持原样，已有的分类定义不动，其余任务照常。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn category_failure_leaves_the_task_alone() {
    let qb = Qb {
        torrents: vec![torrent(1, "", ""), torrent(2, "", "")],
        categories: owned(&["电影"]),
        fail: vec![("torrents/setCategory".to_owned(), 1, 409)],
        ..Qb::default()
    };
    let history = vec![record(1, "电影一", "电影"), record(2, "电影二", "电影")];
    let settings =
        config(json!({"enabled_category": true, "enabled_tag": false, "enabled_media_tag": false}));
    let h = harness("catfail", qb, settings, history).await;
    h.run(BACKFILL).await;
    let requests = h.requests();
    let created = requests
        .iter()
        .filter(|item| item["path"] == "torrents/createCategory")
        .count();
    assert_eq!(created, 1);
    assert_eq!(h.client(NAME).qb().torrent(&hash(1))["category"], "");
    assert_eq!(h.client(NAME).qb().torrent(&hash(2))["category"], "电影");
    assert_eq!(h.client(NAME).qb().categories, ["电影"]);
    h.finish().await;
}

/// 没有选择的下载器一个请求都不发，标签相同也不受影响。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_downloaders_are_untouched() {
    let qb = || Qb {
        torrents: vec![torrent(1, "", "")],
        tags: owned(&["乙站"]).into_iter().collect(),
        ..Qb::default()
    };
    let setup = Setup {
        clients: vec![
            (NAME.to_owned(), qb(), true),
            ("下载器二".to_owned(), qb(), true),
        ],
        sites: sites(),
        config: config(json!({"enabled_del_tags": true, "enabled_media_tag": false})),
        ..Setup::default()
    };
    let h = Harness::new("untouched", setup).await;
    h.run(BACKFILL).await;
    h.run(CLEAN).await;
    let requests = h.requests();
    assert!(requests.iter().all(|item| item["client"] == NAME));
    assert!(!h.client(NAME).qb().tags.contains("乙站"));
    assert!(h.client("下载器二").qb().tags.contains("乙站"));
    h.finish().await;
}

/// 没有分类、开着自动种子管理的任务与原插件一样设置分类；只设一次，不动自动管理开关与保存位置。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncategorised_managed_tasks_get_a_category_once() {
    let managed = |index| {
        let mut task = torrent(index, "", "");
        task["auto_tmm"] = json!(true);
        task
    };
    let qb = Qb {
        torrents: vec![managed(1), managed(2)],
        categories: owned(&["电影"]),
        ..Qb::default()
    };
    let settings =
        config(json!({"enabled_category": true, "enabled_tag": false, "enabled_media_tag": false}));
    let h = harness("managed", qb, settings, vec![record(2, "电影二", "电影")]).await;
    for _ in 0..2 {
        h.added(event(1, "电影")).await;
        h.run(BACKFILL).await;
    }
    let requests = h.requests();
    let writes = requests
        .iter()
        .filter(|item| item["path"] != "torrents/info" && item["path"] != "torrents/trackers");
    let writes: Vec<_> = writes
        .map(|item| (&item["path"], &item["form"]["hashes"]))
        .collect();
    let set = json!("torrents/setCategory");
    assert_eq!(writes, [(&set, &json!(hash(1))), (&set, &json!(hash(2)))]);
    h.finish().await;
}
