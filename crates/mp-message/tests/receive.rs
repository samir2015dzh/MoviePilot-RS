//! 接收渠道消息（工单 #88）：真实的渠道客户端与轮询循环，消息平台是本机替身。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod database;
mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use database::TestDb;
use jiff::tz::TimeZone;
use mp_message::receive::{IncomingHandler, Receiver};
use mp_message::service::clawbot_store;
use mp_message::{MessageDeps, MessageService};
use mp_notify::clawbot::bot::cache_key;
use mp_notify::config::ClientDeps;
use mp_notify::image::ImageFetcher;
use mp_notify::incoming::IncomingMessage;
use mp_notify::py::JsonMap;
use mp_notify::telegram::client::TelegramDeps;
use mp_notify::telegram::format::NoticeMarkdown;
use mp_notify::wechat::crypto::WxBizMsgCrypt;
use mp_runtime::clock::SystemClock;
use mp_runtime::event::BoxFuture;
use serde_json::{Value, json};
use support::{Platform, clawbot_state};

const WAIT: Duration = Duration::from_secs(20);
const CALLBACK_TOKEN: &str = "callback-token";
const AES_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

struct NoImages;

impl ImageFetcher for NoImages {
    fn fetch_image<'a>(&'a self, _url: &'a str) -> BoxFuture<'a, Option<Vec<u8>>> {
        Box::pin(async { None })
    }
}

/// 记录收到的消息；文本为“慢”时处理较久。
#[derive(Default)]
struct Recorder(Mutex<Vec<IncomingMessage>>);

impl IncomingHandler for Recorder {
    fn handle(&self, message: IncomingMessage) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if message.text.as_deref() == Some("慢") {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            self.0.lock().unwrap().push(message);
        })
    }
}

impl Recorder {
    fn texts(&self) -> Vec<String> {
        let messages = self.0.lock().unwrap();
        let mut texts: Vec<String> = messages
            .iter()
            .map(|m| m.callback_data.clone().or(m.text.clone()).unwrap())
            .collect();
        texts.sort();
        texts
    }

    async fn wait(&self, count: usize) {
        let deadline = Instant::now() + WAIT;
        while self.0.lock().unwrap().len() < count {
            assert!(Instant::now() < deadline, "只收到 {:?}", self.texts());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

struct Harness {
    receiver: Receiver,
    recorder: Arc<Recorder>,
    messages: MessageService,
    platform: Platform,
    pool: sqlx::PgPool,
    temp: std::path::PathBuf,
    _db: TestDb,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.temp);
    }
}

impl Harness {
    async fn new(label: &str) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let platform = Platform::start().await;
        let temp = std::env::temp_dir().join(format!("mp-receive-{label}-{}", std::process::id()));
        let messages = MessageService::new(MessageDeps {
            pool: pool.clone(),
            clock: Arc::new(SystemClock),
            tz: TimeZone::UTC,
            superuser: "admin".into(),
            bus: None,
            hostname: "host".into(),
            clients: ClientDeps {
                env: support::env(),
                clawbot_store: clawbot_store(&temp),
                telegram: TelegramDeps {
                    images: Arc::new(NoImages),
                    markdown: Arc::new(NoticeMarkdown),
                    forwarder: None,
                },
            },
        });
        let recorder = Arc::new(Recorder::default());
        let receiver = Receiver::new(messages.clone(), Arc::clone(&recorder) as _);
        Self {
            receiver,
            recorder,
            messages,
            platform,
            pool,
            temp,
            _db: db,
        }
    }

    /// 保存渠道配置并按配置重载的次序替换渠道、重启接收。
    async fn channels(&self, channels: &[Value]) {
        sqlx::query("DELETE FROM systemconfig WHERE key = 'Notifications'")
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO systemconfig (key, value) VALUES ('Notifications', CAST($1 AS json))",
        )
        .bind(json!(channels).to_string())
        .execute(&self.pool)
        .await
        .unwrap();
        self.messages.reload_channels(None).await.unwrap();
        self.receiver.reload().await;
    }

    fn wechat(&self) -> Value {
        let mut conf = self.platform.wechat();
        conf["config"]["WECHAT_TOKEN"] = json!(CALLBACK_TOKEN);
        conf["config"]["WECHAT_ENCODING_AESKEY"] = json!(AES_KEY);
        conf
    }
}

fn text(update: i64, text: &str) -> Value {
    json!({"update_id": update, "message": {
        "message_id": update, "text": text, "chat": {"id": 7, "type": "private"}, "from": {"id": 7, "username": "alice"},
    }})
}

fn wechat_xml(content: &str) -> String {
    format!(
        "<xml><ToUserName>corp</ToUserName><FromUserName>zhang</FromUserName><CreateTime>1</CreateTime>\
         <MsgType>text</MsgType><Content>{content}</Content><MsgId>42</MsgId></xml>"
    )
}

/// 加密一条企业微信回调；`nonce` 不同时签名也不同，对应平台的重试。
fn wechat_callback(xml: &str, nonce: &str) -> (String, JsonMap) {
    let crypt = WxBizMsgCrypt::new(Some(CALLBACK_TOKEN), Some(AES_KEY), Some("corp")).unwrap();
    let (code, body) = crypt.encrypt_msg(xml, nonce, "1765000001", b"0123456789abcdef");
    assert_eq!(code, 0);
    let body = body.unwrap();
    let (_, rest) = body.split_once("<MsgSignature><![CDATA[").unwrap();
    let (signature, _) = rest.split_once("]]>").unwrap();
    let args = json!({"msg_signature": signature, "timestamp": "1765000001", "nonce": nonce});
    (body.clone(), args.as_object().unwrap().clone())
}

