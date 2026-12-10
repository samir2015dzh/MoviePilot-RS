//! Telegram 契约回放：Bot API 客户端与入站解析。

#![allow(clippy::too_many_lines)]

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use common::{FakeHooks, Mock};
use mp_notify::cards::{MediaCard, TorrentCard};
use mp_notify::image::ImageFetcher;
use mp_notify::runtime::BoxFuture;
use mp_notify::telegram::client::{MessageForwarder, SendMsg, Telegram, TelegramDeps};
use mp_notify::telegram::format::MarkdownRenderer;
use mp_notify::telegram::parse::{TelegramReplier, parse_message};
use serde_json::{Value, json};

/// 由契约 `markdown` 表驱动的 `standardize`（telegramify-markdown 尚未迁移）。
struct TableMarkdown(HashMap<String, String>);

impl MarkdownRenderer for TableMarkdown {
    fn standardize(&self, text: &str) -> String {
        self.0
            .get(text)
            .cloned()
            .unwrap_or_else(|| panic!("契约 markdown 表中没有输入 {text:?}"))
    }
}

/// 场景 `images` 映射的海报下载。
struct FakeImages(HashMap<String, Vec<u8>>);

impl ImageFetcher for FakeImages {
    fn fetch_image<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Option<Vec<u8>>> {
        let found = self.0.get(url).cloned();
        Box::pin(async move { found })
    }
}

#[derive(Default)]
struct Forwarded(Mutex<Vec<Value>>);

impl MessageForwarder for Forwarded {
    fn forward(&self, payload: Value) -> bool {
        self.0.lock().unwrap().push(payload);
        true
    }
}

fn s(step: &Value, key: &str) -> Option<String> {
    common::opt_str(step, key)
}

fn opt_bool(value: Option<bool>) -> Value {
    value.map_or(Value::Null, Value::Bool)
}

fn opt_value(value: Option<Value>) -> Value {
    value.unwrap_or(Value::Null)
}

fn send_msg_args(step: &Value) -> SendMsg {
    let flag = |key: &str| step.get(key).and_then(Value::as_bool);
    SendMsg {
        title: s(step, "title"),
        text: s(step, "text"),
        image: s(step, "image"),
        userid: s(step, "userid"),
        link: s(step, "link"),
        buttons: step.get("buttons").cloned().filter(|v| !v.is_null()),
        force_reply: flag("force_reply").unwrap_or(false),
        original_message_id: step.get("original_message_id").and_then(Value::as_i64),
        original_chat_id: s(step, "original_chat_id"),
        disable_web_page_preview: flag("disable_web_page_preview"),
        parse_mode: s(step, "parse_mode"),
        rich_message: None,
        private_delivery: flag("private_delivery").unwrap_or(false),
        wait_for_rate_limit: flag("wait_for_rate_limit").unwrap_or(true),
    }
}

async fn telegram_step(
    client: &mut Option<Telegram>,
    step: &Value,
    hooks: &Arc<FakeHooks>,
    deps: &TelegramDeps,
    tmp: &std::path::Path,
) -> Value {
    let op = step["op"].as_str().unwrap();
    if op == "new" {
        let config = step["config"].as_object().unwrap().clone();
        *client = Some(Telegram::new(&config, common::env(hooks.clone()), deps.clone()).await);
        return common::result(Value::Null);
    }
    let c = client.as_ref().expect("client");
    let value = match op {
        "bot_username" => c.bot_username().map_or(Value::Null, |u| json!(u)),
        "send_msg" => opt_value(c.send_msg(&send_msg_args(step)).await),
        "send_medias_msg" => {
            let medias: Vec<MediaCard> = serde_json::from_value(step["medias"].clone()).unwrap();
            opt_value(
                c.send_medias_msg(
                    &medias,
                    s(step, "userid").as_deref(),
                    s(step, "title").as_deref(),
                    s(step, "link").as_deref(),
                    step.get("buttons"),
                    step.get("original_message_id").and_then(Value::as_i64),
                    s(step, "original_chat_id").as_deref(),
                    s(step, "parse_mode").as_deref(),
                )
                .await,
            )
        }
        "send_torrents_msg" => {
            let torrents: Vec<TorrentCard> =
                serde_json::from_value(step["torrents"].clone()).unwrap();
            opt_value(
                c.send_torrents_msg(
                    &torrents,
                    s(step, "userid").as_deref(),
                    s(step, "title").as_deref(),
                    s(step, "link").as_deref(),
                    step.get("buttons"),
                    step.get("original_message_id").and_then(Value::as_i64),
                    s(step, "original_chat_id").as_deref(),
                    s(step, "parse_mode").as_deref(),
                )
                .await,
            )
        }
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
            opt_value(
                c.send_file(
                    &path,
                    s(step, "userid").as_deref(),
                    s(step, "title").as_deref(),
                    s(step, "text").as_deref(),
                    s(step, "file_name").as_deref(),
                    s(step, "original_chat_id").as_deref(),
                    s(step, "parse_mode").as_deref(),
                    step.get("buttons"),
                    false,
                )
                .await,
            )
        }
        "send_image" => opt_value(
            c.send_image(
                step["image"].as_str().unwrap(),
                s(step, "title").as_deref(),
                s(step, "text").as_deref(),
                s(step, "userid").as_deref(),
                s(step, "original_chat_id").as_deref(),
                s(step, "parse_mode").as_deref(),
                step.get("buttons"),
                false,
                true,
            )
            .await,
        ),
        "answer_callback_query" => opt_bool(
            c.answer_callback_query(
                &step["callback_query_id"],
                s(step, "text").as_deref(),
                step.get("show_alert")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            )
            .await,
        ),
        "register_commands" => match c
            .register_commands(step["commands"].as_object().unwrap())
            .await
        {
            Ok(()) => Value::Null,
            Err(e) => return common::raises(e.type_name(), &e.to_string()),
        },
        "delete_commands" => match c.delete_commands().await {
            Ok(()) => Value::Null,
            Err(e) => return common::raises(e.type_name(), &e.to_string()),
        },
        "delete_msg" => opt_bool(
            c.delete_msg(
                step["message_id"].as_i64().unwrap(),
                step.get("chat_id"),
                true,
            )
            .await,
        ),
        "download_file" => c
            .download_file(step["file_id"].as_str().unwrap())
            .await
            .map_or(Value::Null, |b| common::bytes_value(&b)),
        "handle_update" => match c.handle_update(&step["update"]).await {
            Ok(()) => Value::Null,
            Err(e) => return common::raises(e.type_name(), &e.to_string()),
        },
        "get_updates" => match c
            .bot()
            .unwrap()
            .get_updates(step["offset"].as_i64(), step["timeout"].as_u64().unwrap())
            .await
        {
            Ok(v) => v,
            Err(e) => return common::raises(e.type_name(), &e.to_string()),
        },
        other => panic!("未知操作 {other}"),
    };
    common::result(value)
}

