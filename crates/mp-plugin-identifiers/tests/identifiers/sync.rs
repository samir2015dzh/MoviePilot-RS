//! 识别词同步两件的运行时行为（工单 #101）：下载失败、内容不可信、切换与分身、同时写入、重复事件、停用与日志。
//!
//! 手写内容的归属规则逐条测在 `src/block/tests.rs` 与 `src/ledger/tests.rs`，与原插件的对拍在 `contract.rs`。

use std::time::{Duration, Instant};

use crate::support::{File, LIMIT, REMOTE, USYNC, World};
use mp_log::{DEFAULT_FILE_FORMAT, LogBuilder, LogConfig};
use serde_json::{Value, json};
use tracing_subscriber::layer::SubscriberExt as _;

const MARK: &str = "#========以下识别词由 RemoteIdentifiers 插件添加========#";
const TV: &str = "http://words.example/TV.txt";
const ANIME: &str = "http://words.example/anime.txt";
const LIST: &str = "http://words.example/list.json";

fn remote(urls: &str) -> Value {
    json!({"enable": true, "onlyonce": false, "flitter": true, "cron": "30 4 * * *", "file_urls": urls})
}

fn enabled() -> Value {
    json!({"enabled": true, "onlyonce": false})
}

/// 任何一种下载失败或不像识别词的内容，都保持现有的识别词不变。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_download_changes_nothing() {
    let timeout = Duration::from_millis(500);
    let world = World::with("failures", timeout, Duration::from_millis(1)).await;
    let urls = format!("{TV}\n{LIST}");
    world.install(REMOTE, REMOTE, &remote(&urls)).await;
    world.set_words(&json!(["手写"])).await;
    world.web.put(TV, 200, "甲\n乙");
    world
        .web
        .put(LIST, 200, &json!({"动画": ANIME}).to_string());
    world.web.put(ANIME, 200, "丙");
    world.runtime.start().await;
    assert!(world.sync(REMOTE).await);
    let good = json!(["手写", MARK, "甲", "乙", "丙"]);
    assert_eq!(world.words().await, good);

    world.web.put(TV, 200, "已经改过的一行");
    let text = |body: &str| File::Text(200, body.to_owned());
    let many = |count: usize| (0..count).map(|i| (format!("{i}"), json!(ANIME))).collect();
    for (url, file) in [
        (ANIME, File::Stuck),
        (ANIME, File::Text(500, "出错".into())),
        (ANIME, File::Text(204, String::new())),
        (ANIME, text("")),
        (ANIME, text("<!DOCTYPE html><title>登录</title>")),
        (ANIME, text(r#"{"message": "API rate limit exceeded"}"#)),
        (ANIME, text(&"长".repeat(2_001))),
        (ANIME, text(&"行\n".repeat(10_001))),
        (ANIME, text(&"x\n".repeat(1_100_000))),
        (LIST, text("{}")),
        (LIST, text(r#"{"动画": "http://127.0.0.1:1/admin"}"#)),
        (LIST, text(&Value::Object(many(100)).to_string())),
    ] {
        let before = world.web.files.lock().unwrap().insert(url.into(), file);
        world.web.take();
        assert!(!world.sync(REMOTE).await);
        assert_eq!(world.words().await, good);
        let requests = world.web.take();
        let same = requests.iter().filter(|request| request["url"] == TV);
        assert_eq!(same.count(), 3, "共试三次");
        assert!(
            requests
                .iter()
                .all(|request| request["url"] != "http://127.0.0.1:1/admin")
        );
        world
            .web
            .files
            .lock()
            .unwrap()
            .insert(url.into(), before.unwrap());
    }
    // 恢复以后照常更新。
    assert!(world.sync(REMOTE).await);
    assert_eq!(
        world.words().await,
        json!(["手写", MARK, "已经改过的一行", "丙"])
    );
    world.finish().await;
}

/// 写坏的正则照写，编译后太大的正则跳过。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harmful_patterns_are_not_written() {
    let world = World::new("patterns").await;
    world.install(REMOTE, REMOTE, &remote(TV)).await;
    world
        .web
        .put(TV, 200, "甲\n[坏的(正则 => 乙\n\\w{5000} => 丙\n丁");
    world.runtime.start().await;
    assert!(world.sync(REMOTE).await);
    assert_eq!(
        world.words().await,
        json!([MARK, "甲", "[坏的(正则 => 乙", "丁"])
    );
    world.finish().await;
}

/// 刚从 Python 版切换过来：对不上的留下并提醒一次；之后按记录更新，留下的仍然留着。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn words_left_by_python_are_kept_and_reported_once() {
    let world = World::new("switch").await;
    world.install(REMOTE, REMOTE, &remote(TV)).await;
    world
        .set_words(&json!(["手写", MARK, "甲", "分不清的", "乙"]))
        .await;
    world.web.put(TV, 200, "甲\n乙\n丙");
    world.runtime.start().await;
    assert!(world.sync(REMOTE).await);
    let kept = json!(["手写", MARK, "甲", "分不清的", "乙", "丙"]);
    assert_eq!(world.words().await, kept);
    let written = json!(["甲", "乙", "丙"]);
    assert_eq!(world.data(REMOTE).await["SyncedIdentifiers"], written);
    let alerts = world.host.alerts.lock().unwrap().clone();
    assert_eq!(alerts.len(), 1);
    assert!(alerts[0].1.contains("有 1 行"), "{alerts:?}");

    world.web.put(TV, 200, "乙\n丁");
    assert!(world.sync(REMOTE).await);
    assert_eq!(
        world.words().await,
        json!(["手写", MARK, "分不清的", "乙", "丁"])
    );
    assert_eq!(world.host.alerts.lock().unwrap().len(), 1);
    world.finish().await;
}

/// 分身与本体各管各的一段，也不动订阅同步写进来的行。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn instances_and_plugins_do_not_touch_each_other() {
    let world = World::new("instances").await;
    let clone = "RemoteIdentifiersTwo";
    world.install(REMOTE, REMOTE, &remote(TV)).await;
    world.install(REMOTE, clone, &remote(ANIME)).await;
    world.install(USYNC, USYNC, &enabled()).await;
    world.set_words(&json!(["手写"])).await;
    world.web.put(TV, 200, "甲\n甲二");
    world.web.put(ANIME, 200, "乙");
    world.runtime.start().await;
    assert!(world.sync(REMOTE).await);
    assert!(world.sync(clone).await);
    world.subscribe(1, Some("订阅的\n甲")).await;
    assert!(world.event("SubscribeAdded", 1, None).await);
    let other = MARK.replace(REMOTE, clone);
    // “甲”已经由共享识别词写了，订阅不再写。
    assert_eq!(
        world.words().await,
        json!(["订阅的", "手写", MARK, "甲", "甲二", other, "乙"])
    );

    // 所有者把订阅写的一行挪到共享识别词后面，下次同步也不动它。
    world
        .set_words(&json!(["手写", MARK, "甲", "甲二", other, "乙", "订阅的"]))
        .await;
    world.web.put(TV, 200, "甲改");
    world.web.put(ANIME, 200, "乙改");
    assert!(world.sync(REMOTE).await);
    assert!(world.sync(clone).await);
    assert_eq!(
        world.words().await,
        json!(["手写", MARK, "甲改", other, "乙改", "订阅的"])
    );
    world.unsubscribe(1).await;
    assert!(world.event("SubscribeDeleted", 1, Some("订阅的\n甲")).await);
    assert_eq!(
        world.words().await,
        json!(["手写", MARK, "甲改", other, "乙改"])
    );
    world.finish().await;
}

