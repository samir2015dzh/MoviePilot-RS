//! 整理任务持久准入仓储（Python `app/db/adapters/transfer/admission.py` 的
//! `TransactionalTransferAdmissionRepository`）。
//!
//! 每个操作在独立事务里完成：准入的唯一约束决定并发赢家，输家回读稳定身份；claim、续租、
//! 释放、检查点与规划失败都以租约令牌与到期时间做 CAS，过期或陈旧 worker 的写入影响零行。
//! `transferpending` 的单条 SQL 原语来自 `mp-history`；本 crate 补充了 `mp-history` 尚未提供
//! 的检查点提交、规划失败、注销未开始任务、入队失败、未记账异常隔离与重新规划写回原语
//! （见 [`sql`]）。

use std::collections::HashSet;
use std::sync::Arc;

use mp_history::HistoryClock;
use mp_history::clock::{add_seconds, lease_text_at};
use mp_history::pending::{self, ClaimRequest, PendingRow};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};

use crate::codec::JsonMap;
use crate::error::{TransferError, TransferResult};
use crate::execution::{
    UNHANDLED_REVIEW_STEP_KIND, UNHANDLED_REVIEW_STEP_ORDINAL, build_operation_id,
};
use crate::model::{
    RECOVERABLE_STATES, TRANSFER_ADMISSION_ACCEPTED, TRANSFER_ADMISSION_PLANNED,
    TRANSFER_ADMISSION_PROVIDER_PENDING, TransferAdmission, TransferPlanCheckpoint,
    TransferPlanningInput,
};
use crate::tokens::{RandomTokens, TokenSource};

/// 单轮恢复最多扫描的候选数（`_MAX_RECOVERY_SCAN_TASKS`）。
pub const MAX_RECOVERY_SCAN_TASKS: usize = 5000;
/// 显式重做遇到活动任务或历史绑定时的错误（`_REPLACEMENT_CONFLICT`）。
pub const REPLACEMENT_CONFLICT: &str =
    "源文件已有活动整理任务或关联整理历史，请等待当前任务结束，或在整理历史中重新整理";
/// 规划写入被 fencing 时的错误。
pub const LEASE_LOST: &str = "整理任务租约已过期或已被其他 worker 接管";

fn recoverable_states() -> Vec<String> {
    RECOVERABLE_STATES.iter().map(|s| (*s).to_owned()).collect()
}

fn parse_json(text: &str) -> TransferResult<Value> {
    serde_json::from_str(text)
        .map_err(|error| TransferError::invalid(format!("整理任务持久 JSON 无法解码: {error}")))
}

/// `_project`：把持久行冻结为准入事实，并校验列与 JSON 版本、指纹和状态/检查点组合。
pub fn project(row: &PendingRow) -> TransferResult<TransferAdmission> {
    let created_at = row
        .created_at
        .clone()
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| row.updated_at.clone());
    let planning_input = TransferPlanningInput::from_payload(&parse_json(&row.planning_input)?)?;
    if i64::from(row.input_version) != planning_input.schema_version {
        return Err(TransferError::planning_state(
            "整理规划输入列版本与 JSON 版本不一致",
        ));
    }
    if row.input_fingerprint != planning_input.fingerprint() {
        return Err(TransferError::conflict(
            "整理规划输入 JSON 与持久指纹不一致",
        ));
    }
    let checkpoint = match row
        .checkpoint_payload
        .as_deref()
        .map(parse_json)
        .transpose()?
    {
        None | Some(Value::Null) => None,
        Some(payload) => Some(TransferPlanCheckpoint::from_payload(&payload)?),
    };
    if let Some(checkpoint) = &checkpoint {
        if row.checkpoint_version.map(i64::from) != Some(checkpoint.schema_version) {
            return Err(TransferError::planning_state(
                "整理检查点列版本与 JSON 版本不一致",
            ));
        }
        if checkpoint.planning_input.fingerprint() != row.input_fingerprint {
            return Err(TransferError::conflict(
                "整理检查点内嵌输入与准入指纹不一致",
            ));
        }
    }
    let state = row.state.as_str();
    match &checkpoint {
        None if matches!(
            state,
            TRANSFER_ADMISSION_PROVIDER_PENDING | TRANSFER_ADMISSION_PLANNED
        ) =>
        {
            return Err(TransferError::planning_state("待执行任务缺少完整检查点"));
        }
        Some(_) if state == TRANSFER_ADMISSION_ACCEPTED => {
            return Err(TransferError::planning_state(
                "接纳态任务不能携带计划检查点",
            ));
        }
        Some(checkpoint)
            if state == TRANSFER_ADMISSION_PROVIDER_PENDING
                && !checkpoint.is_provider_pending() =>
        {
            return Err(TransferError::planning_state(
                "provider_pending 状态缺少 provider 调用快照",
            ));
        }
        Some(checkpoint)
            if state == TRANSFER_ADMISSION_PLANNED && checkpoint.is_provider_pending() =>
        {
            return Err(TransferError::planning_state(
                "planned 状态不能携带 provider-only 检查点",
            ));
        }
        _ => {}
    }
    Ok(TransferAdmission {
        task_id: row.task_id.clone(),
        storage: row.storage.clone(),
        src_path: row.src_path.clone(),
        state: row.state.clone(),
        created_at,
        updated_at: row.updated_at.clone(),
        planning_input,
        last_error: row.last_error.clone(),
        input_fingerprint: Some(row.input_fingerprint.clone()),
        checkpoint,
        lease_owner: row.lease_owner.clone(),
        lease_token: row.lease_token.clone(),
        lease_expires_at: row.lease_expires_at.clone(),
        heartbeat_at: row.heartbeat_at.clone(),
        attempt_count: i64::from(row.attempt_count),
    })
}

