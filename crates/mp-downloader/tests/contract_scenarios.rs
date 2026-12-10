//! 回放 `contracts/qbittorrent/scenarios.json`：用录制的应答驱动 [`Qbittorrent`]，比对发出的请求、
//! 各步结果与等待秒数。

mod common;

use std::sync::Arc;

use base64::Engine;
use common::{MockServer, RecordingSleeper, assert_result, load_contract};
use mp_downloader::qbittorrent::{AddTorrent, ClientDeps, Qbittorrent, TextOrList, TorrentContent};
use serde_json::{Map, Value, json};

fn text_or_list(value: Option<&Value>) -> Option<TextOrList> {
    value.and_then(TextOrList::from_value)
}

fn opt_str(args: &Map<String, Value>, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn opt_f64(args: &Map<String, Value>, key: &str) -> Option<f64> {
    args.get(key).and_then(Value::as_f64)
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|v| v.as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn add_request(args: &Map<String, Value>) -> AddTorrent {
    let content = match (args.get("content"), args.get("content_b64")) {
        (Some(Value::String(url)), _) => TorrentContent::Url(url.clone()),
        (_, Some(Value::String(b64))) => TorrentContent::File(
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap(),
        ),
        _ => panic!("缺少内容"),
    };
    let mut request = AddTorrent::new(content);
    for (key, value) in args {
        match key.as_str() {
            "content" | "content_b64" => {}
            "is_paused" => request.is_paused = value.clone(),
            "download_dir" => request.download_dir = value.as_str().map(str::to_owned),
            "tag" => request.tag = TextOrList::from_value(value),
            "category" => request.category = value.as_str().map(str::to_owned),
            "cookie" => request.cookie = value.as_str().map(str::to_owned),
            "ignore_category_check" => request.ignore_category_check = Some(value.clone()),
            _ => request.kwargs.push((key.clone(), value.clone())),
        }
    }
    request
}

#[allow(clippy::too_many_lines)]
async fn call(
    client: &Qbittorrent,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let ids = || text_or_list(args.get("ids"));
    let hash = || opt_str(args, "hash_string").unwrap_or_default();
    let value = match name {
        "is_inactive" => json!(client.is_inactive()),
        "reconnect" => {
            client.reconnect().await;
            Value::Null
        }
        "is_force_resume" => client.is_force_resume().clone(),
        "transfer_info" => client
            .transfer_info()
            .await
            .map_or(Value::Null, Value::Object),
        "get_speed_limit" => client
            .get_speed_limit()
            .await
            .map_or(Value::Null, |(d, u)| json!([d, u])),
        "get_content_layout" => match client.get_content_layout().await {
            Ok(value) => value.unwrap_or(Value::Null),
            Err(err) => return Err(err.class_name().to_owned()),
        },
        "get_torrents" => {
            let tags = text_or_list(args.get("tags"));
            let (torrents, error) = client
                .get_torrents(
                    ids().as_ref(),
                    opt_str(args, "status").as_deref(),
                    tags.as_ref(),
                )
                .await;
            json!([torrents, error])
        }
        "get_completed_torrents" => {
            let tags = text_or_list(args.get("tags"));
            json!(
                client
                    .get_completed_torrents(ids().as_ref(), tags.as_ref())
                    .await
            )
        }
        "get_downloading_torrents" => {
            let tags = text_or_list(args.get("tags"));
            json!(
                client
                    .get_downloading_torrents(ids().as_ref(), tags.as_ref())
                    .await
            )
        }
        "add_torrent" => {
            let (ok, ids) = client.add_torrent(add_request(args)).await;
            json!([ok, ids])
        }
        "start_torrents" => json!(client.start_torrents(&ids().unwrap()).await),
        "stop_torrents" => json!(client.stop_torrents(&ids().unwrap()).await),
        "recheck_torrents" => json!(client.recheck_torrents(&ids().unwrap()).await),
        "delete_torrents" => {
            let delete_file = args.get("delete_file").and_then(Value::as_bool);
            json!(client.delete_torrents(delete_file, &ids().unwrap()).await)
        }
        "torrents_set_force_start" => json!(client.torrents_set_force_start(&ids().unwrap()).await),
        "delete_torrents_tag" => {
            let tag = text_or_list(args.get("tag")).unwrap();
            json!(client.delete_torrents_tag(ids().as_ref(), &tag).await)
        }
        "remove_torrents_tag" => {
            let tag = text_or_list(args.get("tag")).unwrap();
            json!(client.remove_torrents_tag(&ids().unwrap(), &tag).await)
        }
        "set_torrents_tag" => {
            json!(
                client
                    .set_torrents_tag(&ids().unwrap(), &strings(args.get("tags")))
                    .await
            )
        }
        "get_files" => {
            let retry = args.get("retry").and_then(Value::as_i64).unwrap_or(1);
            let interval = opt_f64(args, "interval").unwrap_or(0.0);
            json!(
                client
                    .get_files(&opt_str(args, "tid").unwrap(), retry, interval)
                    .await
            )
        }
        "set_files" => {
            let get = |key: &str| args.get(key).cloned().unwrap_or(Value::Null);
            json!(
                client
                    .set_files(&get("torrent_hash"), &get("file_ids"), &get("priority"))
                    .await
            )
        }
        "get_trackers" => json!(client.get_trackers(&hash()).await),
        "set_torrent_category" => json!(
            client
                .set_torrent_category(&hash(), opt_str(args, "category").as_deref())
                .await
        ),
        "set_torrent_location" => json!(
            client
                .set_torrent_location(&hash(), &opt_str(args, "location").unwrap())
                .await
        ),
        "update_tracker" => {
            json!(
                client
                    .update_tracker(&hash(), &strings(args.get("tracker_list")))
                    .await
            )
        }
        "change_torrent" => json!(
            client
                .change_torrent(
                    &hash(),
                    opt_f64(args, "upload_limit"),
                    opt_f64(args, "download_limit"),
                    opt_f64(args, "ratio_limit"),
                    args.get("seeding_time_limit").and_then(Value::as_i64),
                )
                .await
        ),
        "set_speed_limit" => json!(
            client
                .set_speed_limit(
                    opt_f64(args, "download_limit"),
                    opt_f64(args, "upload_limit")
                )
                .await
        ),
        "get_torrent_id_by_tag" => {
            let tags = text_or_list(args.get("tags")).unwrap();
            json!(
                client
                    .get_torrent_id_by_tag(&tags, opt_str(args, "status").as_deref())
                    .await
            )
        }
        other => panic!("未知调用 {other}"),
    };
    Ok(value)
}

async fn run_scenario(scenario: &Value) {
    let id = scenario["id"].as_str().unwrap();
    let exchanges = scenario["exchanges"].as_array().unwrap();
    let server = MockServer::start(exchanges).await;
    let config = server.substitute(&scenario["config"]);
    let sleeper = Arc::new(RecordingSleeper::default());
    let deps = ClientDeps {
        sleeper: sleeper.clone(),
        trust_env: false,
    };
    let init = &scenario["init"];
    let client = match Qbittorrent::new(config.as_object().unwrap(), deps).await {
        Ok(client) => {
            assert_eq!(
                json!({"connected": client.is_connected()}),
                *init,
                "场景 {id} 初始化结果不一致"
            );
            Some(client)
        }
        Err(err) => {
            assert_eq!(
                json!({"raised": err.class}),
                *init,
                "场景 {id} 初始化异常不一致"
            );
            None
        }
    };
    if let Some(client) = &client {
        for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let name = step["call"].as_str().unwrap();
            let args = server.substitute(&step["args"]);
            let outcome = call(client, name, args.as_object().unwrap()).await;
            match (outcome, step.get("raised")) {
                (Ok(value), None) => {
                    assert_result(id, index, name, &server.normalize(&value), &step["result"]);
                }
                (Err(class), Some(expected)) => {
                    assert_eq!(
                        Value::String(class),
                        *expected,
                        "场景 {id} 第 {index} 步异常不一致"
                    );
                }
                (outcome, expected) => {
                    panic!(
                        "场景 {id} 第 {index} 步 {name}：期望 {expected:?}/{}，实际 {outcome:?}",
                        step["result"]
                    );
                }
            }
        }
    }
    server.assert_requests(id, exchanges);
    let sleeps: Vec<f64> = sleeper.log.lock().unwrap().clone();
    let expected: Vec<f64> = scenario["sleeps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_f64().unwrap())
        .collect();
    assert_eq!(sleeps, expected, "场景 {id} 等待不一致");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replays_client_scenarios() {
    let contract = load_contract("scenarios.json");
    let scenarios = contract["scenarios"].as_array().unwrap();
    assert_eq!(scenarios.len(), 34);
    let only = std::env::var("QB_SCENARIO").ok();
    for scenario in scenarios {
        if only.as_deref().is_some_and(|o| o != scenario["id"]) {
            continue;
        }
        run_scenario(scenario).await;
    }
}
