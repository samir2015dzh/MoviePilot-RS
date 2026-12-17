//! 对照 `contracts/monitor/dispatcher.json`：事件分发、去重、蓝光折叠、历史查重闸与失败重试队列。

mod common;

use std::path::Path;
use std::sync::Arc;

use common::{
    Clock, FakeFiles, FakeHistory, FakeIntake, SharedConfig, SharedSettings, assert_json, calls,
    load_contract, opt_str, pending_rows, take,
};
use mp_monitor::dispatcher::{DispatcherDeps, FileVersion};
use mp_monitor::{DirectoryMediaTypes, TransferDispatcher};
use serde_json::{Value, json};

fn version(step: &Value) -> FileVersion {
    FileVersion {
        size: step["size"].as_i64(),
        modify_time: step["mtime"].as_f64(),
        fileid: opt_str(&step["fileid"]),
    }
}

fn indexed(step: &Value, index: u64) -> String {
    format!("{}{index}.mkv", step["prefix"].as_str().unwrap())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn matches_python_dispatcher() {
    let contract = load_contract("dispatcher.json");
    let config = Arc::new(SharedConfig::default());
    config.set(contract["directories"].clone(), Value::Null);
    let settings = SharedSettings::new(&Value::Null);
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        settings.reset(scenario.get("settings").unwrap_or(&Value::Null));
        let history = Arc::new(FakeHistory::default());
        let intake = Arc::new(FakeIntake::default());
        let files = Arc::new(FakeFiles::new(false));
        let abandoned = calls();
        let sink = abandoned.clone();
        let clock = Clock::new(5000.0);
        let dispatcher = TransferDispatcher::new(
            DispatcherDeps {
                settings: settings.provider(),
                history: history.clone(),
                admission: intake.clone(),
                files: files.clone(),
                media_types: Arc::new(DirectoryMediaTypes::new(config.clone())),
                clock: clock.func(),
            },
            Some(Arc::new(move |storage: &str, path: &Path, reason: &str| {
                sink.lock()
                    .unwrap()
                    .push(json!([storage, path.to_str().unwrap(), reason]));
            })),
        );
        let steps = scenario["steps"].as_array().unwrap();
        let results = scenario["results"].as_array().unwrap();
        assert_eq!(steps.len(), results.len());
        for (index, (step, expected)) in steps.iter().zip(results).enumerate() {
            let storage = step["storage"].as_str().unwrap_or_default();
            let path = step["path"].as_str().map(Path::new);
            let mut result = Value::Null;
            match step["op"].as_str().unwrap() {
                "handle" => {
                    result = json!(
                        dispatcher
                            .handle_file(storage, path.unwrap(), version(step))
                            .await
                    );
                }
                "handle_many" => {
                    let mut count = 0;
                    for _ in 0..step["count"].as_u64().unwrap() {
                        let one = FileVersion {
                            size: Some(1),
                            ..FileVersion::default()
                        };
                        count +=
                            usize::from(dispatcher.handle_file(storage, path.unwrap(), one).await);
                    }
                    result = json!(count);
                }
                "handle_range" => {
                    let mut count = 0;
                    for i in 0..step["count"].as_u64().unwrap() {
                        let one = FileVersion {
                            size: Some(1),
                            ..FileVersion::default()
                        };
                        let target = indexed(step, i);
                        count += usize::from(
                            dispatcher
                                .handle_file(storage, Path::new(&target), one)
                                .await,
                        );
                    }
                    result = json!(count);
                }
                "unreadable" => dispatcher.register_unreadable(storage, path.unwrap()),
                "unreadable_many" => {
                    for _ in 0..step["count"].as_u64().unwrap() {
                        dispatcher.register_unreadable(storage, path.unwrap());
                    }
                }
                "unreadable_range" => {
                    for i in 0..step["count"].as_u64().unwrap() {
                        dispatcher.register_unreadable(storage, Path::new(&indexed(step, i)));
                    }
                }
                "retry" => dispatcher.retry_pending().await,
                "clear" => dispatcher.clear_pending(),
                "advance" => clock.advance(step["seconds"].as_f64().unwrap()),
                "script" => {
                    if let Some(queue) = step.get("history") {
                        *history.queue.lock().unwrap() = queue.as_array().unwrap().clone();
                    }
                    if let Some(queue) = step.get("transfer") {
                        *intake.queue.lock().unwrap() = queue
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|v| v.as_str().unwrap().to_owned())
                            .collect();
                    }
                    if let Some(table) = step.get("suffix") {
                        *files.suffix_table.lock().unwrap() = table.as_object().unwrap().clone();
                    }
                    if let Some(table) = step.get("stat") {
                        *files.stat_table.lock().unwrap() = table.as_object().unwrap().clone();
                    }
                }
                other => panic!("未知操作 {other}"),
            }
            let pending = pending_rows(&dispatcher, None);
            let actual = json!({
                "result": result,
                "history": history.take_calls(),
                "transfers": intake.take_calls(),
                "fs": files.take_calls(),
                "abandoned": take(&abandoned),
                "pending_count": pending.len(),
                "pending": if pending.len() <= 20 { json!(pending) } else { Value::Null },
            });
            assert_json(
                &format!("场景 {name} 第 {index} 步 {step}"),
                &actual,
                expected,
            );
        }
    }
}