/// 两件插件与别处的保存同时进行，谁也不盖掉谁。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_writes_are_not_lost() {
    const COUNT: i64 = 12;
    let world = World::new("concurrent").await;
    world.install(REMOTE, REMOTE, &remote(TV)).await;
    world.install(USYNC, USYNC, &enabled()).await;
    world.web.put(TV, 200, "共享一\n共享二");
    world.runtime.start().await;
    for id in 1..=COUNT {
        world.subscribe(id, Some(&format!("订阅{id}"))).await;
    }
    let events = async {
        let sent = (1..=COUNT).map(|id| {
            let bus = world.bus.clone();
            tokio::spawn(async move {
                let event = mp_runtime::event::EventType::SubscribeAdded;
                let data = json!({"subscribe_id": id});
                bus.send_event_strict(event, Some(data), None, None)
                    .await
                    .is_ok()
            })
        });
        for sent in sent.collect::<Vec<_>>() {
            assert!(sent.await.unwrap());
        }
    };
    let owner = async {
        for number in 0..COUNT {
            let done = world
                .state
                .edit_system_config("CustomIdentifiers", move |_, current| {
                    Box::pin(async move {
                        let mut words = current.as_array().cloned().unwrap_or_default();
                        words.push(json!(format!("手写{number}")));
                        Ok(Some(Value::Array(words)))
                    })
                });
            done.await.unwrap();
        }
    };
    let shared = async {
        for _ in 0..4 {
            assert!(world.sync(REMOTE).await);
        }
    };
    tokio::join!(events, owner, shared);
    let words = world.words().await;
    let words: Vec<&str> = words
        .as_array()
        .unwrap()
        .iter()
        .map(|word| word.as_str().unwrap())
        .collect();
    let mut wanted = vec![MARK.to_owned(), "共享一".into(), "共享二".into()];
    wanted.extend((1..=COUNT).map(|id| format!("订阅{id}")));
    wanted.extend((0..COUNT).map(|number| format!("手写{number}")));
    for line in &wanted {
        assert_eq!(
            words.iter().filter(|word| *word == line).count(),
            1,
            "{line}：{words:?}"
        );
    }
    assert_eq!(words.len(), wanted.len());
    world.finish().await;
}

