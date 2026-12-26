//! 回放 `contracts/transfer_followup/notifications.json`：失败阶段标签与文案、失败通知渲染、按钮与回调、
//! 失败消息、失败自动入队判断、失败通知快照、分组键、成功通知合并与通知聚合器。

#![allow(clippy::too_many_lines)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mp_history::recovery::ReplanRequest;
use mp_history::retry::clamp_max_failed_retries;
use mp_runtime::event::BoxFuture;
use mp_transfer::error::TransferResult;
use mp_transfer_followup::aggregator::{
    DebounceLoop, LoopTask, NOTIFICATION_DEBOUNCE_SECONDS, NotificationCallback, TimerHandle,
    TransferNotificationAggregator,
};
use mp_transfer_followup::aiqueue::EnqueueResult;
use mp_transfer_followup::error::AiQueueResult;
use mp_transfer_followup::execution::{ExecutionSnapshot, ReplanOutcome, TransferExecutionPort};
use mp_transfer_followup::feedback::{
    FailureFacts, FailureFile, FailureMedia, FailureMessageOptions, TransferFailureNotification,
    build_failure_notification, format_transfer_failure_message,
    render_transfer_failure_notification, transfer_failure_stage_label,
};
use mp_transfer_followup::notifications::{
    AiQueueEnqueue, FileRef, GroupTask, MediaIdentity, TakeoverRequest,
    TransferSuccessNotification, build_failed_transfer_buttons, build_failure_message,
    build_transfer_failure_group_key, build_transfer_success_group_key,
    maybe_take_over_failed_transfer, merge_success_notifications, parse_failed_transfer_callback,
};
use serde_json::{Map, Value, json};

const HISTORY_URL: &str = "https://mp/history";

fn fixture() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/transfer_followup/notifications.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("读取契约")).expect("解析契约")
}

/// 保持键顺序的紧凑文本比较。
fn same(actual: &Value, expected: &Value, context: &str) {
    assert_eq!(
        serde_json::to_string(actual).unwrap(),
        serde_json::to_string(expected).unwrap(),
        "{context}"
    );
}

/// Python `str(value)`（字符串、整数）；`None` 保持为空。
fn text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

fn field(case: &Value, key: &str) -> Option<String> {
    case.get(key).and_then(text)
}

fn int(case: &Value, key: &str) -> Option<i64> {
    case.get(key).and_then(Value::as_i64)
}

