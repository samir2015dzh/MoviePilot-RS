//! 企业微信契约回放：加解密向量、应用客户端与回调解析。

#![allow(clippy::too_many_lines)]

mod common;

use std::sync::Arc;

use base64::Engine as _;
use common::{FakeHooks, Mock};
use mp_notify::cards::{MediaCard, TorrentCard};
use mp_notify::runtime::BoxFuture;
use mp_notify::wechat::app::WeChat;
use mp_notify::wechat::crypto::{self, WxBizMsgCrypt};
use mp_notify::wechat::parse::{WechatReplier, parse_message};
use serde_json::{Value, json};

fn crypt_value(result: Result<(i32, Option<Vec<u8>>), crypto::UnicodeDecodeError>) -> Value {
    match result {
        Ok((code, value)) => {
            let value = value.map_or(Value::Null, |bytes| {
                match String::from_utf8(bytes.clone()) {
                    Ok(text) => Value::String(text),
                    Err(_) => common::bytes_value(&bytes),
                }
            });
            json!({"code": code, "value": value})
        }
        Err(e) => json!({"raises": "UnicodeDecodeError", "message": e.0}),
    }
}

fn pick(entry: &Value, keys: &[&str]) -> Value {
    let mut out = serde_json::Map::new();
    for key in keys {
        if let Some(v) = entry.get(*key) {
            out.insert((*key).to_owned(), v.clone());
        }
    }
    Value::Object(out)
}

