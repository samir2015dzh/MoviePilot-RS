//! 回放 `contracts/download_submit/module.json`（工单 #55）：真实 [`QbittorrentModule`] 的 `download` 与
//! `confirm_pending_download` 对按录制顺序应答的模拟 `WebUI` 发请求，逐个比对请求（方法、路径、查询、录制的
//! 请求头、请求体）、每步结果、临时标签与等待秒数。
//!
//! 任务添加成功之后才读取内容布局失败的场景有意不同，见 [`layout_failure_keeps_the_added_task`]。

mod common;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine;
use common::{
    MockServer, RecordingSleeper, assert_result, files_after, is_file_list, priority_change,
    with_priority_read_back,
};
use mp_downloader::qbittorrent::{
    ClientDeps, DownloadContent, ModuleDeps, PendingCheckRequest, QbittorrentModule,
    SelectionContext, SubmitRequest,
};
use mp_meta::{ParseOptions, ParseOptionsInput};
use mp_torrent::domain::{ConfirmedSelection, EpisodeSelection};
use serde_json::{Map, Value, json};

fn load() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/download_submit/module.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("读取 {} 失败：{e}", path.display()));
    serde_json::from_str(&text).expect("契约 JSON")
}

fn opt_string(args: &Map<String, Value>, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn int_set(value: Option<&Value>) -> Option<BTreeSet<i64>> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|v| v.as_i64().unwrap()).collect())
}

