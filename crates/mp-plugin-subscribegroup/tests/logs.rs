//! 日志里没有凭据，保留用户内容与跳过的原因写得出来。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`。日志收集装在整个进程上，所以单独一个程序、只有一个用例。

mod support;

use std::fmt::{Debug, Write as _};
use std::sync::{Arc, Mutex};

use mp_runtime::event::EventType;
use serde_json::json;
use support::{Harness, Setup};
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
        event.record(&mut Text(&mut self.0.lock().expect("锁")));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_explain_without_secrets() {
    let captured = Captured::default();
    let subscriber = tracing_subscriber::registry().with(captured.clone());
    tracing::subscriber::set_global_default(subscriber).expect("只装一次");
    let scenario = json!({
        "config": {
            "enabled": true, "category": true, "update_details": ["制作组", "特效"],
            "update_confs": "category:日番#include:规则#sites:没有的站#filter_groups:没有的组#effect:(",
        },
        "subscribes": [{
            "id": 1, "name": "合成剧", "type": "电视剧", "season": 1, "media_source": "themoviedb", "media_id": "101",
            "state": "R", "include": "我的",
        }],
        "downloads": [{
            "path": "/downloads", "type": "电视剧", "title": "合成剧", "media_source": "themoviedb", "media_id": "101",
            "download_hash": "a1", "date": "2026-01-01 00:00:00",
        }],
    });
    let harness = Harness::new(Setup {
        label: "sglog",
        sites: &json!([]),
        groups: &json!([]),
        scenario: &scenario,
    })
    .await;
    let media = json!({"category": "日番", "secret": "contract-secret"});
    let event = json!({"subscribe_id": 1, "mediainfo": media});
    harness
        .send(EventType::SubscribeAdded, &event)
        .await
        .expect("事件");
    let torrent = json!({
        "title": "Show.S01E01-Other", "site": 1, "site_cookie": "contract-cookie",
        "enclosure": "https://pt.example/download?passkey=contract-passkey",
    });
    let mut event = json!({"hash": "a1", "context": {"torrent_info": torrent, "meta_info": {"resource_effect": "3D"}}});
    harness
        .send(EventType::DownloadAdded, &event)
        .await
        .expect("事件");
    // 缺内容的事件也不打印原文。
    event["hash"] = json!("");
    harness
        .send(EventType::DownloadAdded, &event)
        .await
        .expect("事件");
    harness.finish().await;

    let logs = captured.0.lock().expect("锁").clone();
    for wanted in [
        "第 1 行“effect:(”不是有效的正则",
        "没有叫“没有的站”的启用站点",
        "没有叫“没有的组”的优先级规则组",
        "include 是自己填写的，保留",
        "特效 3D 匹配不到种子标题",
        "下载事件数据不完整",
    ] {
        assert!(logs.contains(wanted), "缺少 {wanted}\n{logs}");
    }
    assert!(!logs.contains("contract-"), "{logs}");
}
