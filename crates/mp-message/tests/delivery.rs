//! 消息从业务到渠道的整条链路（工单 #87）：真实的数据库、发送队列与渠道客户端，消息平台是本机替身。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod database;
mod support;

use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use database::TestDb;
use jiff::SignedDuration;
use jiff::tz::TimeZone;
use mp_message::history::Viewer;
use mp_message::message::{MTYPE_MANUAL, MTYPE_SITE};
use mp_message::queue::{MessageQueue, Sender};
use mp_message::route::Delivery;
use mp_message::schedule::Schedule;
use mp_message::service::clawbot_store;
use mp_message::{Message, MessageDeps, MessageService, RenderContext};
use mp_notify::clawbot::bot::cache_key;
use mp_notify::config::ClientDeps;
use mp_notify::image::ImageFetcher;
use mp_notify::telegram::client::TelegramDeps;
use mp_notify::telegram::format::NoticeMarkdown;
use mp_runtime::clock::ManualClock;
use mp_runtime::event::BoxFuture;
use serde_json::{Value, json};
use sqlx::PgPool;
use support::{Platform, SECRETS, clawbot_state};
use tracing_subscriber::layer::{Context, SubscriberExt as _};

const SETTLE: Duration = Duration::from_secs(20);
const DOWNLOAD: &str = "资源下载";

static LOGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// 这里的消息都不带图片。
struct NoImages;

impl ImageFetcher for NoImages {
    fn fetch_image<'a>(&'a self, _url: &'a str) -> BoxFuture<'a, Option<Vec<u8>>> {
        Box::pin(async { None })
    }
}

/// 进程级日志层：记录全部日志文本。
struct Capture;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let _ = std::fmt::Write::write_fmt(&mut self.0, format_args!("{value:?} "));
            }
        }
        let mut text = Text(String::new());
        event.record(&mut text);
        LOGS.lock().unwrap().push(text.0);
    }
}

fn capture_logs() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(Capture))
            .unwrap();
    });
}

