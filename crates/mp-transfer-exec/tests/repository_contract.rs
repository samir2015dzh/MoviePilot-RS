//! 执行仓储契约回放（工单 #47）。
//!
//! `contracts/transfer_execution/repository.json` 由 `scripts/export_transfer_execution_contract.py` 在 Python
//! 版上导出：每组序列先写入一条已规划（规划拒绝计划）的整理任务，再直接调用
//! `TransactionalTransferExecutionRepository`：步骤准备、开始、完成、失败延后、续跑、预算耗尽、执行检查点、
//! 人工复核登记/判定/放弃、用户重试、未记账异常隔离与租约 fencing，记录每步结果（异常记为类名与文案），
//! 最后记录四张表全部行。这里在临时库上写入同样的种子，按操作名调用 [`ExecutionRepository`] 并逐步比较。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#![allow(clippy::too_many_lines)]

mod common;

use mp_transfer_exec::ExecError;
use mp_transfer_exec::model::{
    ExecutionCheckpoint, ExecutionSnapshot, ExecutionState, ExecutionStep, ManualReviewDecision,
    ManualReviewTaskView, StepIntent, StepResult,
};
use mp_transfer_exec::repository::ExecutionRepository;
use serde_json::{Map, Value, json};

use common::{assert_same, clock, contract, database, reset, seed, tables};

fn step_json(step: &ExecutionStep) -> Value {
    json!({
        "operation_id": step.operation_id,
        "ordinal": step.ordinal,
        "state": step.state.as_str(),
        "attempt_token": step.attempt_token,
        "attempt_count": step.attempt_count,
        "result": step.result.as_ref().map(|r| Value::Object(r.payload.clone())),
        "last_error": step.last_error,
    })
}

fn snapshot_json(snapshot: Option<&ExecutionSnapshot>) -> Value {
    let Some(snapshot) = snapshot else {
        return Value::Null;
    };
    json!({
        "state": snapshot.state.as_str(),
        "retry_generation": snapshot.retry_generation,
        "retry_count": snapshot.retry_count,
        "retry_due_at": snapshot.retry_due_at,
        "settlement_revision": snapshot.settlement_revision,
        "terminal_history_id": snapshot.terminal_history_id,
        "last_error": snapshot.last_error,
        "checkpoint": snapshot.checkpoint.as_ref().map(ExecutionCheckpoint::to_payload),
        "steps": snapshot.steps.iter().map(step_json).collect::<Vec<_>>(),
    })
}

fn review_json(view: Option<&ManualReviewTaskView>) -> Value {
    let Some(view) = view else {
        return Value::Null;
    };
    json!({
        "task_id": view.task_id,
        "source": {"storage": view.source_storage, "path": view.source_path},
        "state": view.state.as_str(),
        "review_revision": view.review_revision,
        "step": {
            "operation_id": view.step.operation_id,
            "kind": view.step.kind,
            "intent": view.step.intent,
            "evidence": view.step.evidence,
            "error": view.step.error,
        },
    })
}

fn evidence(op: &Value, key: &str) -> Option<StepResult> {
    op.get(key)
        .and_then(Value::as_object)
        .map(|payload| StepResult::new(payload.clone()))
}

fn reject_payload() -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("error".into(), json!("未识别到媒体信息"));
    payload
}

struct Sequence<'a> {
    repository: &'a ExecutionRepository,
    task_id: String,
    fingerprint: String,
}

