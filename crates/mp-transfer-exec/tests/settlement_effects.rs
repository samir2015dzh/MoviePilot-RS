//! 结算附加写入的事件上下文（供 #48 的 `transfer.*` 主题）。
//!
//! 以 `contracts/transfer_execution/scenarios.json` 中成功、失败、覆盖裁定不覆盖三个场景驱动
//! [`TaskExecutor`]，用记录型 [`SettlementEffects`] 捕获结算事务内收到的 [`StagedSettlement`]，
//! 证明计划、源文件、整理结果与覆盖裁定随结算透传，且与提交后的 [`SettledTask`] 一致。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

mod common;

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use mp_history::retry::{FailedRetryCache, RetryPolicy};
use mp_storage::LocalHooks;
use mp_transfer_exec::ExecResult;
use mp_transfer_exec::executor::{SettledTask, TaskExecutor};
use mp_transfer_exec::model::TerminalState;
use mp_transfer_exec::repository::ExecutionRepository;
use mp_transfer_exec::settlement::{SettlementEffects, StagedSettlement};
use serde_json::Value;
use sqlx::PgConnection;

use common::{
    Fixture, LEASE, MAX_FAILED_RETRIES, TASK_ID, TempRoot, clock, contract, database,
    prepare_scenario, tree,
};

/// 记录事务内收到的结算事实；同时确认此刻历史行已在同一事务内可见。
#[derive(Default)]
struct Recording {
    staged: Mutex<Vec<StagedSettlement>>,
}

impl SettlementEffects for Recording {
    fn stage<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        staged: &'a StagedSettlement,
    ) -> Pin<Box<dyn Future<Output = ExecResult<()>> + Send + 'a>> {
        Box::pin(async move {
            let visible: i64 =
                sqlx::query_scalar("SELECT count(*) FROM transferhistory WHERE id = $1")
                    .bind(staged.history.id)
                    .fetch_one(&mut *conn)
                    .await?;
            assert_eq!(visible, 1, "附加写入应在结算事务内看到暂存的整理历史");
            self.staged.lock().unwrap().push(staged.clone());
            Ok(())
        })
    }
}

fn scenario<'a>(document: &'a Value, name: &str) -> &'a Value {
    document["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|scenario| scenario["name"] == name)
        .unwrap_or_else(|| panic!("缺少场景 {name}"))
}

/// 回放单轮执行场景，返回提交后的结算与事务内捕获的暂存事实。
async fn run(name: &str) -> (SettledTask, StagedSettlement) {
    let document = contract("scenarios.json");
    let (_db, pool) = database(&format!("transfer_exec_effects_{name}")).await;
    let base = TempRoot::new(&format!("effects-{name}"));
    let root = base.0.join(name);
    std::fs::create_dir_all(&root).unwrap();
    prepare_scenario(&pool, scenario(&document, name), &root).await;
    let fixture = Fixture::new();
    let env = fixture.env();
    let repository = ExecutionRepository::new(pool.clone(), clock());
    let cache = FailedRetryCache::new();
    let effects = Recording::default();
    let executor = TaskExecutor {
        repository: &repository,
        env: &env,
        retry: RetryPolicy::new(&cache, MAX_FAILED_RETRIES),
        fault: None,
        effects: Some(&effects),
        followup: None,
        transfer_batch_id: None,
    };
    let outcome = executor.execute(TASK_ID, LEASE).await;
    assert!(outcome.error.is_none(), "{name}: {:?}", outcome.error);
    let settled = outcome.settled.unwrap();
    let mut staged = effects.staged.into_inner().unwrap();
    assert_eq!(staged.len(), 1, "{name}: 每次结算只暂存一次附加写入");
    (settled, staged.pop().unwrap())
}

