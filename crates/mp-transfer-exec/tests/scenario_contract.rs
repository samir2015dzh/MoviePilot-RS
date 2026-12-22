//! 执行与结算场景契约回放（工单 #47）。
//!
//! `contracts/transfer_execution/scenarios.json` 由 `scripts/export_transfer_execution_contract.py` 在 Python 版
//! 上导出：每个场景在临时目录树上写入源文件与已有媒体库文件，在一次性库写入冻结计划任务（及已有整理历史），
//! 然后按回合执行——`run` 用真实 `TransHandler.execute_transfer_plan` 与持久步骤 runner 执行并按
//! `__default_callback` 的持久部分原子结算（异常按 `__handle_transfer_execution_error` 收口），`write` 补写文件，
//! `claim` 换新租约，`request_retry` 登记用户重试。每轮记录返回值、结算前的步骤表，最后记录文件树与四张表。
//!
//! 这里以同一种子与目录树驱动 [`TaskExecutor`]，结算前通过故障注入点 `settle` 读取步骤表（`interrupt_settlement`
//! 回合在此处按 `RuntimeError` 中断），再以导出脚本相同的规则规范化后整体比较。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use mp_history::retry::{FailedRetryCache, RetryPolicy};
use mp_transfer_exec::executor::{MANUAL_REVIEW_MESSAGE, TaskExecutor};
use mp_transfer_exec::handler::HandlerEnv;
use mp_transfer_exec::repository::ExecutionRepository;
use mp_transfer_exec::runner::RunError;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use common::{
    Fixture, LEASE, MAX_FAILED_RETRIES, TASK_ID, TempRoot, assert_same, clock, contract, database,
    normalize, prepare_scenario, settle_probe, tables, tree, write_tree,
};

/// Python 异常类名（`RunError::Runtime` 对应 `RuntimeError`）。
fn error_class(error: &RunError) -> &'static str {
    match error {
        RunError::Exec(error) => error.python_class(),
        RunError::Deferred(_) => "_TransferRetryDeferred",
        RunError::ManualReview(_) => "_TransferManualReviewRequired",
        RunError::Exhausted { .. } => "_TransferRetryExhausted",
        RunError::Runtime(_) => "RuntimeError",
    }
}

async fn run_round(
    pool: &PgPool,
    repository: &ExecutionRepository,
    env: &HandlerEnv<'_>,
    cache: &FailedRetryCache,
    lease: &str,
    interrupt: bool,
) -> Value {
    let steps = Arc::new(Mutex::new(None));
    let executor = TaskExecutor {
        repository,
        env,
        retry: RetryPolicy::new(cache, MAX_FAILED_RETRIES),
        fault: Some(settle_probe(pool.clone(), Arc::clone(&steps), interrupt)),
        effects: None,
        followup: None,
        transfer_batch_id: None,
    };
    let outcome = executor.execute(TASK_ID, lease).await;
    if let Some(error) = &outcome.error {
        return json!({
            "op": "run",
            "status": outcome.status,
            "message": outcome.message,
            "error": {"class": error_class(error), "message": error.to_string()},
            "manual_review": outcome.message == MANUAL_REVIEW_MESSAGE,
        });
    }
    let settled = outcome.settled.unwrap();
    let steps = steps.lock().unwrap().take().unwrap();
    json!({
        "op": "run",
        "status": outcome.status,
        "message": outcome.message,
        "settlement": {
            "history_id": settled.settlement.history_id,
            "settlement_revision": settled.settlement.settlement_revision,
            "pending_deleted": settled.settlement.pending_deleted,
            "already_settled": settled.settlement.already_settled,
        },
        "overwrite_declined": settled.overwrite_declined,
        "retry_count": settled.retry_count,
        "steps": steps,
        "transferinfo": settled.transferinfo.to_json(),
    })
}

/// 回放一个场景并返回规范化文档（键与导出脚本相同）。
async fn replay(pool: &PgPool, scenario: &Value, root: &Path) -> Value {
    let root_text = root.to_str().unwrap();
    let (planning_input, checkpoint, seeded) = prepare_scenario(pool, scenario, root).await;
    let fixture = Fixture::new();
    let env = fixture.env();
    let repository = ExecutionRepository::new(pool.clone(), clock());
    let cache = FailedRetryCache::new();
    let mut lease = LEASE.to_owned();
    let mut rounds = Vec::new();
    for spec in scenario["spec"]["rounds"].as_array().unwrap() {
        let round = match spec["op"].as_str().unwrap() {
            "write" => {
                write_tree(root, &spec["files"]);
                json!({"op": "write"})
            }
            "claim" => {
                spec["lease"].as_str().unwrap().clone_into(&mut lease);
                common::claim(pool, TASK_ID, &lease).await;
                json!({"op": "claim"})
            }
            "request_retry" => {
                let result = repository
                    .request_retry(TASK_ID, "用户重试", "admin")
                    .await
                    .unwrap();
                json!({
                    "op": "request_retry",
                    "accepted": result.accepted,
                    "state": result.state.as_str(),
                    "retry_generation": result.retry_generation,
                    "message": result.message,
                })
            }
            _ => {
                let round_lease = spec.get("lease").and_then(Value::as_str).unwrap_or(&lease);
                let interrupt = spec
                    .get("interrupt_settlement")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                run_round(pool, &repository, &env, &cache, round_lease, interrupt).await
            }
        };
        rounds.push(round);
    }
    let mut document = Map::new();
    document.insert("name".into(), scenario["name"].clone());
    document.insert("spec".into(), scenario["spec"].clone());
    document.insert("planning_input".into(), planning_input);
    document.insert("checkpoint".into(), checkpoint);
    document.insert("seed".into(), seeded);
    document.insert("rounds".into(), Value::Array(rounds));
    document.insert("files".into(), tree(root));
    document.insert("tables".into(), tables(pool).await);
    normalize(&Value::Object(document), root_text)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scenarios_match_python() {
    let document = contract("scenarios.json");
    let (_db, pool) = database("transfer_exec_scenarios").await;
    let base = TempRoot::new("scenarios");
    for scenario in document["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let root = base.0.join(name);
        std::fs::create_dir_all(&root).unwrap();
        let actual = replay(&pool, scenario, &root).await;
        assert_same(name, scenario, &actual);
    }
}