/// 文本与按钮都收到一次；重载不会漏收或重复，停用渠道后不再接收。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telegram_updates_are_handled_once() {
    let h = Harness::new("telegram").await;
    let mut conf = h.platform.telegram("chat");
    // 旧名单不再决定能否使用，由统一授权判断。
    conf["config"]["TELEGRAM_USERS"] = json!("1");
    conf["config"]["TELEGRAM_ADMINS"] = json!("1");
    h.channels(std::slice::from_ref(&conf)).await;
    h.platform.push_update(text(10, "/sites"));
    h.platform
        .push_update(json!({"update_id": 11, "callback_query": {
            "id": "cb", "data": "sites:abc:close", "from": {"id": 7, "username": "alice"},
            "message": {"message_id": 5, "chat": {"id": 7}},
        }}));
    h.recorder.wait(2).await;
    assert_eq!(h.recorder.texts(), ["/sites", "sites:abc:close"]);
    let first = h.recorder.0.lock().unwrap()[0].clone();
    assert_eq!(first.userid, Some(json!(7)));
    assert_eq!(first.is_channel_admin, None);
    let answered = h.platform.take_calls();
    assert!(
        answered
            .iter()
            .any(|(name, _)| name == "answerCallbackQuery")
    );

    h.channels(std::slice::from_ref(&conf)).await;
    h.platform.push_update(text(12, "重载之后"));
    h.recorder.wait(3).await;
    // 停用渠道：不再拉取，也不受理以它为来源的回调；已处理的更新已向平台确认。
    h.channels(&[]).await;
    assert_eq!(h.platform.pending_updates(), 0);
    h.platform.push_update(text(13, "停用之后"));
    assert!(
        h.receiver
            .accept(Some("电报"), text(14, "回调").to_string(), JsonMap::new())
    );
    h.receiver.in_flight().settle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.recorder.texts().len(), 3);
    assert_eq!(h.platform.pending_updates(), 1);
}

/// 停机：不再接收新消息，已开始的处理完成后才结束。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_drains_started_messages() {
    let h = Harness::new("stop").await;
    h.channels(&[h.platform.telegram("chat")]).await;
    h.platform.push_update(text(1, "慢"));
    let deadline = Instant::now() + WAIT;
    while h.platform.pending_updates() == 1 && h.recorder.0.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    h.receiver.stop().await;
    assert!(h.receiver.drain(WAIT).await);
    assert_eq!(h.recorder.texts(), ["慢"]);
    assert!(
        !h.receiver
            .accept(Some("电报"), text(2, "晚到").to_string(), JsonMap::new())
    );
    // 停止之后的配置重载不会重新开始接收。
    h.platform.push_update(text(3, "停止之后"));
    h.channels(&[h.platform.telegram("chat")]).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.recorder.texts(), ["慢"]);
}

/// 企业微信：验签失败、来源不明、带实体定义的报文不处理；平台重试只执行一次。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wechat_callbacks_are_verified_and_deduplicated() {
    let h = Harness::new("wechat").await;
    h.channels(&[h.wechat()]).await;
    let accept = |source: Option<&'static str>, body: &str, args: &JsonMap| {
        assert!(h.receiver.accept(source, body.to_owned(), args.clone()));
    };
    let (body, args) = wechat_callback(&wechat_xml("你好"), "n1");
    let mut forged = args.clone();
    forged.insert("msg_signature".into(), json!("0".repeat(40)));
    accept(Some("企微"), &body, &forged);
    accept(Some("企微"), &body, &JsonMap::new());
    accept(Some("不存在"), &body, &args);
    accept(None, &body, &args);
    let (outer, outer_args) = (
        format!("<!DOCTYPE xml [<!ENTITY a \"b\">]>{body}"),
        args.clone(),
    );
    accept(Some("企微"), &outer, &outer_args);
    let bomb = "<!DOCTYPE xml [<!ENTITY a \"aaaa\"><!ENTITY b \"&a;&a;&a;&a;\">]>";
    let (inner, inner_args) = wechat_callback(&format!("{bomb}{}", wechat_xml("&b;")), "n2");
    accept(Some("企微"), &inner, &inner_args);
    h.receiver.in_flight().settle().await;
    assert_eq!(h.recorder.texts(), Vec::<String>::new());

    accept(Some("企微"), &body, &args);
    accept(Some("企微"), &body, &args);
    let (retry, retry_args) = wechat_callback(&wechat_xml("你好"), "n3");
    accept(Some("企微"), &retry, &retry_args);
    h.receiver.in_flight().settle().await;
    assert_eq!(h.recorder.texts(), ["你好"]);
}

/// `ClawBot`：重复投递只处理一次；扫码登录前不拉取。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clawbot_messages_are_polled() {
    let h = Harness::new("clawbot").await;
    let conf = h.platform.clawbot(None);
    let message = json!({"from_user_id": "u1", "message_id": 9, "item_list": [{"type": 1, "text_item": {"text": "你好"}}]});
    h.platform.push_clawbot(message.clone());
    h.channels(std::slice::from_ref(&conf)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.recorder.texts(), Vec::<String>::new());
    mp_notify::clawbot::bot::StateStore::set(
        clawbot_store(&h.temp).as_ref(),
        &cache_key("id-wechatclawbot"),
        &clawbot_state(&h.platform.base),
    );
    h.channels(&[conf]).await;
    h.recorder.wait(1).await;
    h.platform.push_clawbot(message);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(h.recorder.texts(), ["你好"]);
}
