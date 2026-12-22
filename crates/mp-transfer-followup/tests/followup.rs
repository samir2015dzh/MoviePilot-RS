//! 结算提交后的通知与 AI 接管（[`TransferResultFollowup`]）。
//!
//! 输入取自 `contracts/transfer_followup/results.json` 的结算用例（冻结计划、源文件、整理结果），
//! 执行快照与 AI 队列入队用替身，消息发送记录到内存；失败按钮读取一次性库中的 AI 队列状态。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod db;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mp_history::recovery::ReplanRequest;
use mp_runtime::event::BoxFuture;
use mp_transfer::error::TransferResult;
use mp_transfer_exec::executor::{JobSummary, SettledTask, TransferFollowup};
use mp_transfer_exec::model::SettlementResult;
use mp_transfer_exec::plan::PlanView;
use mp_transfer_exec::transferinfo::{TransferInfo, fileitem_from_json};
use mp_transfer_followup::aggregator::{DebounceLoop, LoopTask, TimerHandle};
use mp_transfer_followup::aiqueue::EnqueueResult;
use mp_transfer_followup::error::AiQueueResult;
use mp_transfer_followup::execution::{ExecutionSnapshot, ReplanOutcome, TransferExecutionPort};
use mp_transfer_followup::followup::{
    FollowupSettings, SuccessDelivery, TransferMessenger, TransferResultFollowup,
};
use mp_transfer_followup::notifications::{AiQueueEnqueue, FailureMessage};
use serde_json::{Value, json};
use sqlx::PgPool;

fn case(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/transfer_followup/results.json");
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    doc["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap()
        .clone()
}

fn settled(case: &Value, already_settled: bool, retry_count: i64) -> SettledTask {
    let history_id = i32::try_from(case["history_id"].as_i64().unwrap()).unwrap();
    SettledTask {
        plan: PlanView::parse(&case["checkpoint"]).unwrap(),
        fileitem: fileitem_from_json(&case["fileitem"]).unwrap(),
        transferinfo: TransferInfo::from_json(&case["transferinfo"]).unwrap(),
        settlement: SettlementResult {
            history_id,
            settlement_revision: 1,
            pending_deleted: false,
            already_settled,
        },
        overwrite_declined: case["overwrite_declined"].as_bool().unwrap(),
        retry_count,
        auto_paused: false,
        transfer_batch_id: None,
    }
}

/// 接管判定读取的执行快照：失败终态、终态历史为 1、只有一个成功的规划拒绝步骤。
struct StubPort;

impl TransferExecutionPort for StubPort {
    fn get_snapshot<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFuture<'a, TransferResult<Option<ExecutionSnapshot>>> {
        let snapshot = ExecutionSnapshot {
            task_id: task_id.to_owned(),
            state: "failed".into(),
            checkpoint: None,
            retry_generation: 0,
            retry_count: 0,
            retry_due_at: None,
            settlement_revision: 1,
            terminal_history_id: Some(1),
            last_error: None,
            steps: vec![json!({"phase": "planning", "kind": "reject", "state": "succeeded"})],
        };
        Box::pin(async move { Ok(Some(snapshot)) })
    }

    fn grant_manual_identity_authorization<'a>(
        &'a self,
        _history_id: i32,
        _task_id: &'a str,
        _settlement_revision: i32,
    ) -> BoxFuture<'a, TransferResult<bool>> {
        unreachable!("后续处理不登记授权")
    }

    fn request_replan<'a>(
        &'a self,
        _request: &'a ReplanRequest,
        _raw_max_failed_retries: i64,
    ) -> BoxFuture<'a, TransferResult<ReplanOutcome>> {
        unreachable!("后续处理不重新规划")
    }
}

#[derive(Default)]
struct RecordingQueue(Mutex<Vec<(i64, String)>>);

impl AiQueueEnqueue for RecordingQueue {
    fn enqueue<'a>(
        &'a self,
        history_id: i64,
        origin: &'a str,
    ) -> BoxFuture<'a, AiQueueResult<EnqueueResult>> {
        self.0.lock().unwrap().push((history_id, origin.to_owned()));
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

