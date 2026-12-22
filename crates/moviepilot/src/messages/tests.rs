//! 各业务的通知端口接到同一个消息服务：写历史、按开关发到渠道、失败提示到网页。消息平台是本机替身。

#[path = "../../../mp-message/tests/support/mod.rs"]
mod platform;

use std::time::Duration;

use mp_download::submission::{DownloadMessenger, NotificationContext, NotificationMessage};
use mp_runtime::clock::SystemClock;
use mp_runtime::event::{EventHandler, EventType, HandlerError};
use mp_site_access::SiteMessage;
use mp_transfer_flow::downloader::{CleanupMessenger, CleanupNotice};
use mp_transfer_followup::TransferMessenger;
use mp_transfer_followup::followup::SuccessDelivery;
use mp_transfer_followup::notifications::{FailureMessage, SuccessMessage};
use platform::{Platform, Sent};
use serde_json::{Value, json};

use super::*;
use crate::config_reload::tests::{TempConfig, open, save};
use crate::test_db::TestDb;

struct Fixture {
    messenger: Messenger,
    platform: Platform,
    auth: Arc<AuthService>,
    bus: EventBus,
    _db: TestDb,
    _config: TempConfig,
}

impl Fixture {
    /// 与启动流程相同的装配；只启用 Telegram，所有类型都发给管理员。
    async fn new(label: &str) -> Self {
        let config = TempConfig::new();
        let (db, state, auth) = open(label, &config).await;
        let platform = Platform::start().await;
        let channels = json!([platform.telegram("chat-admin")]);
        save(&auth, "Notifications", &channels).await;
        let templates = json!({"downloadAdded": "{'title': '开始下载：{{ torrent_title }}', 'text': '用户：{{ username }}'}"});
        save(&auth, "NotificationTemplates", &templates).await;
        let bus = EventBus::new();
        bus.start();
        state.set_event_bus(bus.clone());
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let messenger = assemble(&state, &auth, &bus, &clock).await.unwrap();
        Self {
            messenger,
            platform,
            auth,
            bus,
            _db: db,
            _config: config,
        }
    }

    async fn sent(&self) -> Vec<Sent> {
        let service = self.messenger.service();
        assert!(service.settle(Duration::from_secs(20)).await);
        self.platform.take()
    }

    /// 恰好发出一条，且包含给定的文字。
    async fn expect(&self, text: &str) {
        let sent = self.sent().await;
        assert_eq!(sent.len(), 1, "{text}：{sent:?}");
        assert_eq!(sent[0].target, "chat-admin");
        let body = serde_json::from_str::<Value>(&sent[0].text).map_or_else(
            |_| decode(&sent[0].text),
            |value| {
                value["text"]
                    .as_str()
                    .or(value["caption"].as_str())
                    .unwrap_or_default()
                    .to_owned()
            },
        );
        assert!(body.contains(text), "{text}：{body}");
    }

    async fn history(&self) -> Vec<(String, Option<String>)> {
        sqlx::query_as("SELECT mtype, title FROM message ORDER BY id")
            .fetch_all(self.auth.pool())
            .await
            .unwrap()
    }
}

fn decode(form: &str) -> String {
    let url = mp_http::Url::parse(&format!("http://form/?{form}")).unwrap();
    url.query_pairs()
        .map(|(_, value)| value.into_owned())
        .collect()
}

