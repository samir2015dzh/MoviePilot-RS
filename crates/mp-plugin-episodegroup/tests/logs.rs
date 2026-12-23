//! 日志写得出没有写入的原因；日志、通知、系统消息与数据里都没有 Emby 密钥。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`。日志收集装在整个进程上，所以单独一个程序、只有一个用例。

mod support;

use std::fmt::{Debug, Write as _};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use support::{Harness, KEY, Options, lock};
use tracing_subscriber::layer::{Context, SubscriberExt as _};

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<String>>);

struct Text<'a>(&'a mut String);

impl tracing::field::Visit for Text<'_> {
    fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn Debug) {
        let _ = writeln!(self.0, "{value:?}");
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        // 连接 Emby 时的调试日志是已有代码写的，不归这里。
        let ours = event.metadata().target().starts_with("mp_plugin");
        if ours || *event.metadata().level() <= tracing::Level::INFO {
            event.record(&mut Text(&mut lock(&self.0)));
        }
    }
}

fn held(number: i64, extra: &Value) -> Value {
    let mut item = json!({
        "Id": format!("e{number}"), "Type": "Episode", "SeriesId": "s1", "Name": "旧标题", "Overview": "旧简介", "ParentIndexNumber": 1,
        "IndexNumber": number, "LockedFields": [], "ImageTags": {"Primary": "scraped"}, "Path": format!("/m/合成剧 S01E0{number}.mkv"),
    });
    let extra = extra.as_object().expect("对象").clone();
    item.as_object_mut().expect("对象").extend(extra);
    item
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_explain_without_secrets() {
    let captured = Captured::default();
    let subscriber = tracing_subscriber::registry().with(captured.clone());
    tracing::subscriber::set_global_default(subscriber).expect("只装一次");
    let episode = |id: i64, order: i64| json!({"id": id, "order": order, "name": "新", "overview": "新", "still_path": format!("/a{id}.jpg")});
    let scenario = json!({
        "config": {"enabled": true, "autorun": true, "notify": true, "delay": 0, "local_image_mode": "auto"},
        "items": [
            {"Id": "s1", "Type": "Series", "Name": "合成剧", "ProductionYear": 2024, "ProviderIds": {"Tmdb": "101"}},
            held(1, &json!({})), held(2, &json!({"LockData": true})), held(3, &json!({})),
            held(4, &json!({"Path": "/m/别的.mkv", "ParentIndexNumber": 2})),
        ],
        "faults": {"POST /emby/Items/e3": 500},
        "groups": [{"id": "g1", "name": "甲"}, {"id": "g2", "name": "乙"}],
        "seasons": {
            "g1": [{"order": 1, "episodes": [episode(1, 0), episode(2, 1), episode(3, 2)]}, {"order": 2, "episodes": [episode(4, 0), episode(5, 1)]}],
            "g2": [{"order": 1, "episodes": [episode(9, 0)]}],
        },
    });
    let options = Options {
        label: "logs",
        ..Options::default()
    };
    let harness = Harness::new(&scenario, options).await;
    let media = |id: &str| json!({"type": "电视剧", "title": "合成剧", "year": "2024", "media_source": "themoviedb", "media_id": id});
    harness.transfer(&media("101")).await;
    harness
        .transfer(&json!({"type": "电影", "title": "合成电影"}))
        .await;
    lock(&harness.emby.0)
        .faults
        .insert("GET /emby/Items".into(), json!(500));
    harness.transfer(&media("101")).await;
    // 延迟很久，改配置时丢掉
    harness
        .configure(&json!({"enabled": true, "autorun": true, "delay": 3600}))
        .await;
    harness.transfer(&media("101")).await;
    harness.configure(&json!({"enabled": false})).await;
    let outputs = format!(
        "{:?}{:?}{}",
        harness.messages(),
        harness.alerts(),
        harness.data().await
    );
    harness.finish().await;

    let logs = lock(&captured.0).clone();
    for wanted in [
        "库里有 1 集，剧集组里有 2 集",
        "已修改剧集 - itemid: e1,  第 1 季,  第 1 集",
        "看不见媒体文件，请检查路径映射",
        "已锁定媒体项 - itemid: e2",
        "更新Emby媒体项详情失败",
        "合成电影 非TV类型, 无需处理",
        "搜索剧集失败",
        "写入 1，没有变化 0，锁定 1，失败 1",
        "还有 1 部剧等着刮削",
    ] {
        assert!(logs.contains(wanted), "缺少 {wanted}\n{logs}");
    }
    assert!(!logs.contains(KEY) && !logs.contains("api_key"), "{logs}");
    assert!(!outputs.contains(KEY), "{outputs}");
}