struct Temp(std::path::PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Harness {
    messages: MessageService,
    platform: Platform,
    clock: Arc<ManualClock>,
    pool: PgPool,
    temp: Temp,
    _db: TestDb,
}

fn service(pool: &PgPool, clock: &Arc<ManualClock>, temp: &std::path::Path) -> MessageService {
    MessageService::new(MessageDeps {
        pool: pool.clone(),
        clock: Arc::clone(clock) as _,
        tz: TimeZone::get("Asia/Shanghai").unwrap(),
        superuser: "admin".into(),
        bus: None,
        hostname: "host".into(),
        clients: ClientDeps {
            env: support::env(),
            clawbot_store: clawbot_store(temp),
            telegram: TelegramDeps {
                images: Arc::new(NoImages),
                markdown: Arc::new(NoticeMarkdown),
                forwarder: None,
            },
        },
    })
}

impl Harness {
    /// 三个渠道都启用；Telegram 有默认会话，`ClawBot` 有默认目标，企业微信应用没有。
    async fn new(label: &str, switches: Value) -> Self {
        capture_logs();
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        let platform = Platform::start().await;
        let temp =
            Temp(std::env::temp_dir().join(format!("mp-message-{label}-{}", std::process::id())));
        let store = clawbot_store(&temp.0);
        mp_notify::clawbot::bot::StateStore::set(
            store.as_ref(),
            &cache_key("id-wechatclawbot"),
            &clawbot_state(&platform.base),
        );
        // 北京时间 2026-03-05 21:07:09。
        let clock = Arc::new(ManualClock::new("2026-03-05T13:07:09Z".parse().unwrap()));
        let messages = service(&pool, &clock, &temp.0);
        let harness = Self {
            messages,
            platform,
            clock,
            pool,
            temp,
            _db: db,
        };
        let channels = json!([
            harness.platform.telegram("chat-admin"),
            harness.platform.wechat(),
            harness.platform.clawbot(Some("claw-admin")),
        ]);
        harness.config("Notifications", &channels).await;
        harness.config("NotificationSwitchs", &switches).await;
        for (name, superuser, settings) in [
            ("admin", true, json!({})),
            (
                "alice",
                false,
                json!({"telegram_userid": "tg-alice", "wechat_userid": "wx-alice", "wechatclawbot_userid": "claw-alice"}),
            ),
            ("bob", false, json!({"telegram_userid": "tg-bob"})),
            ("carol", false, json!({})),
        ] {
            sqlx::query("INSERT INTO \"user\" (name, account_type, hashed_password, is_active, is_superuser, is_otp, permissions, settings, notification_identity) \
                         VALUES ($1, 'local', 'x', true, $2, false, '{}', CAST($3 AS json), $1)")
                .bind(name)
                .bind(superuser)
                .bind(settings.to_string())
                .execute(&harness.pool)
                .await
                .unwrap();
        }
        harness.messages.start().await.unwrap();
        assert_eq!(harness.messages.channels().len(), 3);
        harness
    }

    async fn config(&self, key: &str, value: &Value) {
        sqlx::query("DELETE FROM systemconfig WHERE key = $1")
            .bind(key)
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
            .bind(key)
            .bind(value.to_string())
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn post(&self, message: Message) -> Vec<(&'static str, String)> {
        self.messages
            .post_message(message, RenderContext::default())
            .await;
        assert!(self.messages.settle(SETTLE).await);
        self.platform.take_targets()
    }

    async fn history(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM message")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

fn switch(action: &str) -> Value {
    json!([{"type": DOWNLOAD, "action": action}])
}

fn message(username: Option<&str>) -> Message {
    Message {
        mtype: Some(DOWNLOAD.into()),
        title: Some("开始下载".into()),
        text: Some("正文-不应进日志".into()),
        username: json!(username),
        ..Message::default()
    }
}

fn targets(items: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    items
        .iter()
        .map(|(channel, target)| (*channel, (*target).to_owned()))
        .collect()
}

/// 发送范围与接收人：没有绑定的用户收不到，也不会改发给其他人或全体成员。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn personal_messages_never_reach_others() {
    let h = Harness::new("personal", switch("user")).await;
    let alice = targets(&[
        ("clawbot", "claw-alice"),
        ("telegram", "tg-alice"),
        ("wechat", "wx-alice"),
    ]);
    assert_eq!(h.post(message(Some("alice"))).await, alice);
    // 只绑定了 Telegram：企业微信不会 @all，ClawBot 不会发给默认目标。
    assert_eq!(
        h.post(message(Some("bob"))).await,
        targets(&[("telegram", "tg-bob")])
    );
    assert_eq!(h.post(message(Some("carol"))).await, targets(&[]));
    // 三条都有历史。
    assert_eq!(h.history().await, 3);

    // 用户不存在时按 Python 转给管理员；企业微信应用没有管理员默认目标，不会发给全体成员。
    let admin = targets(&[("clawbot", "claw-admin"), ("telegram", "chat-admin")]);
    assert_eq!(h.post(message(Some("ghost"))).await, admin);

    // 写明接收人但没写渠道，三种渠道都启用时不知道是谁的标识，不发送；写明渠道后只发那一个。
    let direct = Message {
        userid: json!("someone"),
        ..message(None)
    };
    assert_eq!(h.post(direct.clone()).await, targets(&[]));
    let direct = Message {
        channel: Some("Telegram".into()),
        ..direct
    };
    assert_eq!(h.post(direct).await, targets(&[("telegram", "someone")]));

    // 读不到用户绑定时不发送，业务不受影响。
    sqlx::query("ALTER TABLE \"user\" RENAME TO user_gone")
        .execute(&h.pool)
        .await
        .unwrap();
    assert_eq!(h.post(message(Some("alice"))).await, targets(&[]));
    h.messages.stop().await;
}

/// 结构化正文在 Telegram 里按普通消息排版，不把 Rich Message 的 `##` 与 `&#45;` 原样发给用户。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn structured_messages_are_readable_in_telegram() {
    let h = Harness::new("structured", switch("admin")).await;
    let message = Message {
        channel: Some("Telegram".into()),
        rich_content: Some(json!({"title": "站点自动签到", "blocks": [
            {"text": "日期：2026-12-23\n已选：2 个"},
            {"title": "确认签到成功 · 1", "text": "甲站(备用)"},
        ]})),
        ..message(None)
    };
    h.messages
        .post_message(message, RenderContext::default())
        .await;
    assert!(h.messages.settle(SETTLE).await);
    let sent = h.platform.take();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        support::field(sent[0].text.as_bytes(), "text"),
        "*站点自动签到*\n日期：2026\\-12\\-23\n已选：2 个\n\n*确认签到成功 · 1*\n甲站\\(备用\\)"
    );
    h.messages.stop().await;
}

/// 一个渠道失败、另一个很慢，都不影响第三个渠道，业务也不等待。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_failures_are_isolated() {
    let h = Harness::new("isolated", switch("user")).await;
    h.platform.fail("telegram", 1000);
    h.platform.delay("clawbot", Duration::from_secs(3));
    let started = Instant::now();
    h.messages
        .post_message(message(Some("alice")), RenderContext::default())
        .await;
    assert!(started.elapsed() < Duration::from_secs(2), "业务不等渠道");
    let deadline = Instant::now() + SETTLE;
    let first = loop {
        let sent = h.platform.take_targets();
        if !sent.is_empty() || Instant::now() > deadline {
            break sent;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(first, targets(&[("wechat", "wx-alice")]));
    assert!(h.messages.settle(SETTLE).await);
    assert_eq!(
        h.platform.take_targets(),
        targets(&[("clawbot", "claw-alice")])
    );
    // Telegram 的失败提示到网页，内容不含凭据与接收人。
    let shown = h.messages.system().drain();
    assert_eq!(shown.len(), 1);
    let shown: Value = serde_json::from_str(&shown[0]).unwrap();
    assert_eq!(shown["level"], "error");
    assert_eq!(
        shown["text"],
        "TelegramModule.post_message：Telegram 通知发送未确认：电报"
    );
    // 渠道恢复后继续可用。
    h.platform.fail("telegram", 0);
    assert_eq!(
        h.post(message(Some("bob"))).await,
        targets(&[("telegram", "tg-bob")])
    );
    h.messages.stop().await;
    let logs = LOGS.lock().unwrap().join("\n");
    assert!(logs.contains("通知发送未确认"));
    for secret in SECRETS {
        assert!(!logs.contains(secret), "日志里有凭据");
    }
    assert!(!logs.contains("不应进日志"));
}

/// 官方版的 Telegram 渠道可以没有默认会话（工单 #120）：绑定了账号的照常收到，其余的不发，也不当作失败重试。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telegram_works_without_a_default_chat() {
    let h = Harness::new("nochat", switch("admin,user")).await;
    let mut telegram = h.platform.telegram("");
    let config = telegram["config"].as_object_mut().unwrap();
    config.remove("TELEGRAM_CHAT_ID");
    h.config("Notifications", &json!([telegram])).await;
    h.messages.reload_channels(None).await.unwrap();
    // 管理员没有绑定，也没有默认会话
    assert_eq!(
        h.post(message(Some("alice"))).await,
        targets(&[("telegram", "tg-alice")])
    );
    sqlx::query(
        "UPDATE \"user\" SET settings = '{\"telegram_userid\": \"tg-admin\"}' WHERE name = 'admin'",
    )
    .execute(&h.pool)
    .await
    .unwrap();
    assert_eq!(
        h.post(message(Some("alice"))).await,
        targets(&[("telegram", "tg-admin"), ("telegram", "tg-alice")])
    );
    h.config("NotificationSwitchs", &switch("all")).await;
    h.messages
        .post_message_strict(message(Some("alice")), "event-all")
        .await
        .unwrap();
    assert_eq!(h.platform.take_targets(), targets(&[]));
    h.messages.stop().await;
}

/// 持久通知：未确认时报错重试，只重发未确认的渠道，历史只写一条；重启后同一事件的历史也不重复。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn durable_retries_do_not_duplicate() {
    let h = Harness::new("durable", switch("user")).await;
    h.platform.fail("telegram", 1000);
    let error = h
        .messages
        .post_message_strict(message(Some("alice")), "event-1")
        .await
        .unwrap_err();
    assert_eq!(error, "Telegram 通知发送未确认：电报");
    assert_eq!(
        h.platform.take_targets(),
        targets(&[("clawbot", "claw-alice"), ("wechat", "wx-alice")])
    );
    h.platform.fail("telegram", 0);
    let retry = || {
        h.messages
            .post_message_strict(message(Some("alice")), "event-1")
    };
    retry().await.unwrap();
    assert_eq!(
        h.platform.take_targets(),
        targets(&[("telegram", "tg-alice")])
    );
    retry().await.unwrap();
    assert_eq!(h.platform.take_targets(), targets(&[]));
    assert_eq!(h.history().await, 1);
    h.messages.stop().await;

    let restarted = service(&h.pool, &h.clock, &h.temp.0);
    restarted.start().await.unwrap();
    // 重启本身不会发出任何历史消息。
    assert!(restarted.settle(SETTLE).await);
    assert_eq!(h.platform.take_targets(), targets(&[]));
    restarted
        .post_message_strict(message(Some("bob")), "event-1")
        .await
        .unwrap();
    assert_eq!(h.history().await, 1);
    restarted.stop().await;
}

