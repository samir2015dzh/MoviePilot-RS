//! 租约 CAS 并发（风险 R3）与“规划中途被杀 → 重启 → 同一状态”的启动回放。
//!
//! - 多个 worker 并发 claim 同一批任务、并发批量恢复、并发准入同一源文件：每个任务恰好一个赢家，
//!   持久租约与赢家一致；租约过期后再次竞争仍只有一个接管者，旧持有者的续期与检查点提交被 fencing。
//! - 进程在规划前、规划后（检查点已提交）被杀：租约到期前新进程不接管；到期后启动回放恢复出与被杀前
//!   相同的规划输入或冻结计划，旧进程迟到的提交被拒绝。

#![allow(clippy::too_many_lines)]

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

mod common;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use common::{
    TempDir, at, contract, fresh_db, local_storage, manual_clock, media_from_spec,
    meta_from_snapshot, naming_settings, pending_rows,
};
use mp_history::HistoryClock;
use mp_naming::{CategoryResolver, DeviceTopology, DirectoryHelper, Namer};
use mp_transfer::admission::{AdmitRequest, TransferAdmissions};
use mp_transfer::error::TransferError;
use mp_transfer::lease::{TransferLeases, WORKER_LEASE_SECONDS};
use mp_transfer::model::{TransferAdmission, TransferPlanningInput};
use mp_transfer::planner::{LocalSources, PlanningContext, TransferPlanner};
use mp_transfer::replay::{LegacyReplay, ReplaySink, TransferReplayer};
use mp_transfer::task::TransferTask;
use serde_json::{Value, json};
use sqlx::PgPool;

const WORKERS: usize = 12;
const TASKS: usize = 6;

fn input(path: &str) -> TransferPlanningInput {
    TransferPlanningInput::from_payload(&json!({
        "schema_version": 1,
        "source_fileitem": {"storage": "local", "path": path, "type": "file"},
        "meta": {"title": "x"},
    }))
    .unwrap()
}

async fn admit(admissions: &TransferAdmissions, path: &str) -> TransferAdmission {
    admissions
        .admit(AdmitRequest {
            storage: "local",
            src_path: path,
            planning_input: &input(path),
            replace_inactive: false,
            legacy_storages: &[],
        })
        .await
        .unwrap()
}

/// 每个 worker 独立的仓储实例（随机令牌），共享连接池与时钟。
fn workers(pool: &PgPool, clock: &HistoryClock) -> Vec<TransferAdmissions> {
    (0..WORKERS)
        .map(|_| TransferAdmissions::new(pool.clone(), clock.clone()))
        .collect()
}

