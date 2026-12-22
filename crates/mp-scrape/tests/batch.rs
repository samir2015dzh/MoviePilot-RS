//! 对照 `contracts/scraping/batch.json` 回放整理批次的刮削事件聚合。
//!
//! 每个案例按步骤登记、记录、结束任务与关闭批次，比较每一步发出的事件与最后仍未发出的批次。
//! 与导出脚本相同：以 `.srt` 结尾的源文件不是媒体文件；契约中未定义的任务是批次 `B1` 中无元数据的任务。

use std::path::Path;

use mp_scrape::{BatchOutcome, BatchTask, ScrapeBatches, ScrapeEventPayload};
use mp_storage::FileItem;
use serde_json::{Value, json};

fn contract() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/scraping/batch.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("契约是 JSON")
}

fn item_json(item: &FileItem) -> Value {
    json!({
        "storage": item.storage,
        "path": item.path_str(),
        "type": item.kind,
    })
}

fn event_json(payload: &ScrapeEventPayload<String, String>) -> Value {
    json!({
        "event": "metadata.scrape",
        "data": {
            "meta": payload.meta,
            "mediainfo": payload.mediainfo,
            "fileitem": item_json(&payload.fileitem),
            "file_list": payload.file_list,
            "overwrite": payload.overwrite,
        }
    })
}

struct Task {
    batch: Option<String>,
    path: String,
    meta: Option<String>,
    media: Option<String>,
}

impl Task {
    fn view(&self) -> BatchTask<'_, String, String> {
        BatchTask {
            batch_id: self.batch.as_deref(),
            path: &self.path,
            meta: self.meta.as_ref(),
            mediainfo: self.media.as_ref(),
            // 同导出脚本：`str(path).endswith(".srt")`（区分大小写）。
            is_media_file: !self.path.as_bytes().ends_with(b".srt"),
        }
    }
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

#[test]
fn batch_contract() {
    let contract = contract();
    let cases = contract["cases"].as_array().expect("cases");
    assert_eq!(
        cases.len() as u64,
        contract["meta"]["count"].as_u64().unwrap()
    );
    let specs = contract["tasks"].as_object().expect("tasks");
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let batches: ScrapeBatches<String, String> = ScrapeBatches::new();
        let steps = case["steps"].as_array().unwrap();
        let expected_events = case["events"].as_array().unwrap();
        assert_eq!(steps.len(), expected_events.len(), "{name}");
        for (step, expected) in steps.iter().zip(expected_events) {
            let task = step.get("task").and_then(Value::as_str).map(|key| {
                specs.get(key).map_or_else(
                    || Task {
                        batch: Some("B1".to_owned()),
                        path: "/dl/unknown.mkv".to_owned(),
                        meta: None,
                        media: None,
                    },
                    |spec| Task {
                        batch: text(&spec["batch"]),
                        path: spec["path"].as_str().unwrap().to_owned(),
                        meta: text(&spec["meta"]),
                        media: text(&spec["media"]),
                    },
                )
            });
            let target = step
                .pointer("/info/target")
                .and_then(Value::as_str)
                .map(|path| FileItem {
                    storage: Some("local".to_owned()),
                    path: Some(path.into()),
                    kind: Some("dir".to_owned()),
                    ..FileItem::default()
                });
            let files: Vec<String> = step
                .pointer("/info/files")
                .and_then(Value::as_array)
                .map(|files| {
                    files
                        .iter()
                        .map(|f| f.as_str().unwrap_or_default().to_owned())
                        .collect()
                })
                .unwrap_or_default();
            let outcome = BatchOutcome {
                need_scrape: step
                    .pointer("/info/need_scrape")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                target_diritem: target.as_ref(),
                files: &files,
            };
            let events: Vec<ScrapeEventPayload<String, String>> = match step["op"].as_str().unwrap()
            {
                "register" => {
                    batches.register(&task.unwrap().view());
                    Vec::new()
                }
                "record" => {
                    batches.record(&task.unwrap().view(), &outcome);
                    Vec::new()
                }
                "finish" => batches
                    .finish(&task.unwrap().view())
                    .map(|batch| batch.events)
                    .unwrap_or_default(),
                "close" => batches
                    .close(step["batch"].as_str())
                    .map(|batch| batch.events)
                    .unwrap_or_default(),
                "send" => ScrapeBatches::direct_event(&task.unwrap().view(), &outcome)
                    .into_iter()
                    .collect(),
                other => panic!("未知步骤 {other}"),
            };
            let actual: Vec<Value> = events.iter().map(event_json).collect();
            assert_eq!(&Value::from(actual), expected, "{name}: {step}");
        }
        let mut remaining = batches.remaining();
        remaining.sort();
        assert_eq!(Value::from(remaining), case["remaining"], "{name}");
    }
}

#[test]
fn finished_batch_is_reported_once_even_without_targets() {
    let task = |path: &'static str| BatchTask::<String, String> {
        batch_id: Some("B1"),
        path,
        meta: None,
        mediainfo: None,
        is_media_file: true,
    };
    let batches: ScrapeBatches<String, String> = ScrapeBatches::new();
    batches.open("B1", true);
    batches.register(&task("/dl/a.mkv"));
    assert!(batches.close(Some("B1")).is_none());
    let finished = batches.finish(&task("/dl/a.mkv")).expect("批次结束");
    assert!(finished.notification_debounce);
    assert!(finished.events.is_empty());
    assert!(batches.finish(&task("/dl/a.mkv")).is_none());

    batches.open("B2", false);
    batches.register(&BatchTask {
        batch_id: Some("B2"),
        ..task("/dl/b.mkv")
    });
    assert_eq!(batches.discard(), ["B2"]);
    assert!(batches.remaining().is_empty());
}