#[derive(Default)]
struct RecordingMessenger {
    failures: Mutex<Vec<FailureMessage>>,
    successes: Mutex<Vec<SuccessDelivery>>,
}

impl TransferMessenger for RecordingMessenger {
    fn post_failure(&self, message: FailureMessage) -> BoxFuture<'_, ()> {
        self.failures.lock().unwrap().push(message);
        Box::pin(async {})
    }

    fn post_success(&self, delivery: SuccessDelivery) -> BoxFuture<'_, ()> {
        self.successes.lock().unwrap().push(delivery);
        Box::pin(async {})
    }
}

struct Harness {
    followup: TransferResultFollowup,
    queue: Arc<RecordingQueue>,
    messenger: Arc<RecordingMessenger>,
}

fn harness(pool: &PgPool, aggregation: bool) -> Harness {
    looped(pool, aggregation, None)
}

fn looped(pool: &PgPool, aggregation: bool, debounce: Option<Arc<dyn DebounceLoop>>) -> Harness {
    let queue = Arc::new(RecordingQueue::default());
    let messenger = Arc::new(RecordingMessenger::default());
    let settings = FollowupSettings {
        ai_queue_enabled: true,
        max_failed_retries: 3,
        failure_aggregation: aggregation,
        success_aggregation: aggregation,
        history_url: Some("https://mp.example/#/history".into()),
    };
    let followup = TransferResultFollowup::new(
        pool.clone(),
        Arc::new(StubPort),
        Some(Arc::clone(&queue) as Arc<dyn AiQueueEnqueue>),
        Arc::clone(&messenger) as Arc<dyn TransferMessenger>,
        Arc::new(move || settings.clone()),
        debounce,
    );
    Harness {
        followup,
        queue,
        messenger,
    }
}

async fn database() -> (db::TestDb, PgPool) {
    let test_db = db::TestDb::create("followup_settled").await;
    let pool = test_db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    (test_db, pool)
}