fn flag(case: &Value, key: &str) -> bool {
    case.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn notification(value: &Value) -> TransferFailureNotification {
    TransferFailureNotification {
        media_title: field(value, "media_title").unwrap_or_default(),
        season_episode: field(value, "season_episode").unwrap_or_default(),
        reason: field(value, "reason").unwrap_or_default(),
        history_id: int(value, "history_id"),
        image: field(value, "image"),
        username: field(value, "username"),
        manual_identity: flag(value, "manual_identity"),
        task_id: field(value, "task_id"),
        source_path: field(value, "source_path"),
        target_path: field(value, "target_path"),
        failure_stage: field(value, "failure_stage"),
        recovery_action: field(value, "recovery_action"),
        retry_count: int(value, "retry_count"),
        max_retries: int(value, "max_retries"),
        auto_paused: flag(value, "auto_paused"),
        cleanup_status: field(value, "cleanup_status"),
        cleanup_error: field(value, "cleanup_error"),
    }
}

fn notifications(value: &Value) -> Vec<TransferFailureNotification> {
    value.as_array().unwrap().iter().map(notification).collect()
}

/// 按钮用例的队列状态：仓储缺失或读取失败时视为未入队。
fn queue_buttons(case: &Value, history_id: Option<i64>) -> Option<Value> {
    let repository = case
        .get("repository")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let status = field(case, "status").filter(|s| repository && s != "error");
    build_failed_transfer_buttons(history_id, status.as_deref(), flag(case, "enabled"))
}

#[test]
fn labels_and_failure_messages() {
    let doc = fixture();
    for case in doc["labels"].as_array().unwrap() {
        let label = transfer_failure_stage_label(case["stage"].as_str());
        assert_eq!(label, case["label"].as_str().unwrap(), "{case}");
    }
    for case in doc["format_message"].as_array().unwrap() {
        let options = FailureMessageOptions {
            stage: field(case, "stage"),
            action: field(case, "action"),
            source_path: field(case, "source_path"),
            target_path: field(case, "target_path"),
            retry_count: int(case, "retry_count"),
            max_retries: int(case, "max_retries"),
            auto_paused: flag(case, "auto_paused"),
        };
        let message = format_transfer_failure_message(field(case, "error").as_deref(), &options);
        assert_eq!(message, case["text"].as_str().unwrap(), "{case}");
    }
}

#[test]
fn render_and_failure_message() {
    let doc = fixture();
    for case in doc["render"].as_array().unwrap() {
        let (title, text) =
            render_transfer_failure_notification(&notifications(&case["notifications"]));
        assert_eq!(title, case["title"].as_str().unwrap(), "{case}");
        assert_eq!(text, case["text"].as_str().unwrap(), "{case}");
    }
    for case in doc["failure_messages"].as_array().unwrap() {
        let group = notifications(&case["notifications"]);
        let buttons = queue_buttons(&case["queue"], group[0].history_id);
        let message = build_failure_message(&group, buttons, Some(HISTORY_URL)).unwrap();
        same(
            &Value::Object(message.to_map()),
            &case["message"],
            &case.to_string(),
        );
    }
}

#[test]
fn buttons_and_callbacks() {
    let doc = fixture();
    for case in doc["buttons"].as_array().unwrap() {
        let buttons = queue_buttons(case, int(case, "history_id"));
        same(
            &buttons.unwrap_or(Value::Null),
            &case["buttons"],
            &case.to_string(),
        );
    }
    for case in doc["callbacks"].as_array().unwrap() {
        let parsed = parse_failed_transfer_callback(case["data"].as_str().unwrap())
            .map_or(Value::Null, |(action, id)| json!([action.as_str(), id]));
        same(&parsed, &case["parsed"], &case.to_string());
    }
}

struct StubPort {
    snapshot: Option<ExecutionSnapshot>,
    reads: Mutex<Vec<String>>,
}

impl TransferExecutionPort for StubPort {
    fn get_snapshot<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFuture<'a, TransferResult<Option<ExecutionSnapshot>>> {
        self.reads.lock().unwrap().push(task_id.to_owned());
        let snapshot = self.snapshot.clone();
        Box::pin(async move { Ok(snapshot) })
    }

    fn grant_manual_identity_authorization<'a>(
        &'a self,
        _history_id: i32,
        _task_id: &'a str,
        _settlement_revision: i32,
    ) -> BoxFuture<'a, TransferResult<bool>> {
        unreachable!("失败接管不登记授权")
    }

    fn request_replan<'a>(
        &'a self,
        _request: &'a ReplanRequest,
        _raw_max_failed_retries: i64,
    ) -> BoxFuture<'a, TransferResult<ReplanOutcome>> {
        unreachable!("失败接管不重新规划")
    }
}

#[derive(Default)]
struct RecordingQueue(Mutex<Vec<Value>>);

impl AiQueueEnqueue for RecordingQueue {
    fn enqueue<'a>(
        &'a self,
        history_id: i64,
        origin: &'a str,
    ) -> BoxFuture<'a, AiQueueResult<EnqueueResult>> {
        self.0
            .lock()
            .unwrap()
            .push(json!({"history_id": history_id, "origin": origin}));
        Box::pin(async move {
            Ok(EnqueueResult {
                item: None,
                queued: true,
                created: true,
                message: "ok".into(),
            })
        })
    }
}

fn snapshot(value: &Value) -> Option<ExecutionSnapshot> {
    let value = value.as_object()?;
    Some(stub_snapshot(
        "task",
        value["state"].as_str().unwrap(),
        value["terminal_history_id"]
            .as_i64()
            .map(|id| i32::try_from(id).unwrap()),
        i32::try_from(value["retry_count"].as_i64().unwrap()).unwrap(),
        value["steps"].as_array().unwrap().clone(),
    ))
}

