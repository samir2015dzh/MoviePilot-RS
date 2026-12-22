//! 整理中途被杀后恢复的验收测试（工单 #47）。
//!
//! 取契约里多步骤的场景（覆盖替换后删除源文件、`latest` 旧版本清理、剧集附属文件覆盖），先在进程内不中断地执行
//! 一遍作为基准；再对每个步骤的每个边界（`prepared`、`started`、`executed`、`completed`）以及结算事务前的
//! `settle`，用 `MOVIEPILOT_TRANSFER_FAULT=<boundary>:<ordinal>` 启动子进程（本测试二进制的 `crash_child`）执行同一
//! 任务，命中注入点时子进程 `abort`（不运行析构、不回滚），随后在进程内以同一租约恢复执行。要求：
//!
//! - 子进程确实在注入点被杀（`SIGABRT`）；
//! - 外部结果无法观测的遗留步骤（插件拦截裁决）按 Python 语义转入人工复核，不自动重放；按操作员核对结论
//!   判定后重新认领执行（见 [`recover`]）；
//! - 恢复后的文件树与四张表（规范化后）与基准一致（唯一例外是恢复时观察到的目标文件 inode 身份，见
//!   [`without_fileid`]）；
//! - 结算前的步骤序列与基准相同（同一组稳定操作标识、同样的类型与终态，没有新增或重复的操作），被打断的
//!   步骤最多多一次尝试。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

mod common;

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use mp_history::retry::{FailedRetryCache, RetryPolicy};
use mp_transfer_exec::executor::{TaskExecutor, TaskOutcome};
use mp_transfer_exec::model::{ManualReviewDecision, StepResult};
use mp_transfer_exec::repository::ExecutionRepository;
use mp_transfer_exec::runner::{FaultHook, RunError, fault_hook_from_env};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use common::{
    Fixture, LEASE, MAX_FAILED_RETRIES, TASK_ID, TempRoot, assert_same, claim, clock, contract,
    database, denormalize, normalize, prepare_scenario, settle_probe, tables, tree,
};

/// 子进程参数（JSON：库名与根目录）。
const CHILD_ENV: &str = "MOVIEPILOT_TRANSFER_CRASH_CHILD";
/// `SIGABRT`。
const SIGABRT: i32 = 6;
/// 步骤边界。
const BOUNDARIES: [&str; 4] = ["prepared", "started", "executed", "completed"];
/// 参与验收的契约场景。
const SCENARIOS: [&str; 3] = [
    "overwrite_always_move",
    "latest_single_file",
    "tv_extra_overwritten",
];

async fn execute(pool: &PgPool, fault: Option<FaultHook>) -> TaskOutcome {
    let fixture = Fixture::new();
    let env = fixture.env();
    let repository = ExecutionRepository::new(pool.clone(), clock());
    let cache = FailedRetryCache::new();
    let executor = TaskExecutor {
        repository: &repository,
        env: &env,
        retry: RetryPolicy::new(&cache, MAX_FAILED_RETRIES),
        fault,
        effects: None,
        followup: None,
        transfer_batch_id: None,
    };
    executor.execute(TASK_ID, LEASE).await
}

/// 子进程入口：父测试未设置 [`CHILD_ENV`] 时直接返回。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_child() {
    let Ok(spec) = std::env::var(CHILD_ENV) else {
        return;
    };
    let spec: Value = serde_json::from_str(&spec).unwrap();
    let url = std::env::var("MOVIEPILOT_TEST_PG_URL").unwrap();
    let options = PgConnectOptions::from_str(url.trim())
        .unwrap()
        .database(spec["database"].as_str().unwrap());
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    let outcome = execute(&pool, fault_hook_from_env()).await;
    // 到这里说明注入点没有命中：如实报告结果，父测试据退出状态判定失败。
    panic!(
        "故障注入点未命中：status={} message={}",
        outcome.status, outcome.message
    );
}

/// 执行一次：成功时返回结算前的步骤表（规范化前），否则返回结果本身。
async fn run_once(pool: &PgPool) -> Result<Value, TaskOutcome> {
    let steps = Arc::new(Mutex::new(None));
    let outcome = execute(
        pool,
        Some(settle_probe(pool.clone(), Arc::clone(&steps), false)),
    )
    .await;
    if outcome.status && outcome.error.is_none() {
        Ok(steps.lock().unwrap().take().unwrap())
    } else {
        Err(outcome)
    }
}

/// 规范化的结算前步骤表与最终状态。
async fn finish(pool: &PgPool, root: &Path, steps: &Value) -> (Value, Value) {
    let root_text = root.to_str().unwrap();
    let final_state = json!({"files": tree(root), "tables": tables(pool).await});
    (
        normalize(steps, root_text),
        normalize(&final_state, root_text),
    )
}