fn assert_input_match(row: &PendingRow, input: &TransferPlanningInput) -> TransferResult<()> {
    if row.input_fingerprint == input.fingerprint() {
        Ok(())
    } else {
        Err(TransferError::conflict(format!(
            "整理源文件已按不同输入准入: {}:{}",
            row.storage, row.src_path
        )))
    }
}

fn validate_claim(owner_id: &str, lease_seconds: i64) -> TransferResult<()> {
    if owner_id.is_empty() {
        return Err(TransferError::invalid("整理任务 claim 缺少 owner_id"));
    }
    if lease_seconds <= 0 {
        return Err(TransferError::invalid("整理任务 lease_seconds 必须大于零"));
    }
    Ok(())
}

/// 准入请求的参数（`admit` 的关键字参数）。
#[derive(Debug, Clone, Copy)]
pub struct AdmitRequest<'a> {
    /// 新任务已经固定的实例身份。
    pub storage: &'a str,
    /// 源文件规范路径。
    pub src_path: &'a str,
    /// 新任务冻结的规划输入。
    pub planning_input: &'a TransferPlanningInput,
    /// 显式重做时可替换无租约、无历史绑定的任务。
    pub replace_inactive: bool,
    /// 由入口同一快照提供的首实例旧类型别名。
    pub legacy_storages: &'a [String],
}

/// 整理任务持久准入仓储。
#[derive(Debug, Clone)]
pub struct TransferAdmissions {
    pool: PgPool,
    clock: HistoryClock,
    tokens: Arc<dyn TokenSource>,
}

impl TransferAdmissions {
    /// 系统随机令牌的仓储。
    #[must_use]
    pub fn new(pool: PgPool, clock: HistoryClock) -> Self {
        Self::with_tokens(pool, clock, Arc::new(RandomTokens))
    }

    /// 指定令牌来源（契约回放与测试）。
    #[must_use]
    pub fn with_tokens(pool: PgPool, clock: HistoryClock, tokens: Arc<dyn TokenSource>) -> Self {
        Self {
            pool,
            clock,
            tokens,
        }
    }

    /// 连接池。
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// 时钟。
    #[must_use]
    pub fn clock(&self) -> &HistoryClock {
        &self.clock
    }

    /// `get_task_id_by_identity`：只读源文件的持久任务身份。
    pub async fn get_task_id_by_identity(
        &self,
        storage: &str,
        src_path: &str,
    ) -> TransferResult<Option<String>> {
        let mut conn = self.pool.acquire().await?;
        Ok(pending::get_task_id_by_identity(&mut conn, storage, src_path).await?)
    }

    /// 读取一行持久任务（不投影）。
    pub async fn get_row(&self, task_id: &str) -> TransferResult<Option<PendingRow>> {
        let mut conn = self.pool.acquire().await?;
        Ok(pending::get_by_task_id(&mut conn, task_id).await?)
    }