#[tokio::test]
async fn takeover_decisions() {
    let doc = fixture();
    for case in doc["takeover"].as_array().unwrap() {
        let port = StubPort {
            snapshot: case.get("snapshot").and_then(snapshot),
            reads: Mutex::new(Vec::new()),
        };
        let queue = RecordingQueue::default();
        let service: Option<&dyn AiQueueEnqueue> =
            if case.get("service").and_then(Value::as_bool).unwrap_or(true) {
                Some(&queue)
            } else {
                None
            };
        let request = TakeoverRequest {
            history_id: 5,
            task_id: field(case, "task_id"),
            error: field(case, "error").unwrap_or_default(),
            failure_stage: field(case, "failure_stage"),
            retry_count: int(case, "retry_count").unwrap(),
        };
        let max = clamp_max_failed_retries(int(case, "max").unwrap());
        maybe_take_over_failed_transfer(&request, flag(case, "enabled"), max, &port, service)
            .await
            .unwrap();
        let reads = port.reads.lock().unwrap().clone();
        same(&json!(reads), &case["snapshot_reads"], &case.to_string());
        let enqueued = queue.0.lock().unwrap().clone();
        same(
            &Value::Array(enqueued),
            &case["enqueued"],
            &case.to_string(),
        );
    }
}

#[test]
fn failure_notification_snapshots() {
    let doc = fixture();
    for case in doc["failure_notifications"].as_array().unwrap() {
        let task = &case["task"];
        let info = &case["transferinfo"];
        let has = |key: &str| task.get(key).and_then(Value::as_bool).unwrap_or(true);
        let facts = FailureFacts {
            media: has("has_media").then(|| FailureMedia {
                title_year: field(task, "title_year"),
                image: if has("has_image_method") {
                    field(task, "image")
                } else {
                    None
                },
            }),
            fileitem: has("has_fileitem").then(|| FailureFile {
                name: field(task, "file_name"),
                path: field(task, "path"),
            }),
            season_episode: field(task, "season_episode"),
            username: field(task, "username"),
            task_id: field(task, "task_id"),
            message: field(info, "message"),
            target_path: field(info, "target_path"),
            failure_stage: field(info, "failure_stage"),
            recovery_action: field(info, "recovery_action"),
            cleanup_status: field(info, "cleanup_status"),
            cleanup_error: field(info, "cleanup_error"),
        };
        let built = build_failure_notification(
            &facts,
            int(case, "history_id"),
            flag(case, "manual_identity"),
            int(case, "retry_count"),
            flag(case, "auto_paused"),
            clamp_max_failed_retries(int(case, "max").unwrap()),
        );
        same(
            &Value::Object(built.to_map()),
            &case["notification"],
            &case.to_string(),
        );
    }
}

fn identity(value: &Value) -> MediaIdentity {
    MediaIdentity {
        media_source: field(value, "media_source"),
        media_id: field(value, "media_id"),
    }
}

#[test]
fn group_keys() {
    let doc = fixture();
    for case in doc["group_keys"].as_array().unwrap() {
        let task = GroupTask {
            mediainfo: case["media"].as_object().map(|_| identity(&case["media"])),
            task_media: case.get("task_media").map(identity).unwrap_or_default(),
            begin_season: int(case, "begin_season"),
            username: field(case, "username"),
            downloader: field(case, "downloader"),
            download_hash: field(case, "download_hash"),
            fileitem: case
                .get("has_fileitem")
                .and_then(Value::as_bool)
                .unwrap_or(true)
                .then(|| FileRef {
                    storage: field(case, "storage"),
                    path: field(case, "path"),
                }),
            target_storage: field(case, "target_storage"),
            target_path: field(case, "target_path"),
        };
        let target_dir = case["result_dir"].as_object().map(|_| FileRef {
            storage: field(&case["result_dir"], "storage"),
            path: field(&case["result_dir"], "path"),
        });
        assert_eq!(
            build_transfer_failure_group_key(&task),
            case["failure"].as_str().unwrap(),
            "{case}"
        );
        // 成功通知的分组以官方版 v3.3.10 为准（见下一个用例），契约里是旧规则，这里只核对不同用户不会混发。
        let other = GroupTask {
            username: Some("another-user".into()),
            ..task.clone()
        };
        assert_ne!(
            build_transfer_success_group_key(&task, target_dir.as_ref()),
            build_transfer_success_group_key(&other, target_dir.as_ref()),
            "{case}"
        );
    }
}