/// 发送时段外排队，改时段后立即发出；自带接收人的消息不等时段；停机丢弃排队的消息，不再接收新消息。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_messages_follow_the_schedule() {
    let h = Harness::new("schedule", switch("admin")).await;
    let night = json!([{"start": "22:30", "end": "07:15"}]);
    h.config("NotificationSendTime", &night).await;
    h.messages.reload_schedule().await.unwrap();
    assert_eq!(h.post(message(None)).await, targets(&[]));
    assert_eq!(h.messages.queue().held(), 1);
    let direct = Message {
        userid: json!("someone"),
        channel: Some("Telegram".into()),
        ..message(None)
    };
    assert_eq!(h.post(direct).await, targets(&[("telegram", "someone")]));
    assert_eq!(h.messages.queue().held(), 1);

    // 跨过午夜仍在时段内；重新载入时段会立即检查。
    h.clock.advance(SignedDuration::from_hours(3));
    h.messages.reload_schedule().await.unwrap();
    let deadline = Instant::now() + SETTLE;
    while h.messages.queue().held() > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(h.messages.settle(SETTLE).await);
    let admin = targets(&[("clawbot", "claw-admin"), ("telegram", "chat-admin")]);
    assert_eq!(h.platform.take_targets(), admin);

    h.clock.advance(SignedDuration::from_hours(12));
    assert_eq!(h.post(message(None)).await, targets(&[]));
    assert_eq!(h.messages.queue().held(), 1);
    assert!(h.messages.stop().await);
    h.messages
        .post_message(message(None), RenderContext::default())
        .await;
    assert_eq!(h.platform.take_targets(), targets(&[]));
    assert_eq!(h.messages.queue().held(), 0);
}