    /// `admit`：幂等持久化准入；旧类型任务只参与首实例查重，不改其输入或身份。
    pub async fn admit(&self, request: AdmitRequest<'_>) -> TransferResult<TransferAdmission> {
        let AdmitRequest {
            storage,
            src_path,
            planning_input,
            replace_inactive,
            ..
        } = request;
        if storage.is_empty() || src_path.is_empty() {
            return Err(TransferError::invalid("整理任务的存储与源路径不能为空"));
        }
        if planning_input
            .source_fileitem
            .get("storage")
            .and_then(Value::as_str)
            != Some(storage)
            || planning_input
                .source_fileitem
                .get("path")
                .and_then(Value::as_str)
                != Some(src_path)
        {
            return Err(TransferError::invalid(
                "整理规划输入的源文件身份与准入参数不一致",
            ));
        }
        let now_time = self.clock.local_text();
        let new_task_id = self.tokens.next_hex();
        let mut tx = self.pool.begin().await?;
        let staged = self
            .stage_admit(&mut tx, &request, &now_time, &new_task_id)
            .await;
        match staged {
            Ok(admission) => {
                tx.commit().await?;
                Ok(admission)
            }
            Err(error) if error.is_unique_violation() => {
                tx.rollback().await?;
                // 并发准入可能同时通过查询；唯一约束决定赢家，输家回读稳定身份。
                let mut conn = self.pool.acquire().await?;
                let Some(row) = pending::get_by_identity(&mut conn, storage, src_path).await?
                else {
                    return Err(TransferError::runtime("并发准入冲突后未找到已提交记录"));
                };
                if replace_inactive {
                    return Err(TransferError::conflict(REPLACEMENT_CONFLICT));
                }
                assert_input_match(&row, planning_input)?;
                project(&row)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    async fn stage_admit(
        &self,
        conn: &mut PgConnection,
        request: &AdmitRequest<'_>,
        now_time: &str,
        new_task_id: &str,
    ) -> TransferResult<TransferAdmission> {
        let mut seen = std::collections::HashSet::new();
        for alias in request.legacy_storages {
            if !seen.insert(alias.as_str()) || alias == request.storage {
                continue;
            }
            if request.replace_inactive {
                self.stage_inactive_replacement(&mut *conn, alias, request.src_path)
                    .await?;
            } else if pending::get_task_id_by_identity(&mut *conn, alias, request.src_path)
                .await?
                .is_some_and(|task_id| !task_id.is_empty())
            {
                return Err(TransferError::conflict(
                    "源文件已有持久整理任务，由原任务继续处理",
                ));
            }
        }
        if request.replace_inactive {
            self.stage_inactive_replacement(&mut *conn, request.storage, request.src_path)
                .await?;
        }
        let input = request.planning_input;
        let row = pending::stage_admit(
            &mut *conn,
            &pending::Admission {
                task_id: new_task_id.to_owned(),
                storage: request.storage.to_owned(),
                src_path: request.src_path.to_owned(),
                state: TRANSFER_ADMISSION_ACCEPTED.to_owned(),
                now_time: now_time.to_owned(),
                input_version: i32::try_from(input.schema_version).unwrap_or_default(),
                planning_input: Value::Object(input.to_payload()),
                input_fingerprint: input.fingerprint(),
            },
        )
        .await?;
        let Some(row) = row else {
            return Err(TransferError::conflict(format!(
                "整理源文件已有持久终态回执: {}:{}",
                request.storage, request.src_path
            )));
        };
        if request.replace_inactive && row.task_id != new_task_id {
            return Err(TransferError::conflict(REPLACEMENT_CONFLICT));
        }
        assert_input_match(&row, input)?;
        project(&row)
    }

    /// `_stage_inactive_replacement`：显式放弃失效旧任务及步骤，新身份准入失败时一起回滚。
    async fn stage_inactive_replacement(
        &self,
        conn: &mut PgConnection,
        storage: &str,
        src_path: &str,
    ) -> TransferResult<()> {
        let Some(task_id) = pending::get_task_id_by_identity(&mut *conn, storage, src_path).await?
        else {
            return Ok(());
        };
        let deleted = pending::delete_inactive_for_replacement(
            &mut *conn,
            &task_id,
            storage,
            src_path,
            &self.clock.lease_text(),
        )
        .await?;
        if deleted == 0 {
            return Err(TransferError::conflict(REPLACEMENT_CONFLICT));
        }
        mp_history::step::delete_by_task_id(conn, &task_id).await?;
        Ok(())
    }

    /// `claim_task`：原子 claim 指定任务，任何已存在的有效租约都拒绝重复领取。
    ///
    /// 赢得 CAS 但持久行无法投影时回滚 claim，返回 [`TransferError::Projection`]。
    pub async fn claim_task(
        &self,
        task_id: &str,
        owner_id: &str,
        lease_seconds: i64,
    ) -> TransferResult<Option<TransferAdmission>> {
        validate_claim(owner_id, lease_seconds)?;
        if task_id.is_empty() {
            return Err(TransferError::invalid("整理任务 claim 缺少 task_id"));
        }
        let now = self.clock.now();
        let mut tx = self.pool.begin().await?;
        let request = ClaimRequest {
            task_id: task_id.to_owned(),
            states: recoverable_states(),
            owner_id: owner_id.to_owned(),
            lease_token: self.tokens.next_hex(),
            now_time: lease_text_at(now),
            lease_expires_at: lease_text_at(add_seconds(now, lease_seconds)),
            updated_at: self.clock.local_text(),
        };
        let updated = pending::claim_task(&mut tx, &request).await?;
        if updated == 0 {
            tx.commit().await?;
            return Ok(None);
        }
        let Some(row) = pending::get_by_task_id(&mut tx, task_id).await? else {
            tx.rollback().await?;
            return Err(TransferError::planning_state(format!(
                "claim 后未找到整理任务: {task_id}"
            )));
        };
        match project(&row) {
            Ok(admission) => {
                tx.commit().await?;
                Ok(Some(admission))
            }
            Err(
                error @ (TransferError::Conflict(_)
                | TransferError::PlanningState(_)
                | TransferError::Invalid(_)),
            ) => {
                tx.rollback().await?;
                Err(TransferError::Projection(format!(
                    "整理任务持久投影损坏: {task_id} - {error}"
                )))
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    /// `claim_recoverable`：按登记顺序逐条 CAS claim 未租用或租约已过期的恢复任务。
    ///
    /// 投影损坏的任务留存诊断后跳过；单轮最多扫描 [`MAX_RECOVERY_SCAN_TASKS`] 个候选。
    pub async fn claim_recoverable(
        &self,
        owner_id: &str,
        limit: usize,
        lease_seconds: i64,
        skip: &[String],
    ) -> TransferResult<Vec<TransferAdmission>> {
        validate_claim(owner_id, lease_seconds)?;
        let mut claimed = Vec::new();
        if limit == 0 {
            return Ok(claimed);
        }
        let states = recoverable_states();
        let mut cursor: Option<(String, i32)> = None;
        let mut scanned = 0_usize;
        while claimed.len() < limit && scanned < MAX_RECOVERY_SCAN_TASKS {
            let candidate_limit = (limit - claimed.len()).min(MAX_RECOVERY_SCAN_TASKS - scanned);
            let now_time = self.clock.lease_text();
            let candidates = {
                let mut conn = self.pool.acquire().await?;
                pending::list_claimable_candidates(
                    &mut conn,
                    &states,
                    &now_time,
                    i64::try_from(candidate_limit).unwrap_or(i64::MAX),
                    cursor.as_ref(),
                    skip,
                )
                .await?
            };
            let Some((_, created, id)) = candidates.last() else {
                break;
            };
            scanned += candidates.len();
            cursor = Some((created.clone(), *id));
            for (task_id, _, _) in &candidates {
                match self.claim_task(task_id, owner_id, lease_seconds).await {
                    Ok(Some(admission)) => claimed.push(admission),
                    Ok(None) => {}
                    Err(TransferError::Projection(message)) => {
                        self.record_projection_failure(task_id, &message).await?;
                        continue;
                    }
                    Err(error) => return Err(error),
                }
                if claimed.len() >= limit {
                    break;
                }
            }
        }
        Ok(claimed)
    }

    /// `_record_projection_failure`：以独立 CAS 留存变化后的投影错误，只为新诊断记日志。
    async fn record_projection_failure(&self, task_id: &str, error: &str) -> TransferResult<bool> {
        let diagnostic = format!("恢复投影失败: {error}");
        let mut tx = self.pool.begin().await?;
        let recorded = pending::record_projection_failure(
            &mut tx,
            task_id,
            &recoverable_states(),
            &diagnostic,
            &self.clock.lease_text(),
            &self.clock.local_text(),
        )
        .await?;
        tx.commit().await?;
        if recorded > 0 {
            tracing::error!("整理恢复任务投影损坏：task_id={task_id}, error={error}");
        }
        Ok(recorded > 0)
    }

    /// `heartbeat`：仅以当前且未过期的令牌续租；失去租约时为 `None`。
    pub async fn heartbeat(
        &self,
        task_id: &str,
        lease_token: &str,
        lease_seconds: i64,
    ) -> TransferResult<Option<TransferAdmission>> {
        if task_id.is_empty() || lease_token.is_empty() {
            return Err(TransferError::invalid(
                "整理任务 heartbeat 缺少任务或租约身份",
            ));
        }
        if lease_seconds <= 0 {
            return Err(TransferError::invalid("整理任务 lease_seconds 必须大于零"));
        }
        let now = self.clock.now();
        let mut tx = self.pool.begin().await?;
        let updated = pending::heartbeat(
            &mut tx,
            task_id,
            lease_token,
            &lease_text_at(now),
            &lease_text_at(add_seconds(now, lease_seconds)),
        )
        .await?;
        if updated == 0 {
            tx.commit().await?;
            return Ok(None);
        }
        let Some(row) = pending::get_by_task_id(&mut tx, task_id).await? else {
            tx.rollback().await?;
            return Err(TransferError::planning_state(format!(
                "heartbeat 后未找到整理任务: {task_id}"
            )));
        };
        match project(&row) {
            Ok(admission) => {
                tx.commit().await?;
                Ok(Some(admission))
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    /// 一次续期全部租约，返回仍持有的任务。
    pub async fn heartbeat_many(
        &self,
        leases: &[(String, String)],
        lease_seconds: i64,
    ) -> TransferResult<HashSet<String>> {
        let now = self.clock.now();
        let mut conn = self.pool.acquire().await?;
        let renewed = pending::heartbeat_many(
            &mut conn,
            leases,
            &lease_text_at(now),
            &lease_text_at(add_seconds(now, lease_seconds)),
        )
        .await?;
        Ok(renewed.into_iter().collect())
    }

    /// `release_claim`：仅以当前未过期令牌释放租约并保存本次错误。
    pub async fn release_claim(
        &self,
        task_id: &str,
        lease_token: &str,
        error: Option<&str>,
    ) -> TransferResult<bool> {
        if task_id.is_empty() || lease_token.is_empty() {
            return Ok(false);
        }
        let mut tx = self.pool.begin().await?;
        let released = pending::release_claim(
            &mut tx,
            task_id,
            lease_token,
            error,
            &self.clock.lease_text(),
            &self.clock.local_text(),
        )
        .await?;
        tx.commit().await?;
        Ok(released > 0)
    }

    /// `record_enqueue_failure`：独立提交最近一次入队失败（仅限无租约任务）。
    pub async fn record_enqueue_failure(&self, task_id: &str, error: &str) -> TransferResult<()> {
        let mut tx = self.pool.begin().await?;
        sql::record_enqueue_failure(&mut tx, task_id, error, &self.clock.local_text()).await?;
        tx.commit().await?;
        Ok(())
    }

    /// `checkpoint_plan`：以输入指纹与租约 CAS 保存 provider 调用快照或升级宿主计划。
    ///
    /// 同一检查点重复提交是幂等的；租约失效为 [`TransferError::LeaseLost`]。
    pub async fn checkpoint_plan(
        &self,
        task_id: &str,
        lease_token: &str,
        input_fingerprint: &str,
        checkpoint: &TransferPlanCheckpoint,
    ) -> TransferResult<TransferAdmission> {
        if checkpoint.planning_input.fingerprint() != input_fingerprint {
            return Err(TransferError::conflict("检查点输入与准入输入指纹不一致"));
        }
        let payload = checkpoint.to_payload();
        let (target, sources): (&str, &[&str]) = if checkpoint.is_provider_pending() {
            (
                TRANSFER_ADMISSION_PROVIDER_PENDING,
                &[TRANSFER_ADMISSION_ACCEPTED],
            )
        } else {
            (
                TRANSFER_ADMISSION_PLANNED,
                &[
                    TRANSFER_ADMISSION_ACCEPTED,
                    TRANSFER_ADMISSION_PROVIDER_PENDING,
                ],
            )
        };
        let mut tx = self.pool.begin().await?;
        let result = self
            .stage_checkpoint(
                &mut tx,
                &sql::CheckpointPlan {
                    task_id,
                    input_fingerprint,
                    checkpoint_version: checkpoint.schema_version,
                    checkpoint_payload: &payload,
                    source_states: sources,
                    target_state: target,
                    lease_token,
                    now_time: &self.clock.lease_text(),
                    updated_at: &self.clock.local_text(),
                },
            )
            .await;
        match result {
            Ok(admission) => {
                tx.commit().await?;
                Ok(admission)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    async fn stage_checkpoint(
        &self,
        conn: &mut PgConnection,
        plan: &sql::CheckpointPlan<'_>,
    ) -> TransferResult<TransferAdmission> {
        let updated = sql::checkpoint_plan(&mut *conn, plan).await?;
        let Some(row) = pending::get_by_task_id(&mut *conn, plan.task_id).await? else {
            return Err(TransferError::planning_state(format!(
                "未找到整理任务: {}",
                plan.task_id
            )));
        };
        if row.input_fingerprint != plan.input_fingerprint {
            return Err(TransferError::conflict("整理任务输入指纹已经改变"));
        }
        let now_time = self.clock.lease_text();
        if row.lease_token.as_deref() != Some(plan.lease_token)
            || row
                .lease_expires_at
                .as_deref()
                .is_none_or(|expires| expires.is_empty() || expires <= now_time.as_str())
        {
            return Err(TransferError::lease_lost(LEASE_LOST));
        }
        if updated == 0 {
            let same = row.state == plan.target_state
                && stored_payload_equals(&row, plan.checkpoint_payload);
            if !same {
                return Err(TransferError::planning_state(format!(
                    "整理任务不能从状态 {} 保存 {} 检查点",
                    row.state, plan.target_state
                )));
            }
        }
        project(&row)
    }

    /// `record_planning_failure`：独立提交规划错误并保持任务处于接纳态供恢复重试。
    pub async fn record_planning_failure(
        &self,
        task_id: &str,
        lease_token: &str,
        error: &str,
    ) -> TransferResult<()> {
        let mut tx = self.pool.begin().await?;
        let updated = sql::record_planning_failure(
            &mut tx,
            task_id,
            lease_token,
            error,
            &self.clock.lease_text(),
            &self.clock.local_text(),
        )
        .await?;
        if updated == 0 {
            tx.rollback().await?;
            return Err(TransferError::lease_lost(LEASE_LOST));
        }
        tx.commit().await?;
        Ok(())
    }

    /// `abandon_unstarted`：仅以当前令牌删除无执行证据的缺失源任务，返回删除行数。
    pub async fn abandon_unstarted(&self, task_id: &str, lease_token: &str) -> TransferResult<u64> {
        if task_id.is_empty() || lease_token.is_empty() {
            return Ok(0);
        }
        let mut tx = self.pool.begin().await?;
        let deleted =
            sql::abandon_unstarted(&mut tx, task_id, lease_token, &self.clock.lease_text()).await?;
        tx.commit().await?;
        Ok(deleted)
    }

    /// `cancel_unstarted_by_identity`：删除指定源文件的未开始任务，返回被删除的登记。
    pub async fn cancel_unstarted_by_identity(
        &self,
        storage: &str,
        src_path: &str,
        owner_id: &str,
    ) -> TransferResult<Vec<pending::CancelledTask>> {
        let mut conn = self.pool.acquire().await?;
        let now = self.clock.lease_text();
        Ok(
            pending::cancel_unstarted_by_identity(&mut conn, storage, src_path, owner_id, &now)
                .await?,
        )
    }

    /// `cancel_all_unstarted`：删除全部未开始的任务，返回被删除的登记。
    pub async fn cancel_all_unstarted(
        &self,
        owner_id: &str,
    ) -> TransferResult<Vec<pending::CancelledTask>> {
        let mut conn = self.pool.acquire().await?;
        Ok(pending::cancel_all_unstarted(&mut conn, owner_id, &self.clock.lease_text()).await?)
    }

    /// `count_unclaimed_unstarted`：还没有载入内存队列的未开始任务数。
    pub async fn count_unclaimed_unstarted(&self) -> TransferResult<i64> {
        let mut conn = self.pool.acquire().await?;
        Ok(pending::count_unclaimed_unstarted(&mut conn, &self.clock.lease_text()).await?)
    }

    /// `isolate_unhandled_failure`：以当前租约把未记账异常收口为人工复核，并创建或复用
    /// 可发现的复核凭据步骤；所有真实步骤证据保持不变。租约已失效时返回 `false`。
    pub async fn isolate_unhandled_failure(
        &self,
        task_id: &str,
        lease_token: &str,
        error: &str,
    ) -> TransferResult<bool> {
        let now = self.clock.now();
        let now_utc = lease_text_at(now);
        let updated_at = mp_history::clock::local_text_at(now, self.clock.tz());
        let mut tx = self.pool.begin().await?;
        let result = async {
            let updated = sql::stage_isolate_unhandled_failure(
                &mut tx,
                task_id,
                lease_token,
                error,
                &now_utc,
                &updated_at,
            )
            .await?;
            if updated != 1 {
                return Ok(false);
            }
            let Some(row) = pending::get_by_task_id(&mut tx, task_id).await? else {
                return Err(TransferError::ExecutionConflict(
                    "异常隔离后未找到整理任务".into(),
                ));
            };
            let steps = mp_history::step::list_by_task_id(&mut tx, &row.task_id).await?;
            if let Some(step) = steps
                .iter()
                .find(|step| step.kind == UNHANDLED_REVIEW_STEP_KIND)
            {
                sql::reopen_review_step(&mut tx, step.id, error, &updated_at).await?;
            } else {
                let mut source = JsonMap::new();
                source.insert("storage".into(), Value::String(row.storage.clone()));
                source.insert("path".into(), Value::String(row.src_path.clone()));
                let mut intent = JsonMap::new();
                intent.insert("source".into(), Value::Object(source));
                let operation_id = build_operation_id(
                    &row.task_id,
                    &row.input_fingerprint,
                    i64::from(UNHANDLED_REVIEW_STEP_ORDINAL),
                    "review",
                    UNHANDLED_REVIEW_STEP_KIND,
                    &intent,
                )?;
                sql::insert_review_step(
                    &mut tx,
                    &sql::ReviewStep {
                        task_id: &row.task_id,
                        operation_id: &operation_id,
                        checkpoint_fingerprint: &row.input_fingerprint,
                        ordinal: UNHANDLED_REVIEW_STEP_ORDINAL,
                        phase: "review",
                        kind: UNHANDLED_REVIEW_STEP_KIND,
                        intent_payload: &intent,
                        error,
                        now_time: &updated_at,
                    },
                )
                .await?;
            }
            Ok(true)
        }
        .await;
        match result {
            Ok(isolated) => {
                tx.commit().await?;
                Ok(isolated)
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }
}

/// `mp-history` 尚未提供的 `transferpending` 原语（Python `TransferPending` 同名类方法）。
///
/// 与 `mp-history::pending` 相同：单条带条件的 SQL，只在调用方的连接里执行，不提交。
pub mod sql {
    use mp_history::py::json_text;
    use serde_json::Value;
    use sqlx::PgConnection;

    use crate::codec::JsonMap;
    use crate::error::TransferResult;

    /// `checkpoint_plan` 的参数。
    #[derive(Debug, Clone, Copy)]
    pub struct CheckpointPlan<'a> {
        /// 稳定任务标识。
        pub task_id: &'a str,
        /// 规划输入规范 JSON 指纹。
        pub input_fingerprint: &'a str,
        /// 检查点格式版本。
        pub checkpoint_version: i64,
        /// 完整有序计划 JSON。
        pub checkpoint_payload: &'a JsonMap,
        /// 允许执行 CAS 的起始状态。
        pub source_states: &'a [&'a str],
        /// 检查点提交后的目标状态。
        pub target_state: &'a str,
        /// 当前且未过期的租约令牌。
        pub lease_token: &'a str,
        /// 用于租约 fencing 的当前 UTC 时间。
        pub now_time: &'a str,
        /// 宿主本地时间。
        pub updated_at: &'a str,
    }

    /// `TransferPending.checkpoint_plan`：以输入指纹与租约 CAS 保存检查点并推进状态，
    /// 同时写入 `planned_at`。
    pub async fn checkpoint_plan(
        conn: &mut PgConnection,
        plan: &CheckpointPlan<'_>,
    ) -> TransferResult<u64> {
        if plan.task_id.is_empty()
            || plan.input_fingerprint.is_empty()
            || plan.checkpoint_payload.is_empty()
            || plan.source_states.is_empty()
            || plan.target_state.is_empty()
            || plan.lease_token.is_empty()
            || plan.updated_at.is_empty()
        {
            return Ok(0);
        }
        let states: Vec<String> = plan.source_states.iter().map(|s| (*s).to_owned()).collect();
        let sets_planned_at = matches!(plan.target_state, "planned" | "provider_pending");
        Ok(sqlx::query(
            "UPDATE transferpending SET state = $5, checkpoint_version = $6, \
             checkpoint_payload = $7::json, last_error = NULL, updated_at = $8, \
             planned_at = CASE WHEN $9 THEN $8 ELSE planned_at END \
             WHERE task_id = $1 AND state = ANY($2) AND input_fingerprint = $3 \
             AND lease_token = $4 AND lease_expires_at IS NOT NULL AND lease_expires_at > $10",
        )
        .bind(plan.task_id)
        .bind(&states)
        .bind(plan.input_fingerprint)
        .bind(plan.lease_token)
        .bind(plan.target_state)
        .bind(i32::try_from(plan.checkpoint_version).unwrap_or_default())
        .bind(json_text(Some(&Value::Object(
            plan.checkpoint_payload.clone(),
        ))))
        .bind(plan.updated_at)
        .bind(sets_planned_at)
        .bind(plan.now_time)
        .execute(conn)
        .await?
        .rows_affected())
    }

    /// `TransferPending.record_planning_failure`：接纳态或 provider 待执行任务在有效租约下
    /// 记录规划失败，不改变恢复状态。
    pub async fn record_planning_failure(
        conn: &mut PgConnection,
        task_id: &str,
        lease_token: &str,
        error: &str,
        now_time: &str,
        updated_at: &str,
    ) -> TransferResult<u64> {
        if [task_id, lease_token, now_time, updated_at]
            .iter()
            .any(|v| v.is_empty())
        {
            return Ok(0);
        }
        Ok(sqlx::query(
            "UPDATE transferpending SET last_error = $3, updated_at = $5 WHERE task_id = $1 \
             AND state IN ('accepted', 'provider_pending') AND lease_token = $2 \
             AND lease_expires_at IS NOT NULL AND lease_expires_at > $4",
        )
        .bind(task_id)
        .bind(lease_token)
        .bind(error)
        .bind(now_time)
        .bind(updated_at)
        .execute(conn)
        .await?
        .rows_affected())
    }

    /// `TransferPending.abandon_unstarted`：仅以当前且未过期的令牌删除确认从未执行的任务
    /// （无检查点、无执行状态与步骤、无历史绑定）。
    pub async fn abandon_unstarted(
        conn: &mut PgConnection,
        task_id: &str,
        lease_token: &str,
        now_time: &str,
    ) -> TransferResult<u64> {
        if [task_id, lease_token, now_time]
            .iter()
            .any(|v| v.is_empty())
        {
            return Ok(0);
        }
        Ok(sqlx::query(
            "DELETE FROM transferpending WHERE transferpending.task_id = $1 \
             AND transferpending.lease_token = $2 AND transferpending.lease_expires_at IS NOT NULL \
             AND transferpending.lease_expires_at > $3 AND transferpending.state = 'accepted' \
             AND transferpending.checkpoint_version IS NULL \
             AND transferpending.checkpoint_payload IS NULL AND transferpending.planned_at IS NULL \
             AND ((transferpending.execution_state = 'not_started' \
                   AND transferpending.retry_generation = 0 AND transferpending.retry_count = 0 \
                   AND transferpending.retry_due_at IS NULL) \
                  OR (transferpending.execution_state = 'retry_wait' \
                   AND transferpending.retry_generation > 0 AND transferpending.retry_count > 0 \
                   AND transferpending.retry_due_at IS NOT NULL)) \
             AND transferpending.execution_version IS NULL \
             AND transferpending.execution_payload IS NULL \
             AND transferpending.execution_fingerprint IS NULL \
             AND transferpending.settlement_revision = 0 \
             AND transferpending.terminal_history_id IS NULL \
             AND NOT (EXISTS (SELECT transferexecutionstep.task_id FROM transferexecutionstep \
                  WHERE transferexecutionstep.task_id = transferpending.task_id)) \
             AND NOT (EXISTS (SELECT transferhistory.transfer_task_id FROM transferhistory \
                  WHERE transferhistory.transfer_task_id = transferpending.task_id))",
        )
        .bind(task_id)
        .bind(lease_token)
        .bind(now_time)
        .execute(conn)
        .await?
        .rows_affected())
    }

    /// `TransferPending.record_enqueue_failure`：为无租约任务记录最近一次入队失败。
    pub async fn record_enqueue_failure(
        conn: &mut PgConnection,
        task_id: &str,
        error: &str,
        now_time: &str,
    ) -> TransferResult<u64> {
        if task_id.is_empty() {
            return Ok(0);
        }
        Ok(sqlx::query(
            "UPDATE transferpending SET last_error = $2, updated_at = $3 WHERE task_id = $1 \
             AND lease_token IS NULL",
        )
        .bind(task_id)
        .bind(error)
        .bind(now_time)
        .execute(conn)
        .await?
        .rows_affected())
    }

    /// `TransferPending.isolate_unhandled_failure`：以当前租约把未记账异常收口为人工复核，
    /// 失败计数与租约释放在同一 CAS 中完成；已释放租约的重试和复核不会重复计数。
    pub async fn stage_isolate_unhandled_failure(
        conn: &mut PgConnection,
        task_id: &str,
        lease_token: &str,
        error: &str,
        now_utc: &str,
        updated_at: &str,
    ) -> TransferResult<u64> {
        Ok(sqlx::query(
            "UPDATE transferpending SET execution_state = 'manual_review', \
             retry_count = transferpending.retry_count + 1, retry_due_at = NULL, lease_owner = NULL, \
             lease_token = NULL, lease_expires_at = NULL, heartbeat_at = NULL, last_error = $3, \
             updated_at = $5 WHERE transferpending.task_id = $1 \
             AND transferpending.state IN ('accepted', 'planned', 'provider_pending') \
             AND transferpending.execution_state IN ('not_started', 'running', 'retry_wait') \
             AND transferpending.execution_payload IS NULL \
             AND transferpending.terminal_history_id IS NULL \
             AND transferpending.lease_token = $2 AND transferpending.lease_expires_at IS NOT NULL \
             AND transferpending.lease_expires_at > $4",
        )
        .bind(task_id)
        .bind(lease_token)
        .bind(error)
        .bind(now_utc)
        .bind(updated_at)
        .execute(conn)
        .await?
        .rows_affected())
    }

    /// 新建复核凭据步骤（`TransferExecutionStep.stage_prepare` 后立即转入 `manual_review`，
    /// 与 ORM 在一次 flush 里写入的最终值相同）。
    pub struct ReviewStep<'a> {
        /// 稳定任务标识。
        pub task_id: &'a str,
        /// 稳定操作标识。
        pub operation_id: &'a str,
        /// 所属检查点指纹（复核凭据使用规划输入指纹）。
        pub checkpoint_fingerprint: &'a str,
        /// 序号。
        pub ordinal: i32,
        /// 阶段。
        pub phase: &'a str,
        /// 类型。
        pub kind: &'a str,
        /// 意图参数。
        pub intent_payload: &'a JsonMap,
        /// 失败原因。
        pub error: &'a str,
        /// 宿主本地时间。
        pub now_time: &'a str,
    }

    /// 插入一条人工复核凭据步骤。
    pub async fn insert_review_step(
        conn: &mut PgConnection,
        step: &ReviewStep<'_>,
    ) -> TransferResult<()> {
        sqlx::query(
            "INSERT INTO transferexecutionstep (task_id, operation_id, checkpoint_fingerprint, \
             ordinal, phase, kind, state, attempt_count, intent_version, intent_payload, last_error, \
             prepared_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, 'manual_review', 0, 1, \
             $7::json, $8, $9, $9)",
        )
        .bind(step.task_id)
        .bind(step.operation_id)
        .bind(step.checkpoint_fingerprint)
        .bind(step.ordinal)
        .bind(step.phase)
        .bind(step.kind)
        .bind(json_text(Some(&Value::Object(step.intent_payload.clone()))))
        .bind(step.error)
        .bind(step.now_time)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// 已有复核凭据再次异常时复用凭据：只更新状态、原因与更新时间。
    pub async fn reopen_review_step(
        conn: &mut PgConnection,
        step_id: i32,
        error: &str,
        updated_at: &str,
    ) -> TransferResult<()> {
        sqlx::query(
            "UPDATE transferexecutionstep SET state = 'manual_review', last_error = $2, \
             updated_at = $3 WHERE transferexecutionstep.id = $1",
        )
        .bind(step_id)
        .bind(error)
        .bind(updated_at)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// 重新规划写回的列（ORM 在一次 flush 里只写入被改动的属性）。
    #[derive(Debug, Clone)]
    pub struct ReplanUpdate<'a> {
        /// 主键。
        pub id: i32,
        /// 新的规划输入。
        pub planning_input: &'a JsonMap,
        /// 新的输入指纹。
        pub input_fingerprint: &'a str,
        /// 重试到期时间（当前 UTC）。
        pub retry_due_at: &'a str,
        /// 请求身份。
        pub retry_requested_by: &'a str,
        /// 重试原因。
        pub retry_reason: &'a str,
        /// 宿主本地时间。
        pub updated_at: &'a str,
    }

    /// `request_replan` 的写回：回到接纳态，清除计划与执行检查点，进入到期可认领的
    /// `retry_wait`，并消费人工身份授权。
    ///
    /// 原值非空的 JSON 列被清除时写入 JSON `null`（`SQLAlchemy` `JSON` 列 `none_as_null=False`
    /// 的行为），原值为 SQL `NULL` 的保持不变。
    pub async fn replan(conn: &mut PgConnection, update: &ReplanUpdate<'_>) -> TransferResult<u64> {
        Ok(sqlx::query(
            "UPDATE transferpending SET state = 'accepted', planning_input = $2::json, \
             input_fingerprint = $3, checkpoint_version = NULL, \
             checkpoint_payload = CASE WHEN checkpoint_payload IS NULL THEN NULL \
             ELSE 'null'::json END, planned_at = NULL, execution_version = NULL, \
             execution_payload = CASE WHEN execution_payload IS NULL THEN NULL \
             ELSE 'null'::json END, execution_fingerprint = NULL, execution_state = 'retry_wait', \
             retry_generation = retry_generation + 1, retry_count = retry_count + 1, \
             retry_due_at = $4, retry_requested_by = $5, retry_reason = $6, \
             manual_identity_authorization = CASE WHEN manual_identity_authorization IS NULL \
             THEN NULL ELSE 'null'::json END, updated_at = $7 WHERE transferpending.id = $1",
        )
        .bind(update.id)
        .bind(json_text(Some(&Value::Object(
            update.planning_input.clone(),
        ))))
        .bind(update.input_fingerprint)
        .bind(update.retry_due_at)
        .bind(update.retry_requested_by)
        .bind(update.retry_reason)
        .bind(update.updated_at)
        .execute(conn)
        .await?
        .rows_affected())
    }
}

/// 已持久化行与检查点载荷是否相同（`checkpoint_plan` 的幂等判断）。
fn stored_payload_equals(row: &PendingRow, payload: &JsonMap) -> bool {
    row.checkpoint_payload
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .as_ref()
        .and_then(Value::as_object)
        == Some(payload)
}