/// 重复与迟到的事件：结果只取决于订阅现在的样子。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_and_late_events_are_harmless() {
    let world = World::new("replay").await;
    world.install(USYNC, USYNC, &enabled()).await;
    world.set_words(&json!(["手写"])).await;
    world.runtime.start().await;
    world.subscribe(1, Some("新的")).await;
    for name in ["SubscribeModified", "SubscribeAdded", "SubscribeModified"] {
        // 事件里带的是旧的识别词。
        assert!(world.event(name, 1, Some("旧的")).await);
        assert_eq!(world.words().await, json!(["新的", "手写"]));
    }
    world.unsubscribe(1).await;
    // 删除与迟到的新增、修改，次序不定，也都会重复。
    for name in [
        "SubscribeModified",
        "SubscribeDeleted",
        "SubscribeAdded",
        "SubscribeDeleted",
        "SubscribeComplete",
    ] {
        assert!(world.event(name, 1, Some("新的")).await);
        assert_eq!(world.words().await, json!(["手写"]), "{name}");
    }
    // 没有编号的事件不处理。
    assert!(world.event("SubscribeAdded", 0, None).await);
    world.finish().await;
}

/// 原来的值不是列表：不覆盖，插件数据也不写，事件报错以便重试。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_value_is_never_overwritten() {
    let world = World::new("shape").await;
    world.install(REMOTE, REMOTE, &remote(TV)).await;
    world.install(USYNC, USYNC, &enabled()).await;
    world.web.put(TV, 200, "甲");
    world.runtime.start().await;
    world.subscribe(1, Some("乙")).await;
    for value in [json!("一整段文字"), json!({"旧": "格式"}), json!(3)] {
        world.set_words(&value).await;
        assert!(!world.sync(REMOTE).await);
        assert!(!world.event("SubscribeAdded", 1, None).await);
        assert_eq!(world.words().await, value);
    }
    assert!(world.data(REMOTE).await.is_empty());
    assert!(world.data(USYNC).await.is_empty());
    // 列表里不是文字的项原样留着。
    world.set_words(&json!([null, 3, "手写"])).await;
    assert!(world.sync(REMOTE).await);
    assert!(world.event("SubscribeAdded", 1, None).await);
    assert_eq!(
        world.words().await,
        json!(["乙", null, 3, "手写", MARK, "甲"])
    );
    world.finish().await;
}

