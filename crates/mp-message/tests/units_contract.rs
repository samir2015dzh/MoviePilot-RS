//! 消息通知的单元契约回放（工单 #87）。
//!
//! `contracts/message/units.json` 由 `scripts/export_message_contract.py` 调用 Python 的真实代码导出：模板渲染、发送
//! 时段、按开关路由、通知开关与网页实时消息。渠道筛选用例由 `src/channel.rs` 的测试回放。

use std::sync::Arc;

use jiff::civil::Time;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use mp_message::Message;
use mp_message::message::RouteScope;
use mp_message::route::{SettingsLookup, Switches, deliveries};
use mp_message::schedule::Schedule;
use mp_message::system::{Level, Role, SystemMessage, SystemMessages};
use mp_message::template::{RenderContext, RenderEnv, render_message};
use mp_notify::telegram::format::{MarkdownRenderer as _, NoticeMarkdown};
use mp_runtime::clock::ManualClock;
use mp_runtime::event::BoxFuture;
use mp_transfer::snapshot::{restore_media, restore_meta};
use serde_json::{Map, Value, json};

fn contract() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/message/units.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn cases<'a>(doc: &'a Value, name: &str) -> &'a [Value] {
    let cases = doc[name].as_array().unwrap();
    assert_eq!(doc["meta"][name], cases.len());
    cases
}

fn time_zone() -> TimeZone {
    TimeZone::get("Asia/Shanghai").unwrap()
}

fn now(doc: &Value) -> Timestamp {
    doc["now"].as_str().unwrap().parse().unwrap()
}

fn dump(message: &Message) -> Value {
    let mut out = message.model_dump();
    let scope = message.scope.map(RouteScope::as_str);
    out.insert("scope".into(), json!(scope));
    Value::Object(out)
}

#[test]
fn templates_match_python() {
    let doc = contract();
    let env = RenderEnv {
        now: now(&doc),
        tz: time_zone(),
        hostname: doc["hostname"].as_str().unwrap().to_owned(),
    };
    for case in cases(&doc, "renders") {
        let given = &case["context"];
        let object = |name: &str| given[name].as_object().cloned();
        let context = RenderContext {
            meta: object("meta").map(|meta| restore_meta(Some(&meta), None).unwrap()),
            media: object("media").map(|media| restore_media(Some(&media)).unwrap()),
            torrent: object("torrent"),
            transfer: object("transfer"),
            episodes: given["episodes"].as_array().cloned(),
            extra: object("extra").unwrap_or_default(),
        };
        let mut message = Message::from_map(case["message"].as_object().unwrap()).unwrap();
        render_message(&mut message, &case["templates"], &context, &env);
        assert_eq!(dump(&message), case["result"], "{}", case["name"]);
    }
}

#[test]
fn schedules_match_python() {
    let doc = contract();
    for case in cases(&doc, "schedules") {
        let schedule = Schedule::parse(&case["config"]);
        let allowed: Vec<Value> = doc["schedule_minutes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|minutes| {
                let seconds = minutes.as_i64().unwrap() * 60 + 59;
                schedule.allows(Time::midnight() + SignedDuration::from_secs(seconds))
            })
            .cloned()
            .collect();
        assert_eq!(json!(allowed), case["allowed"], "{}", case["config"]);
    }
}

/// 契约里的用户绑定，记录查询过的用户名。
struct Users<'a> {
    users: &'a Map<String, Value>,
    lookups: std::sync::Mutex<Vec<String>>,
}

impl SettingsLookup for Users<'_> {
    fn settings<'a>(
        &'a self,
        username: &'a str,
    ) -> BoxFuture<'a, Result<Option<Map<String, Value>>, String>> {
        self.lookups.lock().unwrap().push(username.to_owned());
        let found = self.users.get(username).and_then(Value::as_object).cloned();
        Box::pin(async move { Ok(found) })
    }
}

#[tokio::test]
async fn routes_match_python() {
    let doc = contract();
    for case in cases(&doc, "routes") {
        let name = format!("{} {}", case["switches"], case["message"]);
        let mut fields = case["message"].as_object().unwrap().clone();
        // 服务在路由前清掉内部占位用户。
        if fields.get("userid") == Some(&json!(" System ")) {
            fields.insert("userid".into(), Value::Null);
        }
        let message = Message::from_map(&fields).unwrap();
        let switches = Switches::parse(&case["switches"]);
        let users = Users {
            users: doc["users"].as_object().unwrap(),
            lookups: std::sync::Mutex::default(),
        };
        let action = switches.route_action(&message);
        let routed = deliveries(&message, action, "admin", &users).await.unwrap();
        let mut wanted = case["deliveries"].as_array().unwrap().clone();
        let mut lookups = case["lookups"].as_array().unwrap().clone();
        if message.username == "admin" && wanted.len() == 2 {
            // 有意差异：管理员已经收到时，不再把同一条消息按用户名发给自己。
            assert_eq!(wanted[0]["message"]["scope"], "admin", "{name}");
            wanted.pop();
            lookups.pop();
        }
        let actual: Vec<Value> = routed
            .iter()
            .map(|item| json!({"message": dump(&item.message), "immediately": item.immediately}))
            .collect();
        assert_eq!(actual, wanted, "{name}");
        assert_eq!(
            json!(*users.lookups.lock().unwrap()),
            json!(lookups),
            "{name}"
        );
    }
}

#[test]
fn switches_match_python() {
    let doc = contract();
    for case in cases(&doc, "switches") {
        let switches = Switches::parse(&case["config"]);
        for (mtype, action) in case["actions"].as_object().unwrap() {
            assert_eq!(switches.action(mtype), action, "{} {mtype}", case["config"]);
        }
        assert_eq!(json!(switches.public_types()), case["public_types"]);
    }
}

#[test]
fn system_messages_match_python() {
    let doc = contract();
    for case in cases(&doc, "systems") {
        let clock = Arc::new(ManualClock::new(now(&doc)));
        let queue = SystemMessages::new(clock.clone(), time_zone());
        for put in case["puts"].as_array().unwrap() {
            clock.advance(SignedDuration::from_secs(put["advance"].as_i64().unwrap()));
            let options = &put["options"];
            let text = |name: &str| options[name].as_str().map(str::to_owned);
            let role = match options["role"].as_str() {
                None => Role::Plugin,
                Some("system") => Role::System,
                // 其他来源在 Python 里直接忽略，这里由类型排除。
                Some(_) => continue,
            };
            let level = text("level").map(|level| {
                [Level::Info, Level::Success, Level::Warning, Level::Error]
                    .into_iter()
                    .find(|item| item.as_str() == level)
                    .unwrap()
            });
            queue.put(SystemMessage {
                message: put["message"].clone(),
                role,
                title: text("title"),
                note: options["note"].clone(),
                mtype: text("mtype"),
                level,
            });
        }
        assert_eq!(json!(queue.drain()), case["drained"], "{}", case["name"]);
        assert!(queue.drain().is_empty());
    }
}

/// Telegram 正文的转换：通知会用到的写法与 Python 的 `telegramify_markdown` 一致；已转换的文字再转换一次不会多出转义。
#[test]
fn telegram_text_matches_python() {
    let doc = contract();
    for case in cases(&doc, "markdown") {
        let result = NoticeMarkdown.standardize(case["text"].as_str().unwrap());
        assert_eq!(json!(result), case["result"], "{}", case["text"]);
    }
    let title = NoticeMarkdown.standardize("a.b (1)");
    assert_eq!(NoticeMarkdown.standardize(&title), title);
}