/// 官方版 v3.3.6 起：同一媒体、同一季的不同种子合并成一条；没有媒体身份时仍按种子或源目录隔离。
#[test]
fn success_groups_merge_seeds_of_the_same_season() {
    let dir = |storage: &str, path: &str| FileRef {
        storage: Some(storage.into()),
        path: Some(path.into()),
    };
    let target = dir("local", "/library/Show");
    let task = |hash: &str, known: bool| GroupTask {
        mediainfo: known.then(|| MediaIdentity {
            media_source: Some("themoviedb".into()),
            media_id: Some("100".into()),
        }),
        begin_season: Some(1),
        username: Some("alex".into()),
        downloader: Some("qb".into()),
        download_hash: (!hash.is_empty()).then(|| hash.to_owned()),
        fileitem: Some(dir("local", "/downloads/Show/E01.mkv")),
        ..GroupTask::default()
    };
    let key = |task: &GroupTask| build_transfer_success_group_key(task, Some(&target));
    let first = task("hash-a", true);
    assert_eq!(key(&first), key(&task("hash-b", true)));
    let season = GroupTask {
        begin_season: Some(2),
        ..first.clone()
    };
    let user = GroupTask {
        username: None,
        ..first.clone()
    };
    assert_ne!(key(&first), key(&season));
    assert_ne!(key(&first), key(&user));
    for other in [dir("local", "/library/Other"), dir("smb", "/library/Show")] {
        assert_ne!(
            key(&first),
            build_transfer_success_group_key(&first, Some(&other))
        );
    }
    assert_ne!(key(&task("hash-a", false)), key(&task("hash-b", false)));
    assert_eq!(
        key(&task("", false)),
        "path:local:/downloads/Show:dest:('local', '/library/Show'):season:1:user:alex"
    );
}

#[test]
fn success_merge() {
    let doc = fixture();
    for case in doc["success"].as_array().unwrap() {
        let notes: Vec<TransferSuccessNotification> = case["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|note| TransferSuccessNotification {
                episodes: note["episodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e.as_i64().unwrap())
                    .collect(),
                season: field(note, "season").unwrap_or_default(),
                is_tv: note["media_type"] == "电视剧",
                file_list_new: note["files"].as_array().map(|files| {
                    files
                        .iter()
                        .map(|f| f.as_str().unwrap().to_owned())
                        .collect()
                }),
                target_path: field(note, "target"),
                total_size: int(note, "total_size"),
                episodes_info: Some(note["episodes_info"].clone()).filter(|v| !v.is_null()),
                username: field(note, "username"),
            })
            .collect();
        let merged = merge_success_notifications(&notes, case["history_url"].as_str()).unwrap();
        let actual = json!({
            "file_list_new": merged.file_list_new,
            "file_count": merged.file_count,
            "total_size": merged.total_size,
            "season_episode": merged.season_episode,
            "episodes_info": merged.episodes_info,
            "username": merged.username,
            "buttons": merged.buttons,
            "first_meta": true,
            "first_media": true,
        });
        same(&actual, &case["sent"], &case.to_string());
    }
}

// ---------------------------------------------------------------------------
// 聚合器：虚拟事件循环
// ---------------------------------------------------------------------------

struct VirtualTimer {
    deadline: f64,
    task: LoopTask,
    cancelled: Arc<AtomicBool>,
}

struct Cancel(Arc<AtomicBool>);

impl TimerHandle for Cancel {
    fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct VirtualClock {
    now: Mutex<f64>,
    timers: Mutex<Vec<Arc<VirtualTimer>>>,
}

struct VirtualLoop {
    clock: Arc<VirtualClock>,
    broken: Option<&'static str>,
}

impl DebounceLoop for VirtualLoop {
    fn call_soon(&self, task: LoopTask) -> Result<(), String> {
        if self.broken == Some("broken_soon") {
            return Err("event loop is closed".into());
        }
        task();
        Ok(())
    }

