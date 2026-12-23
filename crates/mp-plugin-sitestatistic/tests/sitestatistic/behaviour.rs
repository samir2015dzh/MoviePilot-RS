//! 契约之外的行为：同时到达的事件、停用时的后台任务、出错时的应答与日志。

use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tracing::instrument::WithSubscriber as _;

use crate::support::{ID, World, contract};

const TOKEN: &str = "sitestatistic-key-0000";

/// 契约里「同一天」的站点与读数。
fn scene() -> Value {
    let contract = contract();
    let scenes = contract["scenarios"].as_array().unwrap();
    let found = scenes.iter().find(|scene| scene["name"] == "同一天");
    found.unwrap().clone()
}

/// 同时到达的事件只发一条通知。
#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_events_send_one_notice() {
    let world = World::new("st_events", TOKEN).await;
    world.seed(&scene()).await;
    let all = json!("*");
    let sent = tokio::join!(
        world.event(&all),
        world.event(&all),
        world.event(&all),
        world.event(&all)
    );
    assert_eq!(sent, (true, true, true, true));
    let messages = world.take_messages();
    assert_eq!(messages.len(), 1);
    let link = messages[0]["link"].as_str().unwrap();
    assert!(link.ends_with(ID), "{link}");
    // 重新加载后仍记得发过。
    world.runtime.reload(ID).await.unwrap();
    assert!(world.event(&all).await);
    assert!(world.take_messages().is_empty());
    world.finish().await;
}

/// 停用后事件不再处理；还没开始的“立即运行一次”取消。
#[tokio::test(flavor = "multi_thread")]
async fn stopping_cancels_the_pending_refresh() {
    let world = World::new("st_pending", TOKEN).await;
    world.seed(&scene()).await;
    let config = json!({"enabled": true, "onlyonce": true, "notify_type": "inc"});
    world.configure(&config).await;
    world.runtime.set_enabled(ID, false).await.unwrap();
    assert!(world.event(&json!("*")).await);
    assert!(world.take_messages().is_empty());
    // 比“立即运行一次”的三秒多留一些。
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(world.sites.refreshed.load(Ordering::SeqCst), 0);
    let config = world.runtime.store().config(ID).await.unwrap();
    assert_eq!(config["onlyonce"], false);
    world.finish().await;
}

/// 停用插件不等刷新结束。
#[tokio::test(flavor = "multi_thread")]
async fn stopping_does_not_wait_for_a_running_refresh() {
    let world = World::new("st_running", TOKEN).await;
    world.sites.stuck.store(true, Ordering::SeqCst);
    world.seed(&scene()).await;
    let config = json!({"enabled": false, "onlyonce": true});
    world.configure(&config).await;
    let running = |count| move |world: &World| world.sites.running.load(Ordering::SeqCst) == count;
    world.until("开始刷新", running(1)).await;
    world.runtime.set_enabled(ID, false).await.unwrap();
    world.until("不再等刷新", running(0)).await;
    assert_eq!(world.sites.refreshed.load(Ordering::SeqCst), 1);
    world.finish().await;
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 接口出错时应答不带原因；密钥与 Cookie 不进应答、日志、页面与通知。
#[tokio::test(flavor = "multi_thread")]
async fn credentials_stay_out_of_replies_and_logs() {
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
    let world = World::new("st_secrets", TOKEN).await;
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let work = async {
        let mut scene = scene();
        scene["refreshable"] = json!({"a.example": {"userid": null, "err_msg": "未登录"}});
        world.seed(&scene).await;
        let query = json!({"domain": "a.example"});
        let failed = world.refresh("query", &query).await;
        *world.sites.error.lock().unwrap() = Some("站点资源不可用：替身".to_owned());
        let broken = world.refresh("query", &query).await;
        assert_eq!(broken.0, 500);
        assert!(!broken.1.to_string().contains("替身"), "{}", broken.1);
        assert!(world.event(&json!("*")).await);
        json!([
            failed.1,
            broken.1,
            world.page().await,
            world.dashboard().await,
            world.take_messages(),
            world.data().await,
        ])
    };
    let shown = work.with_subscriber(subscriber).await.to_string();
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("站点资源不可用：替身"), "{log}");
    assert!(log.contains("站点数据统计通知发送完成"), "{log}");
    for text in [shown, log] {
        assert!(
            !text.contains(TOKEN) && !text.contains("site-cookie"),
            "{text}"
        );
    }
    world.finish().await;
}