#[test]
fn crypto_vectors() {
    let doc = common::load("wechat/crypto.json");
    let key = &doc["key"];
    let token = key["token"].as_str();
    let aes = key["encoding_aes_key"].as_str();
    let receive = key["receive_id"].as_str();
    for case in doc["sha1"].as_array().unwrap() {
        let args: Vec<Option<&str>> = case["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(Value::as_str)
            .collect();
        let (code, value) = crypto::sha1_signature(args[0], args[1], args[2], args[3]);
        assert_eq!(
            json!({"code": code, "value": value}),
            pick(case, &["code", "value"]),
            "sha1 {case}"
        );
    }
    for case in doc["pkcs7"].as_array().unwrap() {
        let length = usize::try_from(case["length"].as_u64().unwrap()).unwrap();
        let encoded = base64::engine::general_purpose::STANDARD
            .encode(crypto::pkcs7_encode(&vec![b'a'; length]));
        assert_eq!(
            encoded,
            case["encoded_b64"].as_str().unwrap(),
            "pkcs7 {length}"
        );
    }
    let crypt = WxBizMsgCrypt::new(token, aes, receive).unwrap();
    for case in doc["encrypt"].as_array().unwrap() {
        let (code, value) = crypt.encrypt_msg(
            case["message"].as_str().unwrap(),
            case["nonce"].as_str().unwrap(),
            case["timestamp"].as_str().unwrap(),
            case["random_prefix"].as_str().unwrap().as_bytes(),
        );
        assert_eq!(
            json!({"code": code, "value": value}),
            pick(case, &["code", "value"]),
            "encrypt {}",
            case["name"]
        );
    }
    for case in doc["decrypt"].as_array().unwrap() {
        let crypt = WxBizMsgCrypt::new(token, aes, case["receive_id"].as_str()).unwrap();
        let outcome = crypt_value(crypt.decrypt_msg(
            case["post_data"].as_str().unwrap(),
            case["msg_signature"].as_str().unwrap(),
            case["timestamp"].as_str().unwrap(),
            case["nonce"].as_str().unwrap(),
        ));
        assert_eq!(
            outcome,
            pick(case, &["code", "value", "raises", "message"]),
            "decrypt {}",
            case["name"]
        );
    }
    for case in doc["verify_url"].as_array().unwrap() {
        let outcome = crypt_value(crypt.verify_url(
            case["msg_signature"].as_str().unwrap(),
            case["timestamp"].as_str().unwrap(),
            case["nonce"].as_str().unwrap(),
            case["echostr"].as_str().unwrap(),
        ));
        assert_eq!(
            outcome,
            pick(case, &["code", "value", "raises", "message"]),
            "verify {}",
            case["name"]
        );
    }
    for case in doc["invalid_keys"].as_array().unwrap() {
        let valid = WxBizMsgCrypt::new(token, case["key"].as_str(), receive).is_ok();
        assert_eq!(
            valid,
            case["valid"].as_bool().unwrap(),
            "key {}",
            case["key"]
        );
    }
}

fn s(step: &Value, key: &str) -> Option<String> {
    common::opt_str(step, key)
}

fn opt_bool(value: Option<bool>) -> Value {
    value.map_or(Value::Null, Value::Bool)
}

async fn wechat_step(
    client: &mut Option<WeChat>,
    step: &Value,
    hooks: &Arc<FakeHooks>,
    tmp: &std::path::Path,
) -> Value {
    let op = step["op"].as_str().unwrap();
    match op {
        "new" => {
            let config = step["config"].as_object().unwrap().clone();
            match WeChat::new(&config, common::env(hooks.clone())).await {
                Ok(c) => {
                    *client = Some(c);
                    common::result(Value::Null)
                }
                Err(e) => common::raises(e.type_name(), &e.to_string()),
            }
        }
        "advance_clock" => {
            hooks.advance(step["seconds"].as_f64().unwrap());
            common::result(Value::Null)
        }
        _ => {
            let c = client.as_ref().expect("client");
            let value = match op {
                "send_msg" => opt_bool(
                    c.send_msg(
                        s(step, "title").as_deref(),
                        s(step, "text").as_deref(),
                        s(step, "image").as_deref(),
                        s(step, "userid").as_deref(),
                        s(step, "link").as_deref(),
                        step.get("native_image")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    )
                    .await,
                ),
                "send_medias_msg" => {
                    let medias: Vec<MediaCard> =
                        serde_json::from_value(step["medias"].clone()).unwrap();
                    opt_bool(
                        c.send_medias_msg(&medias, s(step, "userid").as_deref())
                            .await,
                    )
                }
                "send_torrents_msg" => {
                    let torrents: Vec<TorrentCard> =
                        serde_json::from_value(step["torrents"].clone()).unwrap();
                    opt_bool(
                        c.send_torrents_msg(
                            &torrents,
                            s(step, "userid").as_deref(),
                            s(step, "title").as_deref(),
                            s(step, "link").as_deref(),
                        )
                        .await,
                    )
                }
                "send_file" => {
                    let file = &step["file"];
                    let path = tmp.join(file["name"].as_str().unwrap());
                    let content = base64::engine::general_purpose::STANDARD
                        .decode(file["content_b64"].as_str().unwrap())
                        .unwrap();
                    std::fs::write(&path, content).unwrap();
                    opt_bool(
                        c.send_file(
                            path.to_str().unwrap(),
                            s(step, "file_name").as_deref(),
                            s(step, "title").as_deref(),
                            s(step, "text").as_deref(),
                            s(step, "userid").as_deref(),
                        )
                        .await,
                    )
                }
                "download_media_to_data_url" => {
                    match c
                        .download_media_to_data_url(step["media_id"].as_str().unwrap())
                        .await
                    {
                        Ok(v) => v.map_or(Value::Null, Value::String),
                        Err(e) => return common::raises(e.type_name(), &e.to_string()),
                    }
                }
                "download_media_bytes" => match c
                    .download_media_bytes(step["media_id"].as_str().unwrap())
                    .await
                {
                    Ok(v) => v.map_or(Value::Null, |b| common::bytes_value(&b)),
                    Err(e) => return common::raises(e.type_name(), &e.to_string()),
                },
                "create_menus" => {
                    c.create_menus(step["commands"].as_object().unwrap()).await;
                    Value::Null
                }
                "delete_menus" => {
                    c.delete_menus().await;
                    Value::Null
                }
                "get_state" => match c.get_state().await {
                    Ok(v) => Value::Bool(v),
                    Err(e) => return common::raises(e.type_name(), &e.to_string()),
                },
                other => panic!("未知操作 {other}"),
            };
            common::result(value)
        }
    }
}

#[tokio::test]
async fn wechat_client_contract() {
    let doc = common::load("wechat/client.json");
    let mock = Mock::start().await;
    let tmp = common::temp_dir("wechat");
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
        let mut client = None;
        let mut outcomes = Vec::new();
        for step in scenario["steps"].as_array().unwrap() {
            let step = common::denormalize(step, &mock.base, &tmp_str);
            let outcome = wechat_step(&mut client, &step, &hooks, &tmp).await;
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
        assert_eq!(mock.unused(), 0, "场景 {name} 有未用的响应");
    }
}

#[derive(Default)]
struct Recorder(std::sync::Mutex<Vec<Value>>);

impl WechatReplier for Recorder {
    fn reply<'a>(&'a self, title: &'a str, userid: &'a str) -> BoxFuture<'a, ()> {
        self.0
            .lock()
            .unwrap()
            .push(json!({"title": title, "userid": userid}));
        Box::pin(async {})
    }
}

#[tokio::test]
async fn wechat_parse_contract() {
    let doc = common::load("wechat/parse.json");
    for scenario in common::scenarios(&doc) {
        let name = scenario["name"].as_str().unwrap().to_owned();
        let (logs, _guard) = common::capture_logs();
        let recorder = Recorder::default();
        let mut outcomes = Vec::new();
        for step in scenario["steps"].as_array().unwrap() {
            let config = step["config"].as_object().unwrap();
            let args = step["args"].as_object().cloned().unwrap_or_default();
            let message = parse_message(
                "wechat-test",
                config,
                step["body"].as_str().unwrap_or_default(),
                &args,
                Some(&recorder),
            )
            .await;
            outcomes.push(common::result(
                message.map_or(Value::Null, |m| m.to_value()),
            ));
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