/// 停机时先把已决定发送的消息发完。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_sends_what_is_ready() {
    let h = Harness::new("stop", switch("user")).await;
    h.platform.delay("telegram", Duration::from_millis(300));
    for _ in 0..3 {
        h.messages
            .post_message(message(Some("bob")), RenderContext::default())
            .await;
    }
    assert!(h.messages.stop().await);
    assert_eq!(h.platform.take_targets().len(), 3);
}

/// 重建渠道后用新配置发送；停用全部渠道后不再发送，历史照写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channels_reload() {
    let h = Harness::new("reload", switch("admin")).await;
    let mut moved = h.platform.telegram("chat-new");
    h.config("Notifications", &json!([moved])).await;
    h.messages.reload_channels(None).await.unwrap();
    assert_eq!(
        h.post(message(None)).await,
        targets(&[("telegram", "chat-new")])
    );
    moved["enabled"] = json!(false);
    h.config("Notifications", &json!([moved])).await;
    h.messages.reload_channels(None).await.unwrap();
    assert_eq!(h.post(message(None)).await, targets(&[]));
    assert_eq!(h.history().await, 2);
    h.messages.stop().await;
}

/// 启动时连不上企业微信：其余渠道照常，网络恢复后重试即接上，顺序与配置一致；配置问题不重试。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreachable_channels_recover() {
    let h = Harness::new("recover", switch("admin")).await;
    let mut bot = h.platform.wechat();
    bot["id"] = json!("id-bot");
    bot["name"] = json!("智能机器人");
    bot["config"] = json!({"WECHAT_MODE": "bot"});
    let configs = json!([h.platform.wechat(), h.platform.telegram("chat-admin"), bot]);
    h.config("Notifications", &configs).await;
    let names = || -> Vec<String> {
        let channels = h.messages.channels();
        channels.iter().map(|c| c.name().to_owned()).collect()
    };
    let failures = || -> Vec<(Option<String>, bool)> {
        let failures = h.messages.init_failures().into_iter();
        failures.map(|f| (f.name, f.retryable)).collect()
    };
    let bot_failure = (Some("智能机器人".to_owned()), false);

    h.platform.fail("gettoken", usize::MAX);
    h.messages.reload_channels(None).await.unwrap();
    assert_eq!(names(), ["电报"]);
    let telegram = Arc::as_ptr(&h.messages.channels()[0].instance);
    assert_eq!(
        failures(),
        [(Some("企微".to_owned()), true), bot_failure.clone()]
    );
    assert!(!h.messages.retry_failed_channels().await);
    assert_eq!(names(), ["电报"]);
    assert_eq!(failures().len(), 2);

    h.platform.fail("gettoken", 0);
    assert!(h.messages.retry_failed_channels().await);
    assert_eq!(names(), ["企微", "电报"]);
    assert_eq!(failures(), [bot_failure]);
    assert_eq!(
        Arc::as_ptr(&h.messages.channels()[1].instance),
        telegram,
        "正常的渠道不重建"
    );
    assert!(!h.messages.retry_failed_channels().await);
    h.messages.stop().await;
}