async fn lease_owners(pool: &PgPool) -> HashMap<String, Option<String>> {
    pending_rows(pool)
        .await
        .into_iter()
        .map(|row| {
            (
                row["task_id"].as_str().unwrap().to_owned(),
                row["lease_owner"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

/// 所有 worker 同时 claim 全部任务，返回每个任务的赢家 `(worker, 令牌)`。
async fn race_claims(
    repos: &[TransferAdmissions],
    task_ids: &[String],
) -> HashMap<String, Vec<(String, String)>> {
    let mut handles = Vec::new();
    for (index, repo) in repos.iter().enumerate() {
        let repo = repo.clone();
        let task_ids = task_ids.to_vec();
        handles.push(tokio::spawn(async move {
            let owner = format!("worker-{index}");
            let mut won = Vec::new();
            for task_id in task_ids {
                if let Some(admission) = repo
                    .claim_task(&task_id, &owner, WORKER_LEASE_SECONDS)
                    .await
                    .unwrap()
                {
                    won.push((task_id, owner.clone(), admission.lease_token.unwrap()));
                }
            }
            won
        }));
    }
    let mut winners: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for handle in handles {
        for (task_id, owner, token) in handle.await.unwrap() {
            winners.entry(task_id).or_default().push((owner, token));
        }
    }
    winners
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn racing_workers_never_share_a_lease() {
    let (_db, pool) = fresh_db("race").await;
    let (manual, clock) = manual_clock();
    let repos = workers(&pool, &clock);

    // 并发准入同一源文件：只有一条登记，所有调用得到同一任务。
    let mut handles = Vec::new();
    for repo in &repos {
        let repo = repo.clone();
        handles.push(tokio::spawn(async move {
            admit(&repo, "/downloads/same.mkv").await.task_id
        }));
    }
    let mut ids = HashSet::new();
    for handle in handles {
        ids.insert(handle.await.unwrap());
    }
    assert_eq!(ids.len(), 1, "并发准入同一源文件必须得到同一任务");
    assert_eq!(pending_rows(&pool).await.len(), 1);

    let mut task_ids: Vec<String> = ids.into_iter().collect();
    for index in 1..TASKS {
        task_ids.push(
            admit(&repos[0], &format!("/downloads/{index}.mkv"))
                .await
                .task_id,
        );
    }

    // 第一轮：每个任务恰好一个赢家，持久租约属于赢家。
    let winners = race_claims(&repos, &task_ids).await;
    let owners = lease_owners(&pool).await;
    for task_id in &task_ids {
        let won = &winners[task_id];
        assert_eq!(won.len(), 1, "{task_id} 只能被一个 worker claim");
        assert_eq!(owners[task_id].as_deref(), Some(won[0].0.as_str()));
    }

    // 租约有效期内再次竞争：无人能抢到。
    manual.set(at(60.0));
    assert!(race_claims(&repos, &task_ids).await.is_empty());

    // 租约过期后竞争：仍只有一个接管者；旧持有者的续期与检查点提交被 fencing。
    manual.set(at(121.0));
    let takeover = race_claims(&repos, &task_ids).await;
    for task_id in &task_ids {
        assert_eq!(
            takeover[task_id].len(),
            1,
            "{task_id} 过期后只能被一个 worker 接管"
        );
        let (old_owner, old_token) = &winners[task_id][0];
        let (new_owner, new_token) = &takeover[task_id][0];
        assert_ne!(old_token, new_token);
        let stale = repos[0]
            .heartbeat(task_id, old_token, WORKER_LEASE_SECONDS)
            .await
            .unwrap();
        assert!(
            stale.is_none_or(|a| a.lease_token.as_deref() == Some(new_token.as_str())),
            "旧令牌续期不得改写新租约"
        );
        assert!(
            !repos[0]
                .release_claim(task_id, old_token, Some("迟到释放"))
                .await
                .unwrap(),
            "{old_owner} 的旧令牌不能释放 {new_owner} 的租约"
        );
        assert_eq!(
            lease_owners(&pool).await[task_id].as_deref(),
            Some(new_owner.as_str())
        );
    }

    // 释放全部租约后并发批量恢复：认领结果互不重叠且覆盖全部任务。
    for task_id in &task_ids {
        let (_, token) = &takeover[task_id][0];
        assert!(repos[0].release_claim(task_id, token, None).await.unwrap());
    }
    let mut handles = Vec::new();
    for (index, repo) in repos.iter().enumerate() {
        let repo = repo.clone();
        handles.push(tokio::spawn(async move {
            repo.claim_recoverable(&format!("recover-{index}"), 2, WORKER_LEASE_SECONDS, &[])
                .await
                .unwrap()
                .into_iter()
                .map(|a| (a.task_id, a.lease_owner.unwrap()))
                .collect::<Vec<_>>()
        }));
    }
    let mut recovered: HashMap<String, String> = HashMap::new();
    for handle in handles {
        for (task_id, owner) in handle.await.unwrap() {
            assert!(
                recovered.insert(task_id.clone(), owner).is_none(),
                "{task_id} 被重复批量认领"
            );
        }
    }
    assert_eq!(recovered.len(), TASKS);
    let owners = lease_owners(&pool).await;
    for (task_id, owner) in &recovered {
        assert_eq!(owners[task_id].as_deref(), Some(owner.as_str()));
    }
}

/// 接收全部回放任务的执行队列替身。
#[derive(Default)]
struct QueueSink {
    leases: Mutex<Option<TransferLeases>>,
    tasks: Mutex<Vec<TransferTask>>,
}

/// 测试与回放器共享的队列替身。
#[derive(Clone, Default)]
struct SharedSink(Arc<QueueSink>);

impl ReplaySink for SharedSink {
    async fn queue(&self, task: TransferTask) -> bool {
        if let Some(leases) = self.0.leases.lock().unwrap().as_ref() {
            leases.mark_queued(
                task.admission_task_id().unwrap(),
                task.lease_token().unwrap(),
            );
        }
        self.0.tasks.lock().unwrap().push(task);
        true
    }

    async fn legacy(&self, _request: LegacyReplay) {
        panic!("带识别上下文的任务不应走旧入口");
    }
}

/// 一个“进程”：独立的租约镜像与回放器。
fn process(
    pool: &PgPool,
    clock: &HistoryClock,
    owner: &str,
) -> (TransferLeases, TransferReplayer<SharedSink>, Arc<QueueSink>) {
    let leases = TransferLeases::new(TransferAdmissions::new(pool.clone(), clock.clone()), owner);
    let sink = Arc::new(QueueSink::default());
    *sink.leases.lock().unwrap() = Some(leases.clone());
    let replayer = TransferReplayer::new(leases.clone(), SharedSink(sink.clone()), 4);
    (leases, replayer, sink)
}

/// 去掉随租约与心跳变化的列。
fn durable_state(rows: &[Value]) -> Vec<Value> {
    rows.iter()
        .map(|row| {
            let mut row = row.clone();
            let map = row.as_object_mut().unwrap();
            for key in [
                "lease_owner",
                "lease_token",
                "lease_expires_at",
                "heartbeat_at",
                "attempt_count",
                "updated_at",
            ] {
                map.remove(key);
            }
            row
        })
        .collect()
}

#[tokio::test]
async fn killed_planner_is_restored_after_restart() {
    let doc = contract("planning.json");
    let case = &doc["cases"][0];
    assert_eq!(case["name"], "movie_directory");
    let temp = TempDir::new("mp-transfer-kill-");
    let downloads = temp.0.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let source = downloads.join("Movie.2024.1080p.WEB-DL.mkv");
    std::fs::write(&source, b"movie").unwrap();
    let storage = local_storage();
    let fileitem = storage.get_item(&source).await.unwrap().unwrap();
    let mut directory = case["task"]["target_directory"]
        .as_object()
        .unwrap()
        .clone();
    for key in ["download_path", "library_path"] {
        let value = directory[key]
            .as_str()
            .unwrap()
            .replace("<root>", &temp.root());
        directory.insert(key.into(), json!(value));
    }
    let new_task = || {
        let mut task = TransferTask::new(fileitem.clone());
        task.meta = meta_from_snapshot(&case["meta_snapshot"]);
        task.mediainfo = media_from_spec(&case["media"]);
        task.target_directory = Some(directory.clone());
        task
    };

    let (_db, pool) = fresh_db("kill").await;
    let (manual, clock) = manual_clock();

    // 进程 A：准入并取得租约后、提交检查点前被杀（不释放租约）。
    let (leases_a, _, _) = process(&pool, &clock, "process-a");
    let mut task_a = new_task();
    let admission = leases_a
        .admit_task(&mut task_a, None, None)
        .await
        .unwrap()
        .unwrap();
    let before_kill = pending_rows(&pool).await;
    assert_eq!(before_kill[0]["state"], "accepted");
    assert_eq!(before_kill[0]["lease_owner"], "process-a");

    // 进程 B 立即重启：A 的租约仍有效，回放不接管，持久状态不变。
    let (leases_b, replayer_b, sink_b) = process(&pool, &clock, "process-b");
    manual.set(at(30.0));
    assert_eq!(replayer_b.replay_pending(&AtomicBool::new(false)).await, 0);
    assert_eq!(pending_rows(&pool).await, before_kill);

    // 租约到期后回放：B 接管，恢复出与被杀前相同的规划输入与识别上下文。
    manual.set(at(121.0));
    assert_eq!(replayer_b.replay_pending(&AtomicBool::new(false)).await, 1);
    let after_restart = pending_rows(&pool).await;
    assert_eq!(durable_state(&after_restart), durable_state(&before_kill));
    assert_eq!(after_restart[0]["lease_owner"], "process-b");
    let mut task_b = sink_b.tasks.lock().unwrap().pop().unwrap();
    assert_eq!(task_b.planning_input(), task_a.planning_input());
    assert_eq!(task_b.planning_input(), Some(&admission.planning_input));
    assert!(task_b.planning_context_restored());
    assert_eq!(task_b.meta, task_a.meta);
    assert_eq!(task_b.lease_owner(), Some("process-b"));

    // B 规划并提交检查点。
    let settings = naming_settings(&doc);
    let resolver = CategoryResolver::new(None);
    let directories = DirectoryHelper::new(
        Vec::new(),
        Vec::new(),
        CategoryResolver::new(None),
        Arc::new(DeviceTopology),
    );
    let sources = LocalSources(storage.clone());
    let context = PlanningContext {
        namer: Namer {
            settings: &settings,
            resolver: &resolver,
            hooks: &mp_naming::NoRenameHooks,
        },
        directories: &directories,
        sources: &sources,
    };
    let planner_b = TransferPlanner {
        leases: &leases_b,
        context,
    };
    let checkpoint = planner_b.plan_and_checkpoint(&mut task_b).await.unwrap();
    assert!(checkpoint.rejection_error.is_none());
    assert_eq!(checkpoint.items.len(), 1);

    // A 迟到的提交被 fencing（令牌已被 B 接管）。
    let planner_a = TransferPlanner {
        leases: &leases_a,
        context,
    };
    let late = planner_a
        .plan_and_checkpoint(&mut task_a)
        .await
        .unwrap_err();
    assert!(matches!(late, TransferError::LeaseLost(_)), "{late:?}");
    let planned = pending_rows(&pool).await;
    assert_eq!(planned[0]["state"], "planned");
    assert_eq!(planned[0]["lease_owner"], "process-b");

    // B 在执行前被杀；进程 C 在租约到期后恢复出同一冻结计划，不重新规划。
    let (_, replayer_c, sink_c) = process(&pool, &clock, "process-c");
    manual.set(at(200.0));
    assert_eq!(replayer_c.replay_pending(&AtomicBool::new(false)).await, 0);
    manual.set(at(242.0));
    assert_eq!(replayer_c.replay_pending(&AtomicBool::new(false)).await, 1);
    let after_second_restart = pending_rows(&pool).await;
    assert_eq!(
        durable_state(&after_second_restart),
        durable_state(&planned)
    );
    let task_c = sink_c.tasks.lock().unwrap().pop().unwrap();
    assert_eq!(task_c.plan_checkpoint(), Some(&checkpoint));
    assert_eq!(task_c.planning_input(), task_b.planning_input());
    assert_eq!(task_c.target_path, task_b.target_path);
    assert_eq!(task_c.transfer_type, task_b.transfer_type);
    assert_eq!(task_c.lease_owner(), Some("process-c"));
}

#[tokio::test]
async fn recovery_runtime_replays_then_releases_on_close() {
    let (_db, pool) = fresh_db("rt").await;
    let (_manual, clock) = manual_clock();
    let (leases, replayer, sink) = process(&pool, &clock, "runtime");
    admit(leases.admissions(), "/remote/R.mkv").await;
    sqlx::query("UPDATE transferpending SET storage = 'alist'")
        .execute(&pool)
        .await
        .unwrap();
    let runtime = mp_transfer::replay::RecoveryRuntime::spawn(Arc::new(replayer));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while sink.tasks.lock().unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "恢复任务未在期限内回放"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    runtime.wake();
    assert_eq!(leases.owned_count(), 1);
    runtime.close().await;
    assert_eq!(leases.owned_count(), 0);
    let rows = pending_rows(&pool).await;
    assert_eq!(rows[0]["lease_owner"], Value::Null);
    assert_eq!(
        rows[0]["last_error"],
        mp_transfer::lease::CLOSE_RELEASE_ERROR
    );
}

/// 收下第一个任务后，用户停止了整理队列。
struct StoppedSink {
    queued: std::sync::atomic::AtomicU64,
    leases: TransferLeases,
}

impl ReplaySink for StoppedSink {
    async fn queue(&self, task: TransferTask) -> bool {
        self.leases.mark_queued(
            task.admission_task_id().unwrap(),
            task.lease_token().unwrap(),
        );
        self.queued
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        true
    }

    async fn legacy(&self, _request: LegacyReplay) {
        panic!("带识别上下文的任务不应走旧入口");
    }

    fn cancel_epoch(&self) -> u64 {
        self.queued.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// 回放途中用户停止队列：剩下的登记释放租约，不再送入。
#[tokio::test]
async fn stopping_the_queue_interrupts_the_replay() {
    let (_db, pool) = fresh_db("epoch").await;
    let (_manual, clock) = manual_clock();
    let leases = TransferLeases::new(TransferAdmissions::new(pool.clone(), clock), "stopper");
    for name in ["A", "B", "C"] {
        admit(leases.admissions(), &format!("/remote/{name}.mkv")).await;
    }
    sqlx::query("UPDATE transferpending SET storage = 'alist'")
        .execute(&pool)
        .await
        .unwrap();
    let sink = StoppedSink {
        queued: std::sync::atomic::AtomicU64::new(0),
        leases: leases.clone(),
    };
    let replayer = TransferReplayer::new(leases.clone(), sink, 4);
    assert_eq!(replayer.replay_pending(&AtomicBool::new(false)).await, 1);
    let rows = pending_rows(&pool).await;
    let released: Vec<&Value> = rows
        .iter()
        .filter(|row| row["last_error"] == mp_transfer::replay::CANCELLED_NOT_QUEUED)
        .collect();
    assert_eq!(released.len(), 2, "{rows:?}");
    assert!(released.iter().all(|row| row["lease_token"].is_null()));
    assert_eq!(leases.owned_count(), 1);
}