/// 写错的旧配置照样能加载；写错的地址不会被当成“没有地址”而撤下识别词。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broken_settings_still_load() {
    let world = World::new("settings").await;
    let words = json!(["手写", MARK, "甲"]);
    world.set_words(&words).await;
    for (config, job) in [
        (
            json!({"enable": 1, "cron": "每天", "file_urls": TV, "旧的": {}}),
            false,
        ),
        (json!({"enable": "是", "cron": 5, "file_urls": TV}), false),
        (json!({"enable": true, "file_urls": [TV]}), true),
        (json!({"enable": null, "file_urls": TV}), false),
    ] {
        world.install(REMOTE, REMOTE, &config).await;
        world.runtime.reload(REMOTE).await.unwrap();
        world.runtime.form(REMOTE).await.unwrap();
        let jobs = world.scheduler.list();
        assert_eq!(!jobs.is_empty(), job, "{config}");
        if job {
            assert!(!world.sync(REMOTE).await);
        }
        assert_eq!(world.words().await, words);
    }
    world.finish().await;
}

/// 停用时，正在下载或等待重试的同步立即停下，什么都不写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabling_stops_a_running_sync() {
    let world = World::with("stop", LIMIT, LIMIT).await;
    world.install(REMOTE, REMOTE, &remote(TV)).await;
    world.set_words(&json!(["手写"])).await;
    world.runtime.start().await;
    for file in [File::Stuck, File::Text(500, String::new())] {
        world.web.files.lock().unwrap().insert(TV.into(), file);
        world.web.take();
        let job = format!("{REMOTE}_{REMOTE}");
        assert!(world.scheduler.start(&job, None).await);
        while world.web.requests.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let begun = Instant::now();
        assert!(world.runtime.set_enabled(REMOTE, false).await.unwrap());
        // 下载与重试的等待都是一分钟，停用不等它们。
        assert!(begun.elapsed() < LIMIT * 3 / 4);
        assert_eq!(world.words().await, json!(["手写"]));
        assert!(world.runtime.set_enabled(REMOTE, true).await.unwrap());
    }
    world.finish().await;
}

/// 日志与提醒里没有地址带的参数、账号与令牌。
#[tokio::test]
async fn logs_do_not_leak_addresses() {
    let root = std::env::temp_dir().join(format!("mp-identifiers-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (layer, log) = LogBuilder::new().no_console().build();
    // 只有一个订阅者时，别的测试线程先走到的日志语句会被记成永不输出，再留一个空的避开。
    let _spare = tracing::Dispatch::new(tracing_subscriber::registry::Registry::default());
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::registry::Registry::default().with(layer),
    );
    log.configure(&LogConfig {
        debug: true,
        log_level: "DEBUG".into(),
        max_file_size_bytes: 1 << 20,
        backup_count: 1,
        console_format: DEFAULT_FILE_FORMAT.into(),
        file_format: DEFAULT_FILE_FORMAT.into(),
        queue_size: 1000,
        log_path: root.clone(),
    });
    let world = World::new("logs").await;
    let good = "http://words.example/w.txt?key=url-secret-000000";
    let bad = "http://user:url-secret-000000@words.example/x.txt?key=url-secret-000000";
    world.web.put(good, 200, "甲");
    world.install(REMOTE, REMOTE, &remote(good)).await;
    world.runtime.start().await;
    assert!(world.sync(REMOTE).await);
    assert_eq!(world.words().await, json!([MARK, "甲"]));
    let config = remote(bad).as_object().unwrap().clone();
    world.runtime.update_config(REMOTE, config).await.unwrap();
    assert!(!world.sync(REMOTE).await);
    assert!(log.flush(LIMIT));
    let mut text = String::new();
    let mut folders = vec![root.clone()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                text += &std::fs::read_to_string(path).unwrap();
            }
        }
    }
    assert!(text.contains("words.example/w.txt 有 1 行"), "{text}");
    assert!(text.contains("words.example/x.txt 下载失败"), "{text}");
    assert!(!text.contains("url-secret"), "{text}");
    world.finish().await;
    log.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}