/// 用户模板在沙箱里渲染：读不到文件，死循环与超大结果会中止，也不能改接收人；失败时消息保持原样。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn templates_are_sandboxed() {
    let h = Harness::new("sandbox", switch("admin")).await;
    let render = async |template: &str| {
        h.config("NotificationTemplates", &json!({"downloadAdded": template}))
            .await;
        let message = Message {
            ctype: Some("downloadAdded".into()),
            ..Message::default()
        };
        let started = Instant::now();
        let context = RenderContext {
            extra: json!({"username": "u"}).as_object().unwrap().clone(),
            ..RenderContext::default()
        };
        let message = h.messages.render(message, context).await;
        assert!(started.elapsed() < Duration::from_secs(20), "{template}");
        message
    };
    for text in [
        "{% include '/etc/passwd' %}",
        "{% import '/etc/passwd' as x %}",
        "{% extends '/etc/passwd' %}",
        "{% for a in range(99999) %}{% for b in range(99999) %}{% endfor %}{% endfor %}",
        "{% macro f() %}{{ f() }}{% endmacro %}{{ f() }}",
        "{{ ''.__class__.__mro__ }}",
        "{% for a in range(9999) %}{% for b in range(99) %}{{ 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' }}{% endfor %}{% endfor %}",
    ] {
        let message = render(&json!({"title": "t", "text": text}).to_string()).await;
        assert_eq!((message.title, message.text), (None, None), "{text}");
    }
    let message = render(
        &json!({"title": "{{ username }}", "userid": "victim", "channel": "Telegram", "file_path": "/etc/passwd", "targets": {"telegram_userid": "victim"}})
            .to_string(),
    )
    .await;
    assert_eq!(message.title.as_deref(), Some("u"));
    assert_eq!(message.userid, Value::Null);
    assert_eq!((message.channel, message.file_path), (None, None));
    assert!(message.targets.is_none());
    h.messages.stop().await;
}

