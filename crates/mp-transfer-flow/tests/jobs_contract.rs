//! 整理作业视图契约回放（`contracts/transfer_workflow/jobs.json`）：按 Python `JobManager` 的操作序列逐步
//! 驱动 [`JobView`]，比对每步的返回值、`/transfer/queue/page` 投影窗口、任务总数、未完成数与种子 hash。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

mod common;

use std::sync::{Arc, Mutex};

use common::{assert_json_eq, contract, media_from_spec};
use mp_meta::{MetaInfo, ParseOptions, ParseOptionsInput, parse_metainfo_path};
use mp_recognize::MediaInfo;
use mp_storage::FileItem;
use mp_transfer_flow::files::path_text;
use mp_transfer_flow::jobs::{JobTaskRef, JobView};
use serde_json::{Value, json};

fn fileitem(spec: &Value) -> FileItem {
    let text = |key: &str| spec[key].as_str().map(Into::into);
    FileItem {
        storage: spec["storage"].as_str().map(str::to_owned),
        kind: spec["type"].as_str().map(str::to_owned),
        path: text("path"),
        name: text("name"),
        basename: text("basename"),
        extension: text("extension"),
        size: spec["size"].as_i64(),
        ..FileItem::default()
    }
}

/// 一步操作涉及的任务（文件项、元数据与识别结果）。
struct Task {
    fileitem: FileItem,
    meta: Option<MetaInfo>,
    media: Option<MediaInfo>,
    downloader: Option<String>,
    download_hash: Option<String>,
}

impl Task {
    fn as_ref(&self) -> JobTaskRef<'_> {
        JobTaskRef {
            fileitem: &self.fileitem,
            meta: self.meta.as_ref(),
            media: self.media.as_ref(),
            downloader: self.downloader.as_deref(),
            download_hash: self.download_hash.as_deref(),
            username: None,
            download_path: None,
        }
    }
}

fn page(view: &JobView, page: i64, count: i64) -> Value {
    let (items, total) = view.list_jobs_page(page, count).unwrap();
    json!({"items": items, "total": total})
}

#[test]
#[allow(clippy::too_many_lines)]
fn job_view_matches_python() {
    let doc = contract("jobs.json");
    let options = ParseOptions::from_input(ParseOptionsInput {
        media_exts: Some(vec![".mkv".into()]),
        ..ParseOptionsInput::default()
    });
    let clock = Arc::new(Mutex::new(1000.0_f64));
    let view = {
        let clock = Arc::clone(&clock);
        JobView::with_clock(Arc::new(move || *clock.lock().unwrap()))
    };
    let task = |op: &Value| -> Task {
        let spec = &doc["tasks"][op["task"].as_str().unwrap()];
        let item = fileitem(&spec["fileitem"]);
        let meta = spec["meta"]
            .as_bool()
            .unwrap()
            .then(|| parse_metainfo_path(path_text(&item).as_deref().unwrap(), None, &options));
        Task {
            meta,
            media: op["media"]
                .as_str()
                .and_then(|key| media_from_spec(&doc["media"][key])),
            downloader: spec["downloader"].as_str().map(str::to_owned),
            download_hash: spec["download_hash"].as_str().map(str::to_owned),
            fileitem: item,
        }
    };
    for (index, step) in doc["steps"].as_array().unwrap().iter().enumerate() {
        let kind = step["op"].as_str().unwrap();
        let result = match kind {
            "add" => json!(view.add_task(
                &task(step).as_ref(),
                step["state"].as_str().unwrap_or("waiting")
            )),
            "migrate" => json!(view.migrate_task(&task(step).as_ref())),
            "running" => {
                view.running_task(&task(step).as_ref());
                Value::Null
            }
            "finish" => {
                view.finish_task(&task(step).as_ref());
                Value::Null
            }
            "fail" => {
                view.fail_task(&task(step).as_ref());
                Value::Null
            }
            "fail_unfinished" => {
                view.fail_unfinished_task(&task(step).fileitem);
                Value::Null
            }
            "start_execution" => {
                view.start_execution(&task(step).fileitem);
                Value::Null
            }
            "finish_execution" => {
                view.finish_execution(&task(step).fileitem);
                Value::Null
            }
            "advance" => {
                *clock.lock().unwrap() += step["seconds"].as_f64().unwrap();
                Value::Null
            }
            "expire" => Value::Array(
                view.expire_stale_running_tasks(step["timeout"].as_i64().unwrap())
                    .into_iter()
                    .map(|(item, seconds)| json!([path_text(&item), seconds]))
                    .collect(),
            ),
            "is_finished" => json!(view.is_finished(&task(step).as_ref())),
            "try_remove_job" => {
                view.try_remove_job(&task(step).as_ref());
                Value::Null
            }
            "is_torrent_done" => json!(view.is_torrent_done(step["hash"].as_str().unwrap())),
            "remove" => {
                let finished_only = step["finished_only"].as_bool().unwrap_or(false);
                view.remove_task(&task(step).fileitem, finished_only)
                    .map_or(Value::Null, |removed| {
                        json!({"path": path_text(&removed.fileitem), "state": removed.state})
                    })
            }
            "page" => page(
                &view,
                step["page"].as_i64().unwrap(),
                step["count"].as_i64().unwrap(),
            ),
            other => panic!("未知作业操作：{other}"),
        };
        let hashes: Vec<String> = view.torrent_hashes().into_iter().flatten().collect();
        let actual = json!({
            "result": result,
            "view": page(&view, 1, 100),
            "total": view.total(),
            "pending_total": view.pending_total(),
            "torrent_hashes": hashes,
        });
        let expected = json!({
            "result": step["result"],
            "view": step["view"],
            "total": step["total"],
            "pending_total": step["pending_total"],
            "torrent_hashes": step["torrent_hashes"],
        });
        assert_json_eq(&actual, &expected, &format!("第 {index} 步 {kind}"));
    }
}