/// 下载、整理、清理、站点与 RSS 的通知都到达渠道并写入历史。
#[tokio::test(flavor = "multi_thread")]
async fn business_notifications_reach_the_channel() {
    let f = Fixture::new("message_ports").await;
    let download = NotificationMessage {
        mtype: Some("资源下载".into()),
        ctype: Some("downloadAdded".into()),
        username: Some("nobody".into()),
        ..NotificationMessage::default()
    };
    // 下载提交时冻结内容，提交成功后由 Outbox 投递。
    let context = NotificationContext {
        torrent: json!({"title": "种子甲"}).as_object().cloned(),
        extra: json!({"username": "nobody"}).as_object().cloned().unwrap(),
        ..NotificationContext::default()
    };
    let snapshot = f.messenger.snapshot(download, context).await;
    assert_eq!(snapshot["title"], "开始下载：种子甲");
    assert_eq!(f.sent().await, []);
    f.messenger.deliver(&snapshot, "download-1").await.unwrap();
    f.expect("开始下载：种子甲").await;
    f.platform.fail("telegram", 1000);
    assert!(f.messenger.deliver(&snapshot, "download-2").await.is_err());
    f.platform.fail("telegram", 0);
    f.messenger.deliver(&snapshot, "download-2").await.unwrap();
    f.expect("开始下载：种子甲").await;

    let failed = NotificationMessage {
        mtype: Some("手动处理".into()),
        title: Some("添加下载任务失败".into()),
        ..NotificationMessage::default()
    };
    DownloadMessenger::post_message(&f.messenger, failed).await;
    f.expect("添加下载任务失败").await;

    f.messenger
        .post_failure(FailureMessage {
            mtype: "手动处理",
            title: "整理失败甲".into(),
            text: "原因".into(),
            image: None,
            username: None,
            link: None,
            buttons: None,
        })
        .await;
    f.expect("整理失败甲").await;
    f.messenger
        .post(CleanupNotice {
            title: "清理失败乙".into(),
            text: "原因".into(),
            username: None,
            link: None,
        })
        .await;
    f.expect("清理失败乙").await;
    f.messenger
        .post_rss_expired("site.example.invalid".into(), "原因".into())
        .await;
    // 标题里的句点只转义一次，粗体标记不会当作文字显示。
    f.expect(r"*站点 site\.example\.invalid RSS链接已过期，自动更新失败*")
        .await;
    f.messenger
        .post_site(SiteMessage {
            title: "站点甲收到新消息".into(),
            text: Some("内容".into()),
            link: None,
            source: None,
        })
        .await;
    f.expect("站点甲收到新消息").await;
    let history = f.history().await;
    let types: Vec<&str> = history.iter().map(|(mtype, _)| mtype.as_str()).collect();
    assert_eq!(
        types,
        [
            "资源下载",
            "资源下载",
            "手动处理",
            "手动处理",
            "手动处理",
            "站点",
            "站点"
        ]
    );
    f.messenger.service().stop().await;
    f.bus.stop().await;
}

/// 事件处理器失败时提示到网页实时消息。
#[tokio::test(flavor = "multi_thread")]
async fn handler_errors_are_shown_on_the_page() {
    let f = Fixture::new("message_errors").await;
    let config = mp_runtime::scheduler::SchedulerConfig::from_settings(&f.auth.settings());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let scheduler = Scheduler::new(config, clock, mp_runtime::progress::ProgressStore::new());
    attach(&f.messenger, &scheduler, &f.bus);
    let failing = EventHandler::blocking("test.failing", |_| Err(HandlerError("模拟失败".into())));
    f.bus.add_listener(EventType::SiteUpdated, failing, None);
    f.bus.post(EventType::SiteUpdated, Some(json!({})), None);
    let mut shown = Vec::new();
    for _ in 0..400 {
        shown = f.messenger.service().system().drain();
        if !shown.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let shown: Value = serde_json::from_str(&shown[0]).unwrap();
    assert_eq!(shown["level"], "error");
    assert!(
        shown["text"].as_str().unwrap().contains("模拟失败"),
        "{shown}"
    );
    f.messenger.service().stop().await;
    f.bus.stop().await;
}

/// 整理成功按默认模板渲染，正文、图片与历史页入口都到达渠道；媒体信息无效时只记日志。
#[tokio::test(flavor = "multi_thread")]
async fn organize_success_is_rendered_and_sent() {
    let f = Fixture::new("message_success").await;
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/message/units.json"
    );
    let contract: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let cases = contract["renders"].as_array().unwrap();
    let case = cases
        .iter()
        .find(|case| case["name"] == "default_organizeSuccess_tv")
        .unwrap();
    save(&f.auth, "NotificationTemplates", &case["templates"]).await;
    let object = |name: &str| case["context"][name].as_object().unwrap().clone();
    let delivery = |mediainfo| SuccessDelivery {
        message: SuccessMessage {
            file_list_new: vec!["/library/a.mkv".into()],
            file_count: 3,
            total_size: 5_368_709_120,
            season_episode: Some("S02 E03".into()),
            episodes_info: Some(case["context"]["episodes"].clone()),
            username: Some("nobody".into()),
            buttons: None,
        },
        meta: object("meta"),
        mediainfo,
        transferinfo: Value::Object(object("transfer")),
    };
    f.messenger.post_success(delivery(object("media"))).await;
    f.expect("共3个文件").await;
    let expected = case["result"]["title"].as_str().unwrap().to_owned();
    assert_eq!(f.history().await, [("整理入库".to_owned(), Some(expected))]);

    f.messenger
        .post_success(delivery(serde_json::Map::new()))
        .await;
    assert_eq!(f.sent().await, []);
    assert_eq!(f.history().await.len(), 1);
    f.messenger.service().stop().await;
    f.bus.stop().await;
}
