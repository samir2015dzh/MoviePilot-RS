//! 微信 `ClawBot` 契约回放：iLink 客户端、登录状态与入站解析。

#![allow(clippy::too_many_lines)]

mod common;

use std::sync::{Arc, Mutex};

use base64::Engine as _;
use common::{FakeHooks, Mock};
use mp_notify::cards::{MediaCard, TorrentCard};
use mp_notify::clawbot::bot::{MemoryStateStore, WechatClawBot};
use mp_notify::clawbot::ilink::{self, ILinkClient};
use mp_notify::clawbot::parse::{ClawBotReplier, MessageDedup, parse_message};
use mp_notify::runtime::BoxFuture;
use serde_json::{Value, json};

fn s(step: &Value, key: &str) -> Option<String> {
    common::opt_str(step, key)
}

fn pair((ok, message): (bool, Value)) -> Value {
    json!([ok, message])
}

struct Ctx {
    hooks: Arc<FakeHooks>,
    store: Arc<MemoryStateStore>,
    base: String,
    bot: Option<WechatClawBot>,
}

async fn claw_step(ctx: &mut Ctx, step: &Value, tmp: &std::path::Path) -> Value {
    let op = step["op"].as_str().unwrap();
    let env = common::env(ctx.hooks.clone());
    let value = match op {
        "new" => {
            let config = step["config"].as_object().unwrap().clone();
            let bot = WechatClawBot::new(
                &config,
                Some("clawbot-test"),
                Some("claw-identity"),
                env,
                ctx.store.clone(),
            )
            .with_cdn_base_url(&format!("{}/c2c", ctx.base));
            ctx.bot = Some(bot);
            Value::Null
        }
        "advance_time" => {
            ctx.hooks.advance(step["seconds"].as_f64().unwrap());
            Value::Null
        }
        "get_qrcode" => {
            ILinkClient::new(env, Some(&ctx.base), 20)
                .get_qrcode()
                .await
        }
        "get_qrcode_status" => {
            ILinkClient::new(env, Some(&ctx.base), 20)
                .get_qrcode_status(step["qrcode"].as_str().unwrap())
                .await
        }
        _ => {
            let bot = ctx.bot.as_ref().expect("client");
            match op {
                "set_state" => {
                    bot.set_state(step["state"].as_object().unwrap().clone());
                    Value::Null
                }
                "get_state" => json!(bot.get_state()),
                "send_msg" => json!(
                    bot.send_msg(
                        s(step, "title").as_deref(),
                        s(step, "text").as_deref(),
                        s(step, "image").as_deref(),
                        s(step, "userid").as_deref(),
                        s(step, "link").as_deref(),
                        step.get("native_image")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    )
                    .await
                ),
                "send_text_direct" => json!(
                    bot.build_client()
                        .send_text(
                            step["to_user"].as_str().unwrap(),
                            step["text"].as_str().unwrap(),
                            None
                        )
                        .await
                ),
                "send_file" | "send_file_missing" => {
                    let path = if op == "send_file" {
                        let file = &step["file"];
                        let path = tmp.join(file["name"].as_str().unwrap());
                        let content = base64::engine::general_purpose::STANDARD
                            .decode(file["content_b64"].as_str().unwrap())
                            .unwrap();
                        std::fs::write(&path, content).unwrap();
                        path.to_str().unwrap().to_owned()
                    } else {
                        s(step, "path").unwrap()
                    };
                    json!(
                        bot.send_file(
                            &path,
                            s(step, "file_name").as_deref(),
                            s(step, "title").as_deref(),
                            s(step, "text").as_deref(),
                            s(step, "userid").as_deref(),
                        )
                        .await
                    )
                }
                "send_medias_msg" => {
                    let medias: Vec<MediaCard> =
                        serde_json::from_value(step["medias"].clone()).unwrap();
                    json!(
                        bot.send_medias_msg(&medias, s(step, "userid").as_deref())
                            .await
                    )
                }
                "send_torrents_msg" => {
                    let torrents: Vec<TorrentCard> =
                        serde_json::from_value(step["torrents"].clone()).unwrap();
                    json!(
                        bot.send_torrents_msg(
                            &torrents,
                            s(step, "userid").as_deref(),
                            s(step, "title").as_deref(),
                            s(step, "link").as_deref(),
                        )
                        .await
                    )
                }
                "refresh_qrcode" => bot.refresh_qrcode().await,
                "get_status" => {
                    let refresh = step
                        .get("refresh_remote")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let auto = step
                        .get("auto_generate_qrcode")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    bot.get_status(refresh, auto).await
                }
                "logout" => bot.logout(),
                "test_connection" => pair(bot.test_connection().await),
                "poll_once" => {
                    let (messages, sync_buf, result) = bot.poll_updates().await;
                    json!({
                        "messages": messages.iter().map(ilink::IncomingItem::to_message_payload).collect::<Vec<_>>(),
                        "sync_buf": sync_buf,
                        "result": result,
                    })
                }
                "download_image_to_data_url" | "download_media_bytes" => {
                    let reference = match &step["ref"] {
                        Value::String(r) => r.clone(),
                        spec => ilink::encode_ref_payload(
                            spec["kind"].as_str().unwrap(),
                            &spec["payload"],
                        ),
                    };
                    if op == "download_image_to_data_url" {
                        bot.download_image_to_data_url(&reference)
                            .await
                            .map_or(Value::Null, Value::String)
                    } else {
                        bot.download_media_bytes(&reference)
                            .await
                            .map_or(Value::Null, |b| common::bytes_value(&b))
                    }
                }
                "remember" => {
                    bot.remember_target(
                        step["user_id"].as_str().unwrap(),
                        s(step, "username").as_deref(),
                        s(step, "context_token").as_deref(),
                    );
                    Value::Null
                }
                "known_targets" => Value::Array(bot.known_targets()),
                other => panic!("未知操作 {other}"),
            }
        }
    };
    common::result(value)
}

