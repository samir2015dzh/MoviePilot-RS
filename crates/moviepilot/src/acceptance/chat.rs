//! 聊天里的完整流程（工单 #88）：关联账号、搜索、下载、订阅与命令，消息平台是本机替身。

use super::*;
use crate::platform::Platform;
use crate::restart::Exit;

const ADMIN: i64 = 7;
const MEMBER: i64 = 8;
/// 两名用户收到的回复，不含发给管理员频道的业务通知。
type Replies = Vec<(String, String)>;

/// 用 Telegram 私聊的用户。
struct Chat {
    platform: Platform,
    update: AtomicUsize,
}

impl Chat {
    async fn new(world: &World) -> Self {
        let platform = Platform::start().await;
        let pool = connect(world.db.options()).await;
        let channels = json!([platform.telegram("chat-admin")]);
        sqlx::query(
            "INSERT INTO systemconfig (key, value) VALUES ('Notifications', $1::text::json)",
        )
        .bind(channels.to_string())
        .execute(&pool)
        .await
        .unwrap();
        Self {
            platform,
            update: AtomicUsize::new(1),
        }
    }

    /// 发一条更新，处理完后返回收到的回复（接收人与文字）。
    async fn push(&self, app: &App, mut update: Value) -> Replies {
        let id = self.update.fetch_add(1, Ordering::Relaxed);
        update["update_id"] = json!(id);
        if let Some(message) = update.get_mut("message") {
            message["message_id"] = json!(id);
        }
        if let Some(query) = update.get_mut("callback_query") {
            query["id"] = json!(id.to_string());
        }
        self.platform.push_update(update);
        let until = std::time::Instant::now() + PATIENCE;
        while self.platform.pending_updates() > 0 {
            assert!(std::time::Instant::now() < until, "更新没有被确认");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        app.interaction.receiver.in_flight().settle().await;
        assert!(app.bus.drain(None, false).await);
        app.interaction.running.settle().await;
        // 定时补发可能抢先认领了刚写下的通知，这时由它发送，也要等它发完。
        let sent = "SELECT NOT EXISTS (SELECT 1 FROM outboxmessage WHERE status = 'processing')";
        app.wait("补发的通知", sent).await;
        assert!(app.state.messages().unwrap().settle(PATIENCE).await);
        let sent = self.platform.take().into_iter();
        sent.map(|sent| (sent.target, decoded(&sent.text)))
            .collect()
    }

    async fn say(&self, app: &App, user: i64, text: &str) -> Replies {
        let message = json!({
            "text": text, "chat": {"id": user, "type": "private"},
            "from": {"id": user, "username": format!("user{user}")},
        });
        self.push(app, json!({"message": message})).await
    }

    async fn click(&self, app: &App, user: i64, data: &str) -> Replies {
        let query = json!({
            "data": data, "from": {"id": user, "username": format!("user{user}")},
            "message": {"message_id": 5, "chat": {"id": user, "type": "private"}},
        });
        self.push(app, json!({"callback_query": query})).await
    }
}

/// 发送的正文；表单按字段拼接。
fn decoded(body: &str) -> String {
    if serde_json::from_str::<Value>(body).is_ok() {
        return body.to_owned();
    }
    let url = mp_http::Url::parse(&format!("http://form/?{body}")).unwrap();
    let fields: Vec<String> = url.query_pairs().map(|(k, v)| format!("{k}={v}")).collect();
    fields.join("\n")
}

/// 批准一名渠道成员。
async fn approve(app: &App, user: i64, role: &str, scopes: &[&str]) {
    let access = app.state.channel_authorization().unwrap();
    let members = access.members().await.unwrap();
    let member = members
        .iter()
        .find(|member| member.sender_id == user.to_string())
        .unwrap();
    let change = mp_authorization::MemberChange {
        status: "approved".into(),
        role: role.into(),
        scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
    };
    access.update(&member.id, &change, 1).await.unwrap();
}

/// 发给一名用户的全部文字。
fn to(replies: &Replies, user: i64) -> String {
    let own = replies
        .iter()
        .filter(|(target, _)| *target == user.to_string());
    own.map(|(_, text)| text.replace('\\', ""))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 回复里最近一个会话的按钮数据前缀，如 `media:0123456789ab`。
fn session(text: &str, kind: &str) -> String {
    let start = text
        .rfind(&format!("{kind}:"))
        .unwrap_or_else(|| panic!("没有按钮：{text}"));
    text[start..start + kind.len() + 13].to_owned()
}

struct Room {
    world: World,
    chat: Chat,
    app: App,
}

impl Room {
    /// 管理员以关联码绑定网页账号，普通成员申请后获准；站点上有第一集。
    async fn open(label: &str) -> Self {
        let world = World::new(label).await;
        let chat = Chat::new(&world).await;
        let app = world.boot(start()).await;
        app.admin().await;
        world.stand.publish(FIRST);
        let access = app.state.channel_authorization().unwrap();
        let code = access.create_binding(1).await.unwrap().code;
        let reply = chat.say(&app, ADMIN, &format!("绑定账号 {code}")).await;
        assert!(to(&reply, ADMIN).contains("账号已关联"), "{reply:?}");
        for table in ["message", "channelauthorization", "channelbinding"] {
            let rows = format!("SELECT string_agg(row_to_json(t)::text, ',') FROM {table} t");
            let rows = app.text(&rows).await.unwrap_or_default();
            assert!(!rows.contains(&code), "{table}：{rows}");
        }
        approve(&app, ADMIN, "admin", &[]).await;
        let reply = chat.say(&app, MEMBER, "申请使用").await;
        assert!(to(&reply, MEMBER).contains("申请已提交"), "{reply:?}");
        Self { world, chat, app }
    }

    async fn say(&self, user: i64, text: &str) -> String {
        to(&self.chat.say(&self.app, user, text).await, user)
    }

    async fn click(&self, user: i64, data: &str) -> String {
        to(&self.chat.click(&self.app, user, data).await, user)
    }

    async fn close(self) {
        // 站点密钥与 Cookie 不进入消息与各类历史；事务消息要用它们投递事件，不在此列。
        for table in [
            "message",
            "downloadhistory",
            "subscribe",
            "subscribehistory",
            "subscribeactivity",
            "searchsession",
            "transferhistory",
        ] {
            let rows = format!("SELECT string_agg(row_to_json(t)::text, ',') FROM {table} t");
            let rows = self.app.text(&rows).await.unwrap_or_default();
            assert!(
                !rows.contains(PASSKEY) && !rows.contains("cookie-000000"),
                "{table}：{rows}"
            );
        }
        self.app.stop().await;
    }
}

/// 管理员搜索资源并下载；别人的会话与过期的会话不能操作。
async fn search_and_download() {
    let room = Room::open("acceptance_chat_download").await;
    let waiting = room.say(MEMBER, "长夜列车").await;
    assert!(waiting.contains("需要管理员授权"), "{waiting}");
    approve(
        &room.app,
        MEMBER,
        "member",
        &["search", "subscribe", "download"],
    )
    .await;

    let list = room.say(ADMIN, "长夜列车").await;
    assert!(list.contains("共找到1条相关信息"), "{list}");
    let media = session(&list, "media");
    let denied = room.click(MEMBER, &format!("{media}:select:1")).await;
    assert!(!denied.contains("合成站"), "{denied}");
    let resources = room.click(ADMIN, &format!("{media}:select:1")).await;
    assert!(resources.contains("第 1 季缺失 2 集"), "{resources}");
    assert!(resources.contains("合成站"), "{resources}");
    assert!(!resources.contains(PASSKEY), "{resources}");
    room.click(MEMBER, &format!("{media}:download:1")).await;
    assert!(room.world.stand.added().is_empty(), "别人的会话");
    room.click(ADMIN, &format!("{media}:download:1")).await;
    assert_eq!(room.world.stand.added(), [FIRST]);
    let tasks = room.say(ADMIN, "/downloading").await;
    assert!(tasks.contains("共 1 个任务"), "{tasks}");

    room.app.advance(24 * 3600 + 60);
    let expired = room.click(ADMIN, &format!("{media}:download:1")).await;
    assert!(
        expired.contains("失效") || expired.contains("过期"),
        "{expired}"
    );
    assert_eq!(room.world.stand.added(), [FIRST]);

    // 整理入库之后重新整理，目标文件仍在。
    room.world.stand.finish();
    room.say(ADMIN, "/transfer").await;
    let done = "SELECT count(*) = 1 FROM transferhistory WHERE status";
    room.app.wait("整理入库", done).await;
    let id = room
        .app
        .text("SELECT max(id) FROM transferhistory")
        .await
        .unwrap();
    let redo = room.say(ADMIN, &format!("/redo {id}")).await;
    assert!(!redo.contains("失败"), "{redo}");
    room.app.wait("重新整理", done).await;
    assert_eq!(room.world.stand.episodes(), [1]);
    room.close().await;
}

/// 成员订阅归属本人，管理命令只给管理员；撤销授权立即生效。
async fn subscribe_and_manage() {
    let room = Room::open("acceptance_chat_subscribe").await;
    approve(&room.app, MEMBER, "member", &["subscribe"]).await;
    let list = room.say(MEMBER, "订阅 长夜列车").await;
    let media = session(&list, "media");
    let added = room.click(MEMBER, &format!("{media}:select:1")).await;
    assert!(added.contains("S01 已添加订阅"), "{added}");
    let owner = room
        .app
        .text("SELECT username FROM subscribe")
        .await
        .unwrap();
    assert_ne!(owner, "admin");
    for command in [
        "/subscribes",
        "/sites",
        "/downloading",
        "/version",
        "/transfer",
    ] {
        let denied = room.say(MEMBER, command).await;
        assert!(denied.contains("需要管理员授权"), "{command}：{denied}");
    }

    let sites = room.say(ADMIN, "/sites").await;
    assert!(
        sites.contains("合成站") && !sites.contains("cookie-000000"),
        "{sites}"
    );
    let button = session(&sites, "sites");
    room.click(MEMBER, &format!("{button}:disable")).await;
    room.say(MEMBER, "禁用 1").await;
    let active = "SELECT is_active FROM site WHERE id = 1";
    assert_eq!(room.app.text(active).await.as_deref(), Some("true"));
    room.say(ADMIN, "禁用 1").await;
    assert_eq!(room.app.text(active).await.as_deref(), Some("false"));
    room.say(ADMIN, "启用 1").await;
    assert_eq!(room.app.text(active).await.as_deref(), Some("true"));
    room.say(ADMIN, "退出").await;

    // 手动搜索写入队列并由队列任务执行。
    let id = room.app.text("SELECT id FROM subscribe").await.unwrap();
    let subscribes = room.say(ADMIN, "/subscribes").await;
    assert!(subscribes.contains("长夜列车"), "{subscribes}");
    room.app.advance(61);
    room.say(ADMIN, &format!("搜索 {id}")).await;
    room.app.search().await;
    assert_eq!(room.world.stand.added(), [FIRST]);
    room.say(ADMIN, &format!("删除 {id}")).await;
    assert_eq!(room.app.count("subscribe").await, 0);
    room.say(ADMIN, "退出").await;

    // 从旧配置升级的管理员没有申请时建的内部账号，只有网页账号带绑定标识，订阅记在该账号名下。
    sqlx::query(
        "DELETE FROM \"user\" WHERE account_type = 'channel' AND settings ->> 'telegram_userid' = '7'",
    )
    .execute(&room.app.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE \"user\" SET settings = '{\"telegram_userid\": \"7\"}' WHERE name = 'admin'",
    )
    .execute(&room.app.pool)
    .await
    .unwrap();
    let list = room.say(ADMIN, "订阅 长夜列车").await;
    let media = session(&list, "media");
    let added = room.click(ADMIN, &format!("{media}:select:1")).await;
    assert!(added.contains("S01 已添加订阅"), "{added}");
    let owner = room.app.text("SELECT username FROM subscribe").await;
    assert_eq!(owner.as_deref(), Some("admin"));

    for (command, reply) in [
        ("/version", "当前后端版本"),
        ("/clear_cache", "缓存清理完成！"),
        ("/redo 999", "整理记录不存在"),
    ] {
        let text = room.say(ADMIN, command).await;
        assert!(text.contains(reply), "{command}：{text}");
    }
    let access = room.app.state.channel_authorization().unwrap();
    let members = access.members().await.unwrap();
    let admin = members
        .iter()
        .find(|m| m.sender_id == ADMIN.to_string())
        .unwrap();
    let change = mp_authorization::MemberChange {
        status: "disabled".into(),
        role: "admin".into(),
        scopes: Vec::new(),
    };
    access.update(&admin.id, &change, 1).await.unwrap();
    let revoked = room.say(ADMIN, "/version").await;
    assert!(!revoked.contains("当前后端版本"), "{revoked}");
    room.close().await;
}

/// 停机时正在下载的操作做完再退出，之后的消息留给下次启动。
async fn stop_finishes_started_work() {
    let room = Room::open("acceptance_chat_stop").await;
    let list = room.say(ADMIN, "长夜列车").await;
    let media = session(&list, "media");
    room.click(ADMIN, &format!("{media}:select:1")).await;
    let gate = room.world.stand.gate("/download.php");
    let query = json!({
        "id": "cb", "data": format!("{media}:download:1"), "from": {"id": ADMIN},
        "message": {"message_id": 5, "chat": {"id": ADMIN, "type": "private"}},
    });
    let update = json!({"update_id": 9000, "callback_query": query});
    room.chat.platform.push_update(update);
    gate.arrived().await;
    let interaction = room.app.interaction.clone();
    interaction.receiver.stop().await;
    assert_eq!(
        room.chat.platform.pending_updates(),
        0,
        "已开始处理的更新向平台确认"
    );
    let late = json!({"update_id": 9001, "message": {
        "message_id": 9001, "text": "/version", "chat": {"id": ADMIN, "type": "private"}, "from": {"id": ADMIN},
    }});
    room.chat.platform.push_update(late);
    let drained = tokio::spawn(async move { interaction.drain(PATIENCE).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!drained.is_finished());
    gate.open();
    assert!(drained.await.unwrap());
    assert_eq!(room.world.stand.added(), [FIRST]);
    assert_eq!(room.chat.platform.pending_updates(), 1);
    room.close().await;
}

/// 聊天里重启：先回复再停机，平台不会重发这条命令，下次启动只通知一次重启完成。
async fn restart_from_chat() {
    let room = Room::open("acceptance_chat_restart").await;
    let denied = room.say(MEMBER, "/restart").await;
    assert!(denied.contains("需要管理员授权"), "{denied}");
    assert_eq!(room.app.restart.exit(), Exit::Stopped);

    // 收到命令后确认位置的前两次请求失败，停机时要重试到成功。
    room.chat.platform.fail("confirm", 2);
    room.chat
        .platform
        .push_update(json!({"update_id": 9000, "message": {
            "message_id": 9000, "text": "/restart", "chat": {"id": ADMIN, "type": "private"},
            "from": {"id": ADMIN, "username": "user7"},
        }}));
    tokio::time::timeout(PATIENCE, room.app.restart.requested())
        .await
        .unwrap();
    let replies = |sent: Vec<crate::platform::Sent>| {
        let sent = sent
            .into_iter()
            .map(|sent| (sent.target, decoded(&sent.text)));
        to(&sent.collect(), ADMIN)
    };
    let sent = replies(room.chat.platform.take());
    assert!(sent.contains("系统正在重启，请耐心等候！"), "{sent}");
    assert_eq!(room.chat.platform.pending_updates(), 1);
    room.app.stop().await;
    assert_eq!(room.app.restart.exit(), Exit::Restart);
    assert_eq!(room.chat.platform.pending_updates(), 0);
    assert_eq!(replies(room.chat.platform.take()), "");

    for expected in [1, 0] {
        let app = room.world.boot(start()).await;
        app.interaction.running.settle().await;
        // 再走一次收发，确认没有重新执行的命令。
        let sent = room.chat.say(&app, ADMIN, "/version").await;
        let sent = to(&sent, ADMIN);
        assert_eq!(sent.matches("系统已重启完成！").count(), expected, "{sent}");
        assert_eq!(sent.matches("当前后端版本").count(), expected + 1, "{sent}");
        assert!(!sent.contains("系统正在重启"), "{sent}");
        app.stop().await;
        assert_eq!(app.restart.exit(), Exit::Stopped);
    }
}

#[test]
fn chat_searches_and_downloads() {
    accept(search_and_download());
}

#[test]
fn chat_subscribes_and_manages() {
    accept(subscribe_and_manage());
}

#[test]
fn chat_restarts_once() {
    accept(restart_from_chat());
}

#[test]
fn stopping_finishes_started_chats() {
    accept(stop_finishes_started_work());
}