/// 普通用户只看到公开类型与自己的记录；公开类型里写明发给别人的也看不到。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_hides_messages_of_others() {
    let h = Harness::new("history", json!([{"type": DOWNLOAD, "action": "all"}])).await;
    for (title, mtype, userid) in [
        ("公开", DOWNLOAD, Value::Null),
        ("公开类型但发给别人", DOWNLOAD, json!("9")),
        ("自己的", MTYPE_MANUAL, json!("3")),
        ("站点", MTYPE_SITE, Value::Null),
    ] {
        let message = Message {
            title: Some(title.into()),
            mtype: Some(mtype.into()),
            userid,
            channel: Some("Web".into()),
            ..Message::default()
        };
        h.post(message).await;
    }
    let titles = async |viewer: Viewer| {
        let rows = h.messages.history(&viewer, None, 1, 20).await.unwrap();
        let titles: Vec<String> = rows
            .iter()
            .map(|row| row["title"].as_str().unwrap().to_owned())
            .collect();
        titles
    };
    let public_types = h.messages.switches().await.unwrap().public_types();
    let user = |userid: &str| Viewer::User {
        userid: userid.into(),
        public_types: public_types.clone(),
    };
    assert_eq!(titles(user("3")).await, ["自己的", "公开"]);
    assert_eq!(titles(user("")).await, ["公开"]);
    assert_eq!(titles(Viewer::Superuser).await.len(), 4);
    h.messages.stop().await;
}

/// 记录发送顺序的假渠道。
#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

impl Sender for Recorder {
    fn send(&self, message: Message) -> BoxFuture<'_, ()> {
        self.0
            .lock()
            .unwrap()
            .push(message.title.unwrap_or_default());
        Box::pin(async {})
    }
}

impl Recorder {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

/// 队列自己按时钟检查时段：时区、跨午夜、边界分钟与逐条核对，全部用可控时钟。
#[tokio::test(start_paused = true)]
async fn queue_wakes_up_when_the_window_opens() {
    // 北京时间 21:00；同一时刻在 UTC 是 13:00，时段必须按本地时区判断。
    let clock = Arc::new(ManualClock::new("2026-03-05T13:00:00Z".parse().unwrap()));
    let schedule = || Schedule::parse(&json!([{"start": "22:30", "end": "07:15"}]));
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let queue = MessageQueue::new(Arc::clone(&clock) as _, tz, schedule());
    let sender = Arc::new(Recorder::default());
    queue.start(Arc::clone(&sender) as _);
    let submit = |title: &str, immediately: bool| {
        queue.submit(Delivery {
            message: Message {
                title: Some(title.into()),
                ..Message::default()
            },
            immediately,
        });
    };
    let tick = async |time: &str| {
        clock.set(time.parse().unwrap());
        tokio::time::sleep(Duration::from_secs(25)).await;
        sender.take()
    };
    submit("一", false);
    submit("二", false);
    submit("立即", true);
    assert_eq!(tick("2026-03-05T14:29:59Z").await, ["立即"]);
    assert_eq!(tick("2026-03-05T14:30:00Z").await, ["一", "二"]);
    submit("三", false);
    assert_eq!(tick("2026-03-05T16:30:00Z").await, ["三"], "跨过午夜");
    // 07:15 这一分钟仍可发送，07:16 起排队到当晚。
    clock.set("2026-03-05T23:15:59Z".parse().unwrap());
    submit("四", false);
    assert_eq!(tick("2026-03-05T23:15:59Z").await, ["四"]);
    clock.set("2026-03-05T23:16:00Z".parse().unwrap());
    submit("五", false);
    assert_eq!(tick("2026-03-06T00:00:00Z").await, [""; 0]);
    assert_eq!(tick("2026-03-06T14:30:00Z").await, ["五"]);
    assert!(queue.stop(Duration::from_secs(1)).await);
}

/// 发完有持久记录的通知时，渠道已经收到了。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settled_messages_have_reached_the_channel() {
    let h = Harness::new("settled", switch("admin")).await;
    h.platform.delay("telegram", Duration::from_secs(1));
    h.messages
        .post_message_settled(message(None), RenderContext::default())
        .await;
    let sent = h.platform.take_targets();
    assert!(sent.contains(&("telegram", "chat-admin".to_owned())));
    h.messages.stop().await;
}