/// 上下文与提交后的结算一致。
fn assert_context(name: &str, settled: &SettledTask, staged: &StagedSettlement) {
    let event = staged
        .event
        .as_ref()
        .unwrap_or_else(|| panic!("{name}: 结算未透传事件上下文"));
    assert_eq!(event.plan, settled.plan, "{name}: 计划");
    assert_eq!(event.fileitem, settled.fileitem, "{name}: 源文件");
    assert_eq!(event.transferinfo, settled.transferinfo, "{name}: 整理结果");
    assert_eq!(
        event.overwrite_declined, settled.overwrite_declined,
        "{name}: 覆盖裁定"
    );
    assert_eq!(staged.result, settled.settlement, "{name}: 结算结果");
    assert_eq!(
        staged.history.id, settled.settlement.history_id,
        "{name}: 历史"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn success_settlement_carries_event_context() {
    let (settled, staged) = run("movie_copy").await;
    assert_context("movie_copy", &settled, &staged);
    let event = staged.event.as_ref().unwrap();
    assert!(event.transferinfo.success);
    assert!(event.transferinfo.target_item.is_some());
    assert!(!event.overwrite_declined);
    assert_eq!(staged.command.outcome, TerminalState::Succeeded);
    assert!(staged.result.pending_deleted);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_settlement_carries_event_context() {
    let (settled, staged) = run("overwrite_never_failed").await;
    assert_context("overwrite_never_failed", &settled, &staged);
    let event = staged.event.as_ref().unwrap();
    assert!(!event.transferinfo.success);
    assert!(!event.overwrite_declined);
    assert_eq!(staged.command.outcome, TerminalState::Failed);
    assert_eq!(staged.history.status, Some(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overwrite_declined_settlement_carries_event_context() {
    let (settled, staged) = run("overwrite_never_declined").await;
    assert_context("overwrite_never_declined", &settled, &staged);
    let event = staged.event.as_ref().unwrap();
    assert!(!event.transferinfo.success);
    assert!(event.overwrite_declined);
    // 覆盖拒绝复用同源已有成功历史并按成功收口。
    assert_eq!(staged.command.outcome, TerminalState::Succeeded);
    assert_eq!(staged.history.status, Some(true));
}

/// 覆盖式移动：新文件没能写到磁盘时，不删源文件，也不删被替换的旧文件。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overwrite_keeps_source_and_backup_until_the_target_is_on_disk() {
    let document = contract("scenarios.json");
    let (_db, pool) = database("transfer_exec_sync").await;
    let base = TempRoot::new("sync");
    for (code, moved) in [(None, true), (Some(5), false)] {
        let root = base.0.join(format!("{code:?}"));
        std::fs::create_dir_all(&root).unwrap();
        prepare_scenario(&pool, scenario(&document, "overwrite_always_move"), &root).await;
        let before = tree(&root);
        let mut fixture = Fixture::new();
        if let Some(code) = code {
            fixture.storage = fixture.storage.with_hooks(LocalHooks {
                sync: Arc::new(move |_| Err(std::io::Error::from_raw_os_error(code))),
                ..LocalHooks::default()
            });
        }
        let env = fixture.env();
        let repository = ExecutionRepository::new(pool.clone(), clock());
        let cache = FailedRetryCache::new();
        let executor = TaskExecutor {
            repository: &repository,
            env: &env,
            retry: RetryPolicy::new(&cache, MAX_FAILED_RETRIES),
            fault: None,
            effects: None,
            followup: None,
            transfer_batch_id: None,
        };
        let outcome = executor.execute(TASK_ID, LEASE).await;
        assert_eq!(outcome.status, moved, "{}", outcome.message);
        let (before, after) = (contents(&before), contents(&tree(&root)));
        assert_eq!(before, ["new-version-bytes", "old"]);
        let expected: &[&str] = if moved {
            &["new-version-bytes"]
        } else {
            &["new-version-bytes", "new-version-bytes", "old"]
        };
        assert_eq!(after, expected);
    }
}

/// 目录树里全部文件的内容，已排序。
fn contents(tree: &Value) -> Vec<String> {
    let entries = tree.as_array().unwrap().iter();
    let mut out: Vec<String> = entries
        .filter_map(|entry| entry["content"].as_str().map(str::to_owned))
        .collect();
    out.sort();
    out
}