fn selection(args: &Map<String, Value>) -> SelectionContext {
    let episode_selection = args
        .get("episode_selection")
        .filter(|v| !v.is_null())
        .map(|raw| EpisodeSelection {
            season: raw["season"].as_i64().unwrap(),
            source_season: raw.get("source_season").and_then(Value::as_i64),
            episode_map: raw["episode_map"]
                .as_array()
                .unwrap()
                .iter()
                .map(|pair| (pair[0].as_i64().unwrap(), pair[1].as_i64().unwrap()))
                .collect(),
        });
    let confirmed_selection = args
        .get("confirmed_selection")
        .and_then(Value::as_object)
        .map(|map| ConfirmedSelection {
            downloaders: map
                .iter()
                .map(|(name, ids)| {
                    (
                        name.clone(),
                        ids.as_array()
                            .unwrap()
                            .iter()
                            .map(|v| v.as_u64().unwrap())
                            .collect(),
                    )
                })
                .collect(),
        });
    SelectionContext {
        episodes: int_set(args.get("episodes")),
        custom_words: opt_string(args, "custom_words"),
        episode_selection,
        confirmed_selection,
        user_specified: args
            .get("user_specified")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

async fn call(module: &QbittorrentModule, name: &str, args: &Map<String, Value>) -> Value {
    match name {
        "download" => {
            let content = if let Some(b64) = args.get("content_b64").and_then(Value::as_str) {
                DownloadContent::Bytes(
                    base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .unwrap(),
                )
            } else if let Some(path) = args.get("content_path").and_then(Value::as_str) {
                DownloadContent::Path(PathBuf::from(path))
            } else {
                DownloadContent::Text(opt_string(args, "content").unwrap())
            };
            let mut request =
                SubmitRequest::new(content, opt_string(args, "download_dir").unwrap());
            request.cookie = opt_string(args, "cookie");
            request.category = opt_string(args, "category");
            request.label = opt_string(args, "label");
            request.downloader = opt_string(args, "downloader");
            request.selection = selection(args);
            match module.download(&request).await {
                None => Value::Null,
                Some(r) => json!([r.downloader, r.hash, r.layout, r.message]),
            }
        }
        "confirm_pending_download" => {
            let request = PendingCheckRequest {
                hashes: args["hashes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_owned())
                    .collect(),
                downloader: opt_string(args, "downloader"),
                selection: selection(args),
            };
            json!(module.confirm_pending_download(&request).await)
        }
        other => panic!("未知调用 {other}"),
    }
}

async fn run_scenario(scenario: &Value) {
    let id = scenario["id"].as_str().unwrap();
    let exchanges = scenario["exchanges"].as_array().unwrap();
    let server = MockServer::start(exchanges).await;
    let configs = server.substitute(&scenario["configs"]);
    let tag = scenario["torrent_tag"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let media_exts: Vec<String> = scenario["media_extensions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    let generated = Arc::new(Mutex::new(Vec::<String>::new()));
    let sleeper = Arc::new(RecordingSleeper::default());
    let module = QbittorrentModule::new(ModuleDeps {
        config_reader: Arc::new(move || configs.clone()),
        torrent_tag: Arc::new(move || tag.clone()),
        meta_options: ParseOptions::from_input(ParseOptionsInput {
            media_exts: Some(media_exts),
            ..ParseOptionsInput::default()
        }),
        client: ClientDeps {
            sleeper: sleeper.clone(),
            trust_env: false,
        },
        random_string: {
            let generated = Arc::clone(&generated);
            Arc::new(move |length| {
                let mut list = generated.lock().unwrap();
                let tag: String = format!("MPTAG{:05}", list.len() + 1)
                    .chars()
                    .take(length)
                    .collect();
                list.push(tag.clone());
                tag
            })
        },
    });
    module.init_module().await.unwrap();
    for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
        let name = step["call"].as_str().unwrap();
        let args = server.substitute(&step["args"]);
        let value = call(&module, name, args.as_object().unwrap()).await;
        let expected = step.get("result").cloned().unwrap_or(Value::Null);
        assert_result(id, index, name, &server.normalize(&value), &expected);
    }
    server.assert_requests(id, exchanges);
    assert_eq!(
        json!(*generated.lock().unwrap()),
        scenario["tags"],
        "场景 {id} 临时标签不一致"
    );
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
async fn replays_submit_scenarios() {
    let contract = load();
    let scenarios = contract["scenarios"].as_array().unwrap();
    assert_eq!(scenarios.len(), 111);
    let mut failures = Vec::new();
    for scenario in scenarios {
        let id = scenario["id"].as_str().unwrap().to_owned();
        if id.ends_with("layout_error") {
            continue;
        }
        let handle = tokio::spawn({
            let mut scenario = scenario.clone();
            scenario["exchanges"] = json!(with_priority_read_back(
                scenario["exchanges"].as_array().unwrap()
            ));
            async move { run_scenario(&scenario).await }
        });
        if let Err(err) = handle.await {
            let message = err
                .into_panic()
                .downcast::<String>()
                .map_or_else(|_| "未知错误".to_owned(), |m| *m);
            failures.push(format!("{id}: {message}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} 个场景不一致：\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// Python 在任务已经添加后读不到内容布局就抛出，调用方当作没有添加，下一轮再下载一份；这里按默认布局继续，
/// 照常返回任务哈希。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn layout_failure_keeps_the_added_task() {
    let contract = load();
    let scenarios = contract["scenarios"].as_array().unwrap();
    for version in ["v4", "v50", "v52"] {
        let id = format!("{version}/pending_layout_error");
        let mut scenario = scenarios
            .iter()
            .find(|s| s["id"] == json!(id))
            .unwrap()
            .clone();
        assert!(scenario["steps"][0].get("result").is_none(), "{id}");
        let hash = scenario["steps"][0]["args"]["hashes"][0].clone();
        scenario["steps"][0]["result"] = json!({
            "status": "confirmed", "downloader": "qb", "download_hash": hash,
            "layout": null, "message": "添加下载成功",
        });
        scenario["exchanges"] = json!(with_priority_read_back(
            scenario["exchanges"].as_array().unwrap()
        ));
        run_scenario(&scenario).await;
    }
}

/// 下载器受理设置后过一会儿才生效：等到确认为止；目标文件原本没选中时再选上，并同样回读确认。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waits_until_file_priorities_take_effect() {
    let contract = load();
    let scenarios = contract["scenarios"].as_array().unwrap();
    let find = |id: &str| scenarios.iter().find(|s| s["id"] == json!(id)).unwrap();
    for version in ["v4", "v50", "v52"] {
        let recorded = find(&format!("{version}/new_select_episode"));
        let exchanges = recorded["exchanges"].as_array().unwrap();
        let at = exchanges.iter().position(is_file_list).unwrap();
        let (unwanted, _) = priority_change(&exchanges[at + 1]).unwrap();
        let (wanted, _) = priority_change(&exchanges[at + 2]).unwrap();
        let before = files_after(&exchanges[at], &wanted, 0);
        let cancelled = files_after(&before, &unwanted, 0);

        let mut scenario = recorded.clone();
        scenario["id"] = json!(format!("{version}/delayed_priorities"));
        let mut steps = exchanges[..at].to_vec();
        steps.extend([
            before.clone(),
            exchanges[at + 1].clone(),
            before.clone(),
            cancelled.clone(),
            exchanges[at + 2].clone(),
            cancelled.clone(),
            files_after(&cancelled, &wanted, 1),
        ]);
        steps.extend_from_slice(&exchanges[at + 3..]);
        scenario["exchanges"] = json!(steps);
        let interval = json!(1.0);
        for _ in 0..2 {
            scenario["sleeps"]
                .as_array_mut()
                .unwrap()
                .push(interval.clone());
        }
        run_scenario(&scenario).await;

        // 一直没生效：不启动，按选集失败移除本次新增的任务。
        let failed = find(&format!("{version}/new_select_priority_failed"));
        let tail = failed["exchanges"].as_array().unwrap();
        let after = tail
            .iter()
            .position(|e| priority_change(e).is_some())
            .unwrap()
            + 1;
        let mut scenario = failed.clone();
        scenario["id"] = json!(format!("{version}/priorities_never_confirmed"));
        let mut steps = exchanges[..=at + 1].to_vec();
        steps.extend(std::iter::repeat_n(before.clone(), 5));
        steps.extend_from_slice(&tail[after..]);
        scenario["exchanges"] = json!(steps);
        for _ in 0..4 {
            scenario["sleeps"]
                .as_array_mut()
                .unwrap()
                .push(interval.clone());
        }
        let message = failed["steps"][0]["result"][3]
            .as_str()
            .unwrap()
            .replace("文件优先级设置未确认", "取消不需要的文件优先级未确认");
        scenario["steps"][0]["result"][3] = json!(message);
        run_scenario(&scenario).await;
    }
}
