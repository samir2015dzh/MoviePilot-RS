//! 对照 `contracts/monitor/poller.json`：远程存储轮询的基线、增量、部分失败游标、告警与强制全量扫描。

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use common::{
    Clock, FakeFiles, FakeHistory, FakeIntake, SharedConfig, SharedSettings, assert_json, calls,
    load_contract, take,
};
use mp_monitor::dispatcher::{BoxFuture, DispatcherDeps};
use mp_monitor::snapshot::Snapshot;
use mp_monitor::{
    DirectoryMediaTypes, MemorySnapshotCache, RemotePoller, SnapshotSource, SnapshotStore,
    TransferDispatcher,
};
use serde_json::{Value, json};

/// `StorageChain.snapshot_storage` 替身：按队列应答并记录参数。
#[derive(Default)]
struct FakeSource {
    answers: Mutex<Vec<Value>>,
    calls: Mutex<Vec<Value>>,
}

impl SnapshotSource for FakeSource {
    fn snapshot_storage<'a>(
        &'a self,
        storage: &'a str,
        path: &'a Path,
        last_snapshot_time: &'a Value,
        previous: Option<&'a Snapshot>,
    ) -> BoxFuture<'a, Result<Option<Snapshot>, String>> {
        Box::pin(async move {
            let previous = previous.map(|p| {
                let mut keys: Vec<&String> = p.keys().collect();
                keys.sort();
                json!(keys)
            });
            self.calls.lock().unwrap().push(json!([
                storage,
                path.to_str().unwrap(),
                last_snapshot_time,
                previous
            ]));
            let answer = self.answers.lock().unwrap().remove(0);
            match answer {
                Value::String(s) if s.starts_with("raise:") => Err(s["raise:".len()..].to_owned()),
                Value::Null => Ok(None),
                Value::Object(map) => Ok(Some(map)),
                other => panic!("未知应答 {other}"),
            }
        })
    }
}

#[tokio::test]
async fn matches_python_poller() {
    let contract = load_contract("poller.json");
    let config = Arc::new(SharedConfig::default());
    config.set(json!([]), Value::Null);
    let settings = SharedSettings::new(&Value::Null);
    for scenario in contract["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let storage = scenario["storage"].as_str().unwrap();
        let now = scenario["now"].as_f64().unwrap();
        let cache = Arc::new(MemorySnapshotCache::new());
        let store = Arc::new(SnapshotStore::new(cache.clone(), Arc::new(move || now)));
        let intake = Arc::new(FakeIntake::default());
        let clock = Clock::new(100.0);
        let dispatcher = Arc::new(TransferDispatcher::new(
            DispatcherDeps {
                settings: settings.provider(),
                history: Arc::new(FakeHistory::default()),
                admission: intake.clone(),
                files: Arc::new(FakeFiles::new(false)),
                media_types: Arc::new(DirectoryMediaTypes::new(config.clone())),
                clock: clock.func(),
            },
            None,
        ));
        let source = Arc::new(FakeSource::default());
        let alerts = calls();
        let sink = alerts.clone();
        let poller = RemotePoller::new(
            store,
            dispatcher,
            source.clone(),
            Some(Arc::new(move |s: &str, m: &str| {
                sink.lock().unwrap().push(json!([s, m]));
            })),
        );
        let steps = scenario["steps"].as_array().unwrap();
        let results = scenario["results"].as_array().unwrap();
        for (index, (step, expected)) in steps.iter().zip(results).enumerate() {
            // 应答的条目顺序影响保存文本：用原始文本（契约整体按键排序）
            *source.answers.lock().unwrap() =
                serde_json::from_str(expected["answers_text"].as_str().unwrap()).unwrap();
            let mut result = Value::Null;
            match step["op"].as_str().unwrap() {
                "seed" => cache.insert_raw(
                    &format!("{storage}_snapshot"),
                    step["raw"].as_str().unwrap().as_bytes().to_vec(),
                ),
                "poll" => {
                    let paths: Vec<PathBuf> = step["paths"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|p| PathBuf::from(p.as_str().unwrap()))
                        .collect();
                    result = json!(poller.poll(storage, &paths).await);
                }
                "force" => {
                    let path = Path::new(step["path"].as_str().unwrap());
                    result = json!(poller.force_full_scan(storage, path).await);
                }
                other => panic!("未知操作 {other}"),
            }
            clock.advance(60.0);
            let context = format!("场景 {name} 第 {index} 步");
            let mut transfers = intake.take_calls();
            transfers.sort_by(|a, b| {
                a["fileitem"]["path"]
                    .as_str()
                    .cmp(&b["fileitem"]["path"].as_str())
            });
            let actual = json!({
                "result": result,
                "snapshots": std::mem::take(&mut *source.calls.lock().unwrap()),
                "transfers": transfers,
                "alerts": take(&alerts),
                "failures": poller.failure_count(storage),
            });
            let mut expected_rest = expected.clone();
            let fields = expected_rest.as_object_mut().unwrap();
            let expected_stored = fields.remove("stored").unwrap();
            fields.remove("answers_text");
            assert_json(&context, &actual, &expected_rest);
            let stored = cache
                .raw(&format!("{storage}_snapshot"))
                .map(|raw| String::from_utf8(raw).unwrap());
            assert_eq!(json!(stored), expected_stored, "{context} 保存的快照文本");
        }
    }
}