/// 恢复执行。外部结果无法观测的遗留步骤（如插件拦截裁决）按 Python 语义转入人工复核而不自动重放：
/// 这时按操作员的核对结论判定——在 `started` 处被杀的操作没有执行（`not_applied`），在 `executed` 处被杀
/// 的操作已经执行（`applied`，证据取基准的步骤结果）——再以原租约重新认领并执行到底。
async fn recover(
    label: &str,
    pool: &PgPool,
    root: &Path,
    boundary: &str,
    baseline_steps: &Value,
) -> Value {
    let outcome = match run_once(pool).await {
        Ok(steps) => return steps,
        Err(outcome) => outcome,
    };
    let reason = match &outcome.error {
        Some(RunError::ManualReview(reason)) => reason.clone(),
        other => panic!("{label}: {}: {other:?}", outcome.message),
    };
    assert!(
        reason.starts_with("遗留步骤 ") && reason.ends_with("外部结果为 unknown，禁止自动重放"),
        "{label}: {reason}"
    );
    let repository = ExecutionRepository::new(pool.clone(), clock());
    let review = repository
        .get_manual_review(TASK_ID)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("{label}: 没有人工复核记录"));
    let ordinal = repository
        .get_snapshot(TASK_ID)
        .await
        .unwrap()
        .unwrap()
        .steps
        .iter()
        .find(|step| step.operation_id == review.step.operation_id)
        .unwrap()
        .ordinal;
    let (decision, evidence) = match boundary {
        "started" => (ManualReviewDecision::NotApplied, None),
        "executed" => {
            let baseline = &baseline_steps[usize::try_from(ordinal).unwrap()];
            let payload = denormalize(&baseline["result_payload"], root.to_str().unwrap());
            assert!(
                !payload.to_string().contains('<'),
                "{label}: 基准证据含占位符"
            );
            (
                ManualReviewDecision::Applied,
                Some(StepResult::new(payload.as_object().unwrap().clone())),
            )
        }
        other => panic!("{label}: 边界 {other} 不应留下未知结果的步骤"),
    };
    repository
        .resolve_manual_review(
            TASK_ID,
            &review.step.operation_id,
            decision,
            "admin",
            "崩溃恢复核对",
            evidence.as_ref(),
        )
        .await
        .unwrap();
    claim(pool, TASK_ID, LEASE).await;
    run_once(pool).await.unwrap_or_else(|outcome| {
        panic!("{label}: 复核后 {}: {:?}", outcome.message, outcome.error)
    })
}

/// 去掉文件身份（`fileid`）。在 `executed` 处被杀后，恢复时由只读观察（`get_item_strict`）确认落地结果，
/// 证据里的目标文件项带 inode 身份，而不中断时的落地结果（`__get_targetitem`）不带；Python 同样如此，
/// 历史记录的 `dest_fileitem` 因此只在这一字段上不同。
fn without_fileid(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let v = if k == "fileid" {
                        Value::Null
                    } else {
                        without_fileid(v)
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(without_fileid).collect()),
        other => other.clone(),
    }
}

/// 步骤序列中与尝试无关的部分：操作标识、序号、类型、终态与意图。
fn step_identity(steps: &Value) -> Value {
    Value::Array(
        steps
            .as_array()
            .unwrap()
            .iter()
            .map(|step| {
                json!({
                    "operation_id": step["operation_id"],
                    "ordinal": step["ordinal"],
                    "kind": step["kind"],
                    "state": step["state"],
                    "intent_payload": step["intent_payload"],
                })
            })
            .collect(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_transfer_recovers_without_duplicate_operations() {
    if std::env::var_os(CHILD_ENV).is_some() {
        return;
    }
    let document = contract("scenarios.json");
    let (db, pool) = database("transfer_exec_crash").await;
    let base = TempRoot::new("crash");
    let exe = std::env::current_exe().unwrap();
    for name in SCENARIOS {
        let scenario = document["scenarios"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap();
        let root = base.0.join(format!("{name}-baseline"));
        std::fs::create_dir_all(&root).unwrap();
        prepare_scenario(&pool, scenario, &root).await;
        let steps = run_once(&pool)
            .await
            .unwrap_or_else(|outcome| panic!("{name}: {}: {:?}", outcome.message, outcome.error));
        let (baseline_steps, baseline) = finish(&pool, &root, &steps).await;
        let count = baseline_steps.as_array().unwrap().len();
        assert!(count >= 4, "{name}: 基准只有 {count} 个步骤");
        let points = BOUNDARIES
            .iter()
            .flat_map(|boundary| (0..count).map(move |ordinal| ((*boundary).to_owned(), ordinal)))
            .chain(std::iter::once(("settle".to_owned(), 0)));
        for (boundary, ordinal) in points {
            let label = format!("{name}@{boundary}:{ordinal}");
            let root = base.0.join(format!("{name}-{boundary}-{ordinal}"));
            std::fs::create_dir_all(&root).unwrap();
            prepare_scenario(&pool, scenario, &root).await;
            let output = Command::new(&exe)
                .args(["crash_child", "--exact", "--nocapture", "--test-threads=1"])
                .env(
                    CHILD_ENV,
                    json!({"database": db.name(), "root": root.to_str().unwrap()}).to_string(),
                )
                .env("MOVIEPILOT_TRANSFER_FAULT", format!("{boundary}:{ordinal}"))
                .output()
                .unwrap();
            assert_eq!(
                output.status.signal(),
                Some(SIGABRT),
                "{label}: 子进程没有在注入点终止（{:?}）\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            let steps = recover(&label, &pool, &root, &boundary, &baseline_steps).await;
            let (steps, recovered) = finish(&pool, &root, &steps).await;
            assert_same(
                &label,
                &without_fileid(&baseline),
                &without_fileid(&recovered),
            );
            assert_same(
                &format!("{label} 步骤"),
                &step_identity(&baseline_steps),
                &step_identity(&steps),
            );
            for (index, step) in steps.as_array().unwrap().iter().enumerate() {
                let attempts = step["attempt_count"].as_i64().unwrap();
                let interrupted = i64::try_from(ordinal).unwrap() == i64::try_from(index).unwrap()
                    && (boundary == "started" || boundary == "executed");
                assert!(
                    attempts == 1 || (interrupted && attempts == 2),
                    "{label}: 步骤 {index} 尝试 {attempts} 次"
                );
            }
        }
    }
}
