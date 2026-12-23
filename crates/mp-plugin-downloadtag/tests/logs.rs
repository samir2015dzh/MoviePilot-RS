//! 日志与插件数据里没有凭据。
//!
//! 单独成一个测试程序：日志点是否启用由整个进程共用，同进程里没有收集器的其他测试先走到时会被关掉。
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`。

mod support;

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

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