impl Sequence<'_> {
    fn intent(&self, ordinal: i64) -> StepIntent {
        StepIntent::create(
            &self.task_id,
            &self.fingerprint,
            ordinal,
            "planning",
            "reject",
            reject_payload(),
        )
        .unwrap()
    }

    fn operation(&self, op: &Value) -> String {
        self.intent(op["ordinal"].as_i64().unwrap()).operation_id
    }

    async fn apply(&self, op: &Value) -> Result<Value, ExecError> {
        let repo = self.repository;
        let task_id = self.task_id.as_str();
        let lease = op.get("lease").and_then(Value::as_str).unwrap_or("lease-1");
        let attempt = op.get("attempt").and_then(Value::as_str);
        let error = op.get("error").and_then(Value::as_str).unwrap_or_default();
        Ok(match op["op"].as_str().unwrap() {
            "prepare" => step_json(
                &repo
                    .prepare_step(
                        task_id,
                        lease,
                        &self.intent(op["ordinal"].as_i64().unwrap()),
                    )
                    .await?,
            ),
            "start" => step_json(
                &repo
                    .start_step(task_id, lease, &self.operation(op), attempt.unwrap())
                    .await?,
            ),
            "complete" => step_json(
                &repo
                    .complete_step(
                        task_id,
                        lease,
                        &self.operation(op),
                        attempt.unwrap(),
                        &evidence(op, "result").unwrap(),
                    )
                    .await?,
            ),
            "resume" => step_json(
                &repo
                    .resume_failed_step(task_id, lease, &self.operation(op), attempt.unwrap())
                    .await?,
            ),
            "defer" => snapshot_json(Some(
                &repo
                    .defer_step(
                        task_id,
                        lease,
                        &self.operation(op),
                        attempt.unwrap(),
                        error,
                        "2026-08-27 01:30:30.000000",
                        evidence(op, "evidence").as_ref(),
                    )
                    .await?,
            )),
            "exhaust" => snapshot_json(Some(
                &repo
                    .exhaust_step(
                        task_id,
                        lease,
                        &self.operation(op),
                        attempt.unwrap(),
                        error,
                        evidence(op, "evidence").as_ref(),
                    )
                    .await?,
            )),
            "manual_review" => snapshot_json(Some(
                &repo
                    .mark_manual_review(
                        task_id,
                        lease,
                        &self.operation(op),
                        error,
                        evidence(op, "evidence").as_ref(),
                        attempt,
                    )
                    .await?,
            )),
            "checkpoint" => {
                let ids = op["ordinals"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|o| self.intent(o.as_i64().unwrap()).operation_id)
                    .collect();
                let mut payload = reject_payload();
                payload.insert("outcome".into(), op["outcome"].clone());
                let checkpoint = ExecutionCheckpoint::create(payload, ids, None)?;
                snapshot_json(Some(
                    &repo
                        .checkpoint_execution(task_id, lease, &checkpoint)
                        .await?,
                ))
            }
            "request_retry" => {
                let result = repo
                    .request_retry(
                        task_id,
                        op["reason"].as_str().unwrap(),
                        op["by"].as_str().unwrap(),
                    )
                    .await?;
                json!({
                    "accepted": result.accepted,
                    "state": result.state.as_str(),
                    "retry_generation": result.retry_generation,
                    "message": result.message,
                })
            }
            "resolve" => {
                let result = repo
                    .resolve_manual_review(
                        task_id,
                        &self.operation(op),
                        ManualReviewDecision::parse(op["decision"].as_str().unwrap()).unwrap(),
                        op["actor"].as_str().unwrap(),
                        op["reason"].as_str().unwrap(),
                        evidence(op, "result").as_ref(),
                    )
                    .await?;
                json!({
                    "task_id": result.task_id,
                    "operation_id": result.operation_id,
                    "decision": result.decision.as_str(),
                    "state": result.state.as_str(),
                    "review_revision": result.review_revision,
                })
            }
            "discard" => {
                let result = repo
                    .discard_manual_review(task_id, &self.operation(op))
                    .await?;
                json!({
                    "task_id": result.task_id,
                    "operation_id": result.operation_id,
                    "discarded": result.discarded,
                    "message": result.message,
                })
            }
            "isolate" => Value::Bool(
                repo.isolate_unhandled_failure(task_id, lease, error)
                    .await?,
            ),
            "list" => {
                let page = repo
                    .list_manual_reviews(
                        ExecutionState::parse(op["state"].as_str().unwrap()).unwrap(),
                        op["page"].as_i64().unwrap(),
                        op["page_size"].as_i64().unwrap(),
                    )
                    .await?;
                json!({
                    "items": page.items.iter().map(|v| review_json(Some(v))).collect::<Vec<_>>(),
                    "total": page.total,
                    "page": page.page,
                    "page_size": page.page_size,
                })
            }
            "get_review" => review_json(repo.get_manual_review(task_id).await?.as_ref()),
            "snapshot" => snapshot_json(repo.get_snapshot(task_id).await?.as_ref()),
            "claim" => {
                common::claim(repo.pool(), task_id, op["lease"].as_str().unwrap()).await;
                Value::Null
            }
            "expire" => {
                sqlx::query(
                    "UPDATE transferpending SET lease_expires_at = '2000-01-01 00:00:00.000000' \
                     WHERE task_id = $1",
                )
                .bind(task_id)
                .execute(repo.pool())
                .await?;
                Value::Null
            }
            other => panic!("未知操作 {other}"),
        })
    }
}

#[tokio::test]
async fn repository_sequences_match_python() {
    let document = contract("repository.json");
    let (_db, pool) = database("transfer_exec_repository").await;
    let repository = ExecutionRepository::new(pool.clone(), clock());
    for sequence in document["sequences"].as_array().unwrap() {
        let name = sequence["name"].as_str().unwrap();
        reset(&pool).await;
        seed(&pool, &sequence["seed"]).await;
        let plan = mp_transfer_exec::plan::PlanView::parse(&sequence["checkpoint"]).unwrap();
        let runner = Sequence {
            repository: &repository,
            task_id: sequence["task_id"].as_str().unwrap().to_owned(),
            fingerprint: plan.fingerprint,
        };
        for (index, expected) in sequence["results"].as_array().unwrap().iter().enumerate() {
            let op = &expected["op"];
            let actual = match runner.apply(op).await {
                Ok(value) => json!({"op": op, "ok": value}),
                Err(error) => json!({"op": op, "error": {
                    "class": error.python_class(),
                    "message": error.to_string(),
                }}),
            };
            assert_same(&format!("{name}[{index}]"), expected, &actual);
        }
        assert_same(
            &format!("{name}.tables"),
            &sequence["tables"],
            &tables(&pool).await,
        );
    }
}