#[tokio::test]
async fn clawbot_client_contract() {
    let doc = common::load("wechatclawbot/client.json");
    let mock = Mock::start().await;
    let tmp = common::temp_dir("clawbot");
    let tmp_str = tmp.to_str().unwrap().to_owned();
    for scenario in common::scenarios(&doc) {
        let name = scenario["name"].as_str().unwrap().to_owned();
        let (logs, _guard) = common::capture_logs();
        let mut ctx = Ctx {
            hooks: FakeHooks::new(),
            store: Arc::new(MemoryStateStore::default()),
            base: mock.base.clone(),
            bot: None,
        };
        mock.push_responses(
            common::denormalize(&scenario["responses"], &mock.base, &tmp_str)
                .as_array()
                .unwrap(),
        );
        let mut outcomes = Vec::new();
        for step in scenario["steps"].as_array().unwrap() {
            let step = common::denormalize(step, &mock.base, &tmp_str);
            let outcome = claw_step(&mut ctx, &step, &tmp).await;
            outcomes.push(common::normalize(&outcome, &mock.base, &tmp_str));
        }
        assert_eq!(
            Value::Array(outcomes),
            scenario["outcomes"],
            "场景 {name} 结果不一致"
        );
        common::compare_requests(
            &name,
            scenario["requests"].as_array().unwrap(),
            &mock.requests(),
        );
        assert_eq!(
            Value::Array(ctx.hooks.take_sleeps()),
            scenario["sleeps"],
            "场景 {name} 等待不一致"
        );
        let actual_logs: Vec<Value> = logs
            .take()
            .iter()
            .map(|l| common::normalize(l, &mock.base, &tmp_str))
            .collect();
        common::compare_logs(&name, &scenario["logs"], &actual_logs);
        assert_eq!(mock.unused(), 0, "场景 {name} 有未用的响应");
    }
}

#[derive(Default)]
struct Recorder(Mutex<Vec<Value>>);

impl ClawBotReplier for Recorder {
    fn send_msg<'a>(&'a self, title: &'a str, userid: &'a str) -> BoxFuture<'a, ()> {
        self.0
            .lock()
            .unwrap()
            .push(json!({"title": title, "userid": userid}));
        Box::pin(async {})
    }
}

#[tokio::test]
async fn clawbot_parse_contract() {
    let doc = common::load("wechatclawbot/parse.json");
    for scenario in common::scenarios(&doc) {
        let name = scenario["name"].as_str().unwrap().to_owned();
        let (logs, _guard) = common::capture_logs();
        let hooks = FakeHooks::new();
        let dedup = MessageDedup::default();
        let recorder = Recorder::default();
        let mut outcomes = Vec::new();
        for step in scenario["steps"].as_array().unwrap() {
            let config = step["config"].as_object().unwrap();
            let outcome = match parse_message(
                "clawbot-test",
                config,
                step["body"].as_str().unwrap(),
                &dedup,
                hooks.as_ref(),
                Some(&recorder),
            )
            .await
            {
                Ok(message) => common::result(message.map_or(Value::Null, |m| m.to_value())),
                Err(e) => common::raises("AttributeError", &e),
            };
            outcomes.push(outcome);
        }
        assert_eq!(
            Value::Array(outcomes),
            scenario["outcomes"],
            "场景 {name} 结果不一致"
        );
        common::compare_logs(&name, &scenario["logs"], &logs.take());
        let replies = recorder.0.lock().unwrap().clone();
        assert_eq!(
            Value::Array(replies),
            scenario.get("replies").cloned().unwrap_or(json!([])),
            "场景 {name} 回复不一致"
        );
    }
}