/// 聚合回调在运行时上异步发送；等待发送记录出现。
async fn wait_for(check: impl Fn() -> bool) {
    for _ in 0..200 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("等待发送超时");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_settlement_takes_over_then_notifies() {
    let (_db, pool) = database().await;
    let h = harness(&pool, false);
    let rejection = case("planning_rejection");
    h.followup
        .settled("task-47", &settled(&rejection, false, 0))
        .await;
    assert_eq!(*h.queue.0.lock().unwrap(), vec![(1, "auto".to_owned())]);
    let failures = h.messenger.failures.lock().unwrap().clone();
    assert_eq!(failures.len(), 1);
    let message = &failures[0];
    assert_eq!(message.mtype, "手动处理");
    assert_eq!(message.title, "Movie (2026)  入库失败！");
    assert!(
        message.text.contains("未识别到媒体信息，无法整理"),
        "{}",
        message.text
    );
    assert_eq!(
        message.link.as_deref(),
        Some("https://mp.example/#/history")
    );
    // 队列表中没有该历史：启用 AI 队列时提供“加入 AI 队列”。
    assert_eq!(
        message.buttons,
        Some(json!([[
            {"text": "重试", "callback_data": "transfer_retry_1"},
            {"text": "重新生成计划", "callback_data": "transfer_regenerate_1"},
            {"text": "加入 AI 队列", "callback_data": "transfer_ai_queue_1"},
        ]]))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replayed_settlement_does_not_enqueue_again() {
    let (_db, pool) = database().await;
    let h = harness(&pool, false);
    h.followup
        .settled("task-47", &settled(&case("planning_rejection"), true, 0))
        .await;
    assert!(h.queue.0.lock().unwrap().is_empty());
    assert_eq!(h.messenger.failures.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_budget_and_non_planning_failures_are_not_taken_over() {
    let (_db, pool) = database().await;
    let h = harness(&pool, false);
    h.followup
        .settled("task-47", &settled(&case("planning_rejection"), false, 3))
        .await;
    h.followup
        .settled(
            "task-47",
            &settled(&case("overwrite_never_failed"), false, 0),
        )
        .await;
    assert!(h.queue.0.lock().unwrap().is_empty());
    assert_eq!(h.messenger.failures.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overwrite_declined_is_silent() {
    let (_db, pool) = database().await;
    let h = harness(&pool, false);
    h.followup
        .settled(
            "task-47",
            &settled(&case("overwrite_never_declined"), false, 0),
        )
        .await;
    assert!(h.queue.0.lock().unwrap().is_empty());
    assert!(h.messenger.failures.lock().unwrap().is_empty());
    assert!(h.messenger.successes.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failures_aggregate_by_media_group() {
    let (_db, pool) = database().await;
    let h = harness(&pool, true);
    let failed = case("planning_rejection");
    h.followup
        .settled("task-47", &settled(&failed, false, 3))
        .await;
    h.followup
        .settled("task-47", &settled(&failed, false, 3))
        .await;
    // 没有事件循环时立即发送；关闭时同步发送剩余缓冲。
    h.followup.close();
    let messenger = Arc::clone(&h.messenger);
    wait_for(move || messenger.failures.lock().unwrap().len() == 2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn success_is_aggregated_only_when_enabled() {
    let (_db, pool) = database().await;
    let success = case("movie_copy");
    let disabled = harness(&pool, false);
    disabled
        .followup
        .settled("task-47", &settled(&success, false, 0))
        .await;
    assert!(disabled.messenger.successes.lock().unwrap().is_empty());

    let h = harness(&pool, true);
    h.followup
        .settled("task-47", &settled(&success, false, 0))
        .await;
    let messenger = Arc::clone(&h.messenger);
    wait_for(move || !messenger.successes.lock().unwrap().is_empty()).await;
    let delivery = h.messenger.successes.lock().unwrap()[0].clone();
    assert_eq!(delivery.message.file_count, 1);
    assert_eq!(delivery.message.total_size, 17);
    assert_eq!(delivery.message.season_episode, None);
    assert_eq!(delivery.mediainfo["title"], "Movie");
    assert_eq!(delivery.meta["name"], "Movie");
    assert_eq!(delivery.transferinfo["file_count"], 1);

    // 没有目标文件或目录关闭通知时不发送。
    let mut no_target = settled(&success, false, 0);
    no_target.transferinfo.target_item = None;
    let mut silent = settled(&success, false, 0);
    silent.transferinfo.need_notify = Some(false);
    let quiet = harness(&pool, true);
    quiet.followup.settled("task-47", &no_target).await;
    quiet.followup.settled("task-47", &silent).await;
    quiet.followup.close();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(quiet.messenger.successes.lock().unwrap().is_empty());
}

/// 记录静默窗口任务、由测试决定何时到期的事件循环。
#[derive(Default)]
struct ManualLoop(Arc<Mutex<Vec<LoopTask>>>);

struct ManualTimer;

impl TimerHandle for ManualTimer {
    fn cancel(&self) {}
}

impl DebounceLoop for ManualLoop {
    fn call_soon(&self, task: LoopTask) -> Result<(), String> {
        task();
        Ok(())
    }

    fn call_later(&self, _: Duration, task: LoopTask) -> Result<Box<dyn TimerHandle>, String> {
        self.0.lock().unwrap().push(task);
        Ok(Box::new(ManualTimer))
    }
}

/// 批次内的成功通知等到批次释放才发出一条汇总；需要静默窗口的批次释放后仍等窗口；没有批次的只走静默窗口。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn success_waits_for_the_batch() {
    let (_db, pool) = database().await;
    let task = |file: &str, batch: Option<&str>| {
        let mut task = settled(&case("movie_copy"), false, 0);
        task.transferinfo.file_list_new = Some(vec![format!("/library/{file}")]);
        task.transfer_batch_id = batch.map(str::to_owned);
        task
    };
    let timers = Arc::new(ManualLoop::default());
    let expire = || {
        let due = std::mem::take(&mut *timers.0.lock().unwrap());
        for task in due {
            task();
        }
    };
    let debounce = || Some(Arc::clone(&timers) as Arc<dyn DebounceLoop>);
    let quiet = Duration::from_millis(50);

    // 目录批次：任务结束时没有定时器，释放时立即汇总发出，且只发一次。
    let h = looped(&pool, true, debounce());
    h.followup
        .settled("task-47", &task("a.mkv", Some("batch-1")))
        .await;
    h.followup
        .settled("task-47", &task("b.mkv", Some("batch-1")))
        .await;
    tokio::time::sleep(quiet).await;
    assert!(timers.0.lock().unwrap().is_empty());
    assert!(h.messenger.successes.lock().unwrap().is_empty());
    h.followup.release_batch("other", false);
    tokio::time::sleep(quiet).await;
    assert!(h.messenger.successes.lock().unwrap().is_empty());
    h.followup.release_batch("batch-1", false);
    let messenger = Arc::clone(&h.messenger);
    wait_for(move || !messenger.successes.lock().unwrap().is_empty()).await;
    h.followup.release_batch("batch-1", false);
    expire();
    tokio::time::sleep(quiet).await;
    let sent = h.messenger.successes.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].message.file_count, 2);

    // 目录监控逐文件调用的批次：释放后进入静默窗口，窗口内的下一个文件并入同一条。
    let h = looped(&pool, true, debounce());
    h.followup
        .settled("task-47", &task("a.mkv", Some("batch-1")))
        .await;
    h.followup.release_batch("batch-1", true);
    tokio::time::sleep(quiet).await;
    assert_eq!(timers.0.lock().unwrap().len(), 1);
    assert!(h.messenger.successes.lock().unwrap().is_empty());
    h.followup
        .settled("task-47", &task("b.mkv", Some("batch-2")))
        .await;
    expire();
    tokio::time::sleep(quiet).await;
    assert!(h.messenger.successes.lock().unwrap().is_empty());
    h.followup.release_batch("batch-2", true);
    expire();
    let messenger = Arc::clone(&h.messenger);
    wait_for(move || !messenger.successes.lock().unwrap().is_empty()).await;
    let sent = h.messenger.successes.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].message.file_count, 2);

    // 恢复回放的任务没有批次：只等静默窗口。
    let h = looped(&pool, true, debounce());
    h.followup.settled("task-47", &task("a.mkv", None)).await;
    assert_eq!(timers.0.lock().unwrap().len(), 1);
    expire();
    let messenger = Arc::clone(&h.messenger);
    wait_for(move || !messenger.successes.lock().unwrap().is_empty()).await;
}

/// 关闭聚合时按作业汇总发送一次；开启聚合或目录关闭通知时不发送。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finished_job_notifies_once_when_aggregation_is_off() {
    let (_db, pool) = database().await;
    let task = settled(&case("movie_copy"), false, 0);
    let job = JobSummary {
        count: 2,
        size: 40,
        episodes: Vec::new(),
        target_files: vec!["/library/a.mkv".into(), "/library/b.mkv".into()],
    };
    let h = harness(&pool, false);
    h.followup.job_finished(&task, job.clone()).await;
    // 作业视图没有大小时改用整理结果累计的字节数。
    h.followup.job_finished(&task, JobSummary::default()).await;
    let sent = h.messenger.successes.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].message.file_count, 2);
    assert_eq!(sent[0].message.season_episode, None);
    assert_eq!(sent[0].transferinfo["total_size"], 40);
    assert_eq!(
        sent[0].transferinfo["file_list_new"],
        json!(["/library/a.mkv", "/library/b.mkv"])
    );
    assert_eq!(sent[1].message.file_count, 1);
    assert_eq!(sent[1].message.total_size, 17);

    let mut silent = task.clone();
    silent.transferinfo.need_notify = Some(false);
    h.followup.job_finished(&silent, job.clone()).await;
    assert_eq!(h.messenger.successes.lock().unwrap().len(), 2);
    let aggregated = harness(&pool, true);
    aggregated.followup.job_finished(&task, job).await;
    assert!(aggregated.messenger.successes.lock().unwrap().is_empty());
}