fn markdown_table(doc: &Value) -> Arc<TableMarkdown> {
    let table = doc["markdown"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["input"].as_str().unwrap().to_owned(),
                e["output"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    Arc::new(TableMarkdown(table))
}

#[tokio::test]
async fn telegram_client_contract() {
    let doc = common::load("telegram/client.json");
    let markdown = markdown_table(&doc);
    let mock = Mock::start().await;
    let tmp = common::temp_dir("telegram");
    let tmp_str = tmp.to_str().unwrap().to_owned();
    for scenario in common::scenarios(&doc) {
        let name = scenario["name"].as_str().unwrap().to_owned();
        let (logs, _guard) = common::capture_logs();
        let hooks = FakeHooks::new();
        mock.push_responses(
            common::denormalize(&scenario["responses"], &mock.base, &tmp_str)
                .as_array()
                .unwrap(),
        );
        let images = scenario
            .get("images")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(v.as_str().unwrap())
                            .unwrap();
                        (k.clone(), bytes)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let forwarded = Arc::new(Forwarded::default());
        let deps = TelegramDeps {
            images: Arc::new(FakeImages(images)),
            markdown: markdown.clone(),
            forwarder: Some(forwarded.clone()),
        };
        let mut client = None;
        let mut outcomes = Vec::new();
        for step in scenario["steps"].as_array().unwrap() {
            let step = common::denormalize(step, &mock.base, &tmp_str);
            let outcome = telegram_step(&mut client, &step, &hooks, &deps, &tmp).await;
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
            Value::Array(hooks.take_sleeps()),
            scenario["sleeps"],
            "场景 {name} 等待不一致"
        );
        let actual_logs: Vec<Value> = logs
            .take()
            .iter()
            .map(|l| common::normalize(l, &mock.base, &tmp_str))
            .collect();
        common::compare_logs(&name, &scenario["logs"], &actual_logs);
        let forwarded = forwarded.0.lock().unwrap().clone();
        assert_eq!(
            Value::Array(forwarded),
            scenario.get("forwarded").cloned().unwrap_or(json!([])),
            "场景 {name} 转发不一致"
        );
        assert_eq!(mock.unused(), 0, "场景 {name} 有未用的响应");
    }
}

#[derive(Default)]
struct Recorder {
    bot_username: Option<String>,
    replies: Mutex<Vec<Value>>,
}

impl TelegramReplier for Recorder {
    fn bot_username(&self) -> Option<String> {
        self.bot_username.clone()
    }

    fn send_msg<'a>(&'a self, title: &'a str, userid: &'a Value) -> BoxFuture<'a, ()> {
        self.replies
            .lock()
            .unwrap()
            .push(json!({"title": title, "userid": userid}));
        Box::pin(async {})
    }

    fn answer_callback_query<'a>(
        &'a self,
        callback_query_id: &'a Value,
        text: &'a str,
        show_alert: bool,
    ) -> BoxFuture<'a, ()> {
        self.replies
            .lock()
            .unwrap()
            .push(json!({"answer_callback_query": {
                "callback_query_id": callback_query_id,
                "text": text,
                "show_alert": show_alert,
            }}));
        Box::pin(async {})
    }
}

#[tokio::test]
async fn telegram_parse_contract() {
    let doc = common::load("telegram/parse.json");
    for scenario in common::scenarios(&doc) {
        let name = scenario["name"].as_str().unwrap().to_owned();
        let (logs, _guard) = common::capture_logs();
        let mut replies = Vec::new();
        let mut outcomes = Vec::new();
        for step in scenario["steps"].as_array().unwrap() {
            let recorder = Recorder {
                bot_username: s(step, "bot_username"),
                ..Recorder::default()
            };
            let config = step["config"].as_object().unwrap();
            let outcome = match parse_message(
                "telegram-test",
                config,
                step["body"].as_str().unwrap(),
                &recorder,
            )
            .await
            {
                Ok(message) => common::result(message.map_or(Value::Null, |m| m.to_value())),
                Err(e) => common::raises("AttributeError", &e),
            };
            outcomes.push(outcome);
            replies.extend(recorder.replies.lock().unwrap().drain(..));
        }
        assert_eq!(
            Value::Array(outcomes),
            scenario["outcomes"],
            "场景 {name} 结果不一致"
        );
        common::compare_logs(&name, &scenario["logs"], &logs.take());
        assert_eq!(
            Value::Array(replies),
            scenario.get("replies").cloned().unwrap_or(json!([])),
            "场景 {name} 回复不一致"
        );
    }
}
