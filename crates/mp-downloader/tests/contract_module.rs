//! 回放 `contracts/qbittorrent/module.json`：按系统配置初始化 [`QbittorrentModule`]，比对任务投影、
//! 路径映射、默认实例路由与发出的请求。

mod common;

use std::sync::Arc;

use common::{MockServer, RecordingSleeper, assert_result, load_contract};
use mp_downloader::qbittorrent::{
    ClientDeps, ModuleDeps, QbittorrentModule, TextOrList, UpdateTorrent,
};
use mp_meta::ParseOptions;
use serde_json::{Map, Value, json};

fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn strings(value: Option<&Value>) -> Option<Vec<String>> {
    value.and_then(Value::as_array).map(|items| {
        items
            .iter()
            .map(|v| v.as_str().unwrap_or_default().to_owned())
            .collect()
    })
}

async fn call(module: &QbittorrentModule, name: &str, args: &Map<String, Value>) -> Value {
    let downloader = opt_str(args, "downloader");
    let hashs = args.get("hashs").and_then(TextOrList::from_value);
    let hash = opt_str(args, "hash_string").unwrap_or_default();
    match name {
        "list_torrents" => json!(
            module
                .list_torrents(
                    opt_str(args, "status"),
                    hashs.as_ref(),
                    downloader,
                    args.get("include_all_tags")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )
                .await
        ),
        "torrent_files" => json!(
            module
                .torrent_files(opt_str(args, "tid").unwrap(), downloader)
                .await
        ),
        "downloader_info" => json!(module.downloader_info(downloader).await),
        "remove_torrents" => json!(
            module
                .remove_torrents(
                    hashs.as_ref().unwrap(),
                    args.get("delete_file")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    downloader
                )
                .await
        ),
        "set_torrents_tag" => json!(
            module
                .set_torrents_tag(
                    hashs.as_ref().unwrap(),
                    &strings(args.get("tags")).unwrap(),
                    downloader
                )
                .await
        ),
        "start_torrents" => json!(
            module
                .start_torrents(hashs.as_ref().unwrap(), downloader)
                .await
        ),
        "stop_torrents" => json!(
            module
                .stop_torrents(hashs.as_ref().unwrap(), downloader)
                .await
        ),
        "update_torrent" => {
            let update = UpdateTorrent {
                download_limit: args.get("download_limit").and_then(Value::as_f64),
                upload_limit: args.get("upload_limit").and_then(Value::as_f64),
                tracker_list: strings(args.get("tracker_list")),
                save_path: opt_str(args, "save_path").map(str::to_owned),
                category: opt_str(args, "category").map(str::to_owned),
                ratio_limit: args.get("ratio_limit").and_then(Value::as_f64),
                seeding_time_limit: args.get("seeding_time_limit").and_then(Value::as_i64),
            };
            json!(module.update_torrent(hash, downloader, &update).await)
        }
        "get_torrent_trackers" => match module.get_torrent_trackers(hash, downloader).await {
            None => Value::Null,
            Some(items) => Value::Object(
                items
                    .into_iter()
                    .map(|(name, trackers)| (name.unwrap_or_default(), json!(trackers)))
                    .collect(),
            ),
        },
        "transfer_completed" => {
            module
                .transfer_completed(opt_str(args, "hashs").unwrap(), downloader)
                .await;
            Value::Null
        }
        "test" => json!(module.test().await),
        other => panic!("未知调用 {other}"),
    }
}

async fn run_scenario(scenario: &Value) {
    let id = scenario["id"].as_str().unwrap();
    let exchanges = scenario["exchanges"].as_array().unwrap();
    let server = MockServer::start(exchanges).await;
    let configs = server.substitute(&scenario["configs"]);
    let tag = scenario["settings"]
        .get("TORRENT_TAG")
        .and_then(Value::as_str)
        .unwrap_or("MOVIEPILOT")
        .to_owned();
    let sleeper = Arc::new(RecordingSleeper::default());
    let module = QbittorrentModule::new(ModuleDeps {
        config_reader: Arc::new(move || configs.clone()),
        torrent_tag: Arc::new(move || tag.clone()),
        meta_options: ParseOptions::default_shared(),
        client: ClientDeps {
            sleeper: sleeper.clone(),
            trust_env: false,
        },
        random_string: mp_downloader::qbittorrent::default_random_string(),
    });
    module.init_module().await.unwrap();
    let names: Vec<Value> = module
        .get_instances()
        .into_iter()
        .map(|(name, _)| json!(name))
        .collect();
    assert_eq!(
        json!({"instances": names}),
        scenario["init"],
        "场景 {id} 实例不一致"
    );
    for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
        let name = step["call"].as_str().unwrap();
        let args = server.substitute(&step["args"]);
        let value = call(&module, name, args.as_object().unwrap()).await;
        assert_result(id, index, name, &server.normalize(&value), &step["result"]);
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
async fn replays_module_scenarios() {
    let contract = load_contract("module.json");
    let scenarios = contract["scenarios"].as_array().unwrap();
    assert_eq!(scenarios.len(), 4);
    for scenario in scenarios {
        run_scenario(scenario).await;
    }
}