    fn call_later(&self, delay: Duration, task: LoopTask) -> Result<Box<dyn TimerHandle>, String> {
        if self.broken == Some("broken_later") {
            return Err("event loop is closed".into());
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let deadline = *self.clock.now.lock().unwrap() + delay.as_secs_f64();
        self.clock
            .timers
            .lock()
            .unwrap()
            .push(Arc::new(VirtualTimer {
                deadline,
                task,
                cancelled: Arc::clone(&cancelled),
            }));
        Ok(Box::new(Cancel(cancelled)))
    }
}

fn run_aggregator(case: &Value) -> Value {
    let clock = Arc::new(VirtualClock::default());
    let loops: Vec<(&str, Arc<dyn DebounceLoop>)> = ["main", "broken_soon", "broken_later"]
        .into_iter()
        .map(|name| {
            let broken = (name != "main").then_some(name);
            let debounce_loop: Arc<dyn DebounceLoop> = Arc::new(VirtualLoop {
                clock: Arc::clone(&clock),
                broken,
            });
            (name, debounce_loop)
        })
        .collect();
    let loop_of = |op: &Value| {
        op.get("loop")
            .and_then(Value::as_str)
            .map(|name| loops.iter().find(|(n, _)| *n == name).unwrap().1.clone())
    };
    let deliveries = Arc::new(Mutex::new(Vec::<Value>::new()));
    let aggregator = TransferNotificationAggregator::<String>::new();
    let mut steps = Vec::new();
    for (index, op) in case["ops"].as_array().unwrap().iter().enumerate() {
        let sink = Arc::clone(&deliveries);
        let callback: NotificationCallback<String> = Arc::new(move |items: Vec<String>| {
            sink.lock()
                .unwrap()
                .push(json!({"op": index, "notifications": items}));
            if items.iter().any(|item| item == "boom") {
                return Err("send failed".into());
            }
            Ok(())
        });
        let mut step = Map::new();
        match op["op"].as_str().unwrap() {
            "schedule" => {
                let result = aggregator.schedule(
                    op["group"].as_str().unwrap(),
                    op["notification"].as_str().unwrap().to_owned(),
                    &callback,
                    loop_of(op).as_ref(),
                    op.get("defer").and_then(Value::as_str),
                );
                if let Err(message) = result {
                    step.insert(
                        "error".into(),
                        json!({"type": "RuntimeError", "message": message}),
                    );
                }
            }
            "release" => {
                aggregator.release_batch(op["batch"].as_str().unwrap(), loop_of(op).as_ref());
            }
            "advance" => {
                let now = {
                    let mut now = clock.now.lock().unwrap();
                    *now += op["seconds"].as_f64().unwrap();
                    *now
                };
                let timers = clock.timers.lock().unwrap().clone();
                for timer in timers {
                    if timer.deadline <= now && !timer.cancelled.load(Ordering::SeqCst) {
                        (timer.task)();
                    }
                }
            }
            "fire_all" => {
                let timers = clock.timers.lock().unwrap().clone();
                for timer in timers {
                    (timer.task)();
                }
            }
            "flush" => aggregator.flush(
                op["group"].as_str().unwrap(),
                op["generation"].as_u64().unwrap(),
                &callback,
            ),
            "close" => aggregator.close(),
            other => panic!("未知操作 {other}"),
        }
        let now = *clock.now.lock().unwrap();
        let pending = clock
            .timers
            .lock()
            .unwrap()
            .iter()
            .filter(|t| !t.cancelled.load(Ordering::SeqCst) && t.deadline > now)
            .count();
        step.insert("pending_timers".into(), json!(pending));
        steps.push(Value::Object(step));
    }
    let deliveries = deliveries.lock().unwrap().clone();
    let mut out = case.as_object().unwrap().clone();
    out.insert("steps".into(), Value::Array(steps));
    out.insert("deliveries".into(), Value::Array(deliveries));
    Value::Object(out)
}

#[test]
fn aggregator_cases() {
    let doc = fixture();
    assert_eq!(
        doc["debounce_seconds"],
        json!(NOTIFICATION_DEBOUNCE_SECONDS)
    );
    for case in doc["aggregator"].as_array().unwrap() {
        let mut input = case.as_object().unwrap().clone();
        input.remove("steps");
        input.remove("deliveries");
        let actual = run_aggregator(&Value::Object(input));
        same(&actual, case, case["name"].as_str().unwrap());
    }
}

#[test]
fn counts_match_meta() {
    let doc = fixture();
    for (key, count) in doc["meta"]["counts"].as_object().unwrap() {
        assert_eq!(
            doc[key].as_array().unwrap().len(),
            usize::try_from(count.as_u64().unwrap()).unwrap(),
            "{key}"
        );
    }
}

/// 测试用执行快照（只填接管判定读取的字段）。
fn stub_snapshot(
    task_id: &str,
    state: &str,
    terminal_history_id: Option<i32>,
    retry_count: i32,
    steps: Vec<Value>,
) -> ExecutionSnapshot {
    ExecutionSnapshot {
        task_id: task_id.to_owned(),
        state: state.to_owned(),
        checkpoint: None,
        retry_generation: 0,
        retry_count,
        retry_due_at: None,
        settlement_revision: 0,
        terminal_history_id,
        last_error: None,
        steps,
    }
}