/// 有持久记录的通知（订阅新增、订阅完成）只在时段外排队：别的由调用方当场发，不排在卡住的消息后面。
#[test]
fn admitted_messages_are_left_to_the_caller() {
    let clock = Arc::new(ManualClock::new("2026-03-05T13:00:00Z".parse().unwrap()));
    let schedule = Schedule::parse(&json!([{"start": "22:30", "end": "07:15"}]));
    let queue = MessageQueue::new(Arc::clone(&clock) as _, TimeZone::UTC, schedule);
    let delivery = |immediately| Delivery {
        message: Message::default(),
        immediately,
    };
    assert!(queue.admit(delivery(true)).is_some());
    assert_eq!(queue.held(), 0);
    assert!(queue.admit(delivery(false)).is_none(), "时段外");
    assert_eq!(queue.held(), 1);
    clock.set("2026-03-05T22:30:00Z".parse().unwrap());
    assert!(queue.admit(delivery(false)).is_some());
}

/// 官方版渠道设置的导入：只在内容变化时覆盖 `Notifications`，不改 `ChannelSettings`。
#[tokio::test]
async fn official_channel_settings_are_imported_once_per_change() {
    use mp_message::channel_settings::import;
    let db = TestDb::create("channel_import").await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let save = async |key: &str, value: Value| {
        sqlx::query(
            "INSERT INTO systemconfig (key, value) VALUES ($1, $2) \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        )
        .bind(key)
        .bind(value)
        .execute(&pool)
        .await
        .unwrap();
    };
    let load = async |key: &str| -> Value {
        sqlx::query_scalar("SELECT value FROM systemconfig WHERE key = $1")
            .bind(key)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let settings = |name: &str| {
        json!({"connections": {"c1": {"id": "c1", "name": name, "provider": "telegram", "enabled": true}},
               "notifications": {"c1": {"enabled": true, "message_types": ["站点"]}}, "interactions": {}})
    };
    assert_eq!(import(&pool).await.unwrap(), None, "没有官方版设置");
    save("Notifications", json!([{"name": "旧值"}])).await;
    save("ChannelSettings", settings("甲")).await;
    assert_eq!(import(&pool).await.unwrap(), Some(1));
    assert_eq!(load("Notifications").await[0]["name"], "甲");
    // 在 Rust 版里改过之后重启，不再覆盖。
    save("Notifications", json!([{"name": "自己改的"}])).await;
    assert_eq!(import(&pool).await.unwrap(), None);
    assert_eq!(load("Notifications").await[0]["name"], "自己改的");
    // 退回官方版改过设置后再切换。
    save("ChannelSettings", settings("乙")).await;
    assert_eq!(import(&pool).await.unwrap(), Some(1));
    assert_eq!(load("Notifications").await[0]["name"], "乙");
    assert_eq!(load("ChannelSettings").await, settings("乙"));
    // 内容不是官方版的格式时不动现有渠道。
    save("ChannelSettings", json!([])).await;
    assert_eq!(import(&pool).await.unwrap(), None);
    assert_eq!(load("Notifications").await[0]["name"], "乙");
}
