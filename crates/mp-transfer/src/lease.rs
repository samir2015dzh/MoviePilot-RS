//! 进程内租约镜像与续期（Python `app/chain/transfer/queue.py`、`execution.py` 的
//! `_owned_leases`、`_queued_lease_tokens` 及其 claim/续期/释放方法）。
//!
//! 持久租约在 `transferpending`（见 [`crate::admission`]），本模块只维护“本进程认为自己持有哪些
//! 租约”：每个任务一条 `(令牌, 本地期限)`，本地期限按单调时钟计算。续期成功刷新期限；续期失败但
//! 未过本地期限时保留，过期后放弃；持久投影不再属于本进程时立即放弃。推进任务前用
//! [`TransferLeases::assert_owned`] 拒绝失效租约，令牌不匹配的放弃不会误删新接管的记录。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use mp_storage::fileitem::{FileItem, LOCAL};
use mp_storage::instances::StorageSnapshot;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::admission::{AdmitRequest, TransferAdmissions};
use crate::error::{TransferError, TransferResult};
use crate::model::{TransferAdmission, TransferPlanningInput};
use crate::planner::build_planning_input;
use crate::task::TransferTask;

/// 执行租约时长（秒，`_WORKER_LEASE_SECONDS`）。
pub const WORKER_LEASE_SECONDS: i64 = 120;
/// 续期周期（秒，`_LEASE_HEARTBEAT_INTERVAL_SECONDS`）。
pub const LEASE_HEARTBEAT_INTERVAL_SECONDS: u64 = 30;
/// 恢复轮询周期（秒，`_RECOVERY_POLL_INTERVAL_SECONDS`）。
pub const RECOVERY_POLL_INTERVAL_SECONDS: u64 = 15;
/// 单轮恢复最多认领的任务数（`_RECOVERY_CLAIM_LIMIT`）。
pub const RECOVERY_CLAIM_LIMIT: usize = 100;
/// 恢复失败（如源所在挂载断开）的任务多久后再试；期间不挡住后面的任务。
const RECOVERY_RETRY_DELAY: Duration = Duration::from_mins(5);
/// 宿主关闭时释放剩余租约的原因。
pub const CLOSE_RELEASE_ERROR: &str = "整理宿主关闭，释放未结算任务租约";

fn lease_duration() -> Duration {
    Duration::from_secs(WORKER_LEASE_SECONDS.unsigned_abs())
}

#[derive(Debug, Default)]
struct LeaseState {
    /// 任务 → (令牌, 本地期限)。
    owned: HashMap<String, (String, Instant)>,
    /// 已被执行队列接收的 (任务, 令牌)。
    queued: HashSet<(String, String)>,
    /// 暂缓恢复的任务与可再试的时间。
    postponed: HashMap<String, Instant>,
}

/// 本进程的租约镜像与持久租约操作。
#[derive(Debug, Clone)]
pub struct TransferLeases {
    admissions: TransferAdmissions,
    owner_id: String,
    state: Arc<Mutex<LeaseState>>,
    freed: Arc<Notify>,
}

impl TransferLeases {
    /// 用准入仓储与本进程的 worker 标识创建。
    #[must_use]
    pub fn new(admissions: TransferAdmissions, owner_id: impl Into<String>) -> Self {
        Self {
            admissions,
            owner_id: owner_id.into(),
            state: Arc::default(),
            freed: Arc::default(),
        }
    }

    /// 准入仓储。
    #[must_use]
    pub fn admissions(&self) -> &TransferAdmissions {
        &self.admissions
    }

    /// 本进程的 worker 标识。
    #[must_use]
    pub fn owner_id(&self) -> &str {
        &self.owner_id
    }

    fn state(&self) -> MutexGuard<'_, LeaseState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 当前持有的租约数。
    #[must_use]
    pub fn owned_count(&self) -> usize {
        self.state().owned.len()
    }

    /// 当前持有租约的任务标识（排序后）。
    #[must_use]
    pub fn owned_task_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.state().owned.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// 指定任务当前镜像的令牌。
    #[must_use]
    pub fn owned_token(&self, task_id: &str) -> Option<String> {
        self.state()
            .owned
            .get(task_id)
            .map(|(token, _)| token.clone())
    }

    /// `register_claimed_admission`：把仓储 claim 加入续期集合。
    ///
    /// # Errors
    ///
    /// claim 不属于本进程或缺少令牌时返回 [`TransferError::LeaseLost`]。
    pub fn register_claimed(&self, admission: &TransferAdmission) -> TransferResult<()> {
        let Some(token) = admission
            .lease_token
            .as_deref()
            .filter(|token| !token.is_empty())
            .filter(|_| admission.lease_owner.as_deref() == Some(self.owner_id.as_str()))
        else {
            return Err(TransferError::lease_lost(format!(
                "整理任务 claim 投影无效：{}",
                admission.task_id
            )));
        };
        self.state().owned.insert(
            admission.task_id.clone(),
            (token.to_owned(), Instant::now() + lease_duration()),
        );
        Ok(())
    }

    /// `bind_claimed_admission`：校验 claim 投影并把令牌绑定到执行任务。
    ///
    /// # Errors
    ///
    /// 任务标识不符或 claim 无效时返回 [`TransferError::LeaseLost`]。
    pub fn bind_claimed(
        &self,
        task: &mut TransferTask,
        admission: &TransferAdmission,
    ) -> TransferResult<()> {
        if task.admission_task_id() != Some(admission.task_id.as_str()) {
            return Err(TransferError::lease_lost(format!(
                "整理任务 claim 投影无效：{}",
                admission.task_id
            )));
        }
        self.register_claimed(admission)?;
        task.bind_execution_lease(
            admission.lease_owner.as_deref().unwrap_or_default(),
            admission.lease_token.as_deref().unwrap_or_default(),
        )
    }

    /// `forget_owned_lease`：仅在令牌仍匹配时移除镜像，并撤销入队登记。
    pub fn forget(&self, task_id: &str, lease_token: &str) {
        let mut state = self.state();
        if state
            .owned
            .get(task_id)
            .is_some_and(|(token, _)| token == lease_token)
        {
            state.owned.remove(task_id);
            self.freed.notify_one();
        }
        state
            .queued
            .remove(&(task_id.to_owned(), lease_token.to_owned()));
    }

    /// 等到有租约释放（执行名额空出）。
    pub async fn freed(&self) {
        self.freed.notified().await;
    }

    /// 暂缓恢复指定任务，让后面的任务先走。
    pub fn postpone(&self, task_id: &str) {
        self.state()
            .postponed
            .insert(task_id.to_owned(), Instant::now() + RECOVERY_RETRY_DELAY);
    }

    fn postponed(&self) -> Vec<String> {
        let now = Instant::now();
        let mut state = self.state();
        state.postponed.retain(|_, until| *until > now);
        state.postponed.keys().cloned().collect()
    }

    /// `owns_lease`：镜像是否仍持有指定令牌。
    #[must_use]
    pub fn owns(&self, task_id: &str, lease_token: Option<&str>) -> bool {
        let Some(lease_token) = lease_token.filter(|token| !token.is_empty()) else {
            return false;
        };
        self.state()
            .owned
            .get(task_id)
            .is_some_and(|(token, _)| token == lease_token)
    }

    /// 执行队列接收了持有该租约的任务（`_queued_lease_tokens.add`）。
    pub fn mark_queued(&self, task_id: &str, lease_token: &str) {
        self.state()
            .queued
            .insert((task_id.to_owned(), lease_token.to_owned()));
    }

    /// 执行队列完成该任务（`_queued_lease_tokens.discard`）。
    pub fn unmark_queued(&self, task_id: &str, lease_token: &str) {
        self.state()
            .queued
            .remove(&(task_id.to_owned(), lease_token.to_owned()));
    }

    /// `is_claimed_task_enqueued`：claim 是否已被执行队列接收。
    #[must_use]
    pub fn is_enqueued(&self, task_id: &str, lease_token: &str) -> bool {
        self.state()
            .queued
            .contains(&(task_id.to_owned(), lease_token.to_owned()))
    }

    /// `assert_owned_lease`：拒绝无令牌、已过本地期限或已被续期判失效的任务推进（预览除外）。
    ///
    /// # Errors
    ///
    /// 租约无效时返回 [`TransferError::LeaseLost`]；本地期限已过时同时放弃镜像。
    pub fn assert_owned(&self, task: &TransferTask) -> TransferResult<()> {
        if task.is_preview() {
            return Ok(());
        }
        let (Some(task_id), Some(lease_token)) = (
            task.admission_task_id().filter(|id| !id.is_empty()),
            task.lease_token().filter(|token| !token.is_empty()),
        ) else {
            return Err(TransferError::lease_lost(
                "整理任务缺少当前进程的有效执行租约",
            ));
        };
        if task.lease_owner() != Some(self.owner_id.as_str()) {
            return Err(TransferError::lease_lost(
                "整理任务缺少当前进程的有效执行租约",
            ));
        }
        let mut state = self.state();
        match state.owned.get(task_id) {
            Some((token, deadline)) if token == lease_token && *deadline > Instant::now() => Ok(()),
            current => {
                if current.is_some_and(|(token, _)| token == lease_token) {
                    state.owned.remove(task_id);
                }
                Err(TransferError::lease_lost(format!(
                    "整理任务租约已经失效：{task_id}"
                )))
            }
        }
    }

    /// `heartbeat_owned_leases`：续期全部镜像中的租约。
    pub async fn heartbeat_owned(&self) {
        let owned: Vec<(String, String, Instant)> = self
            .state()
            .owned
            .iter()
            .map(|(task_id, (token, deadline))| (task_id.clone(), token.clone(), *deadline))
            .collect();
        if owned.is_empty() {
            return;
        }
        let leases: Vec<(String, String)> = owned
            .iter()
            .map(|(task_id, token, _)| (task_id.clone(), token.clone()))
            .collect();
        let renewed = match self
            .admissions
            .heartbeat_many(&leases, WORKER_LEASE_SECONDS)
            .await
        {
            Ok(renewed) => renewed,
            Err(error) => {
                tracing::error!("整理任务租约续期失败（{} 个）：{error}", owned.len());
                for (task_id, lease_token, deadline) in owned {
                    if Instant::now() >= deadline {
                        self.forget(&task_id, &lease_token);
                        tracing::error!("整理任务租约续期持续失败并已超过本地期限：{task_id}");
                    }
                }
                return;
            }
        };
        for (task_id, lease_token, _) in owned {
            if !renewed.contains(&task_id) {
                // 续期期间刚好执行完的任务已经放弃了镜像，不算失效。
                if self.owns(&task_id, Some(&lease_token)) {
                    self.forget(&task_id, &lease_token);
                    tracing::error!("整理任务租约已失效或被接管：{task_id}");
                }
                continue;
            }
            let mut state = self.state();
            if let Some(current) = state.owned.get_mut(&task_id)
                && current.0 == lease_token
            {
                current.1 = Instant::now() + lease_duration();
            }
        }
    }

    /// `release_admission_claim`：释放尚未绑定或成功入队的 claim（失败只记日志）。
    pub async fn release_admission(&self, admission: &TransferAdmission, error: Option<&str>) {
        let Some(lease_token) = admission.lease_token.as_deref().filter(|t| !t.is_empty()) else {
            return;
        };
        if let Err(release_error) = self
            .admissions
            .release_claim(&admission.task_id, lease_token, error)
            .await
        {
            tracing::error!(
                "释放恢复任务租约失败：{} - {release_error}",
                admission.task_id
            );
        }
        self.forget(&admission.task_id, lease_token);
    }

    /// `release_task_claim`：按任务令牌释放未到终态的 claim，返回是否释放成功。
    pub async fn release_task(&self, task: &TransferTask, error: Option<&str>) -> bool {
        let (Some(task_id), Some(lease_token)) = (
            task.admission_task_id().filter(|id| !id.is_empty()),
            task.lease_token().filter(|token| !token.is_empty()),
        ) else {
            return false;
        };
        let released = match self
            .admissions
            .release_claim(task_id, lease_token, error)
            .await
        {
            Ok(released) => released,
            Err(release_error) => {
                tracing::error!("释放整理任务租约失败：{task_id} - {release_error}");
                false
            }
        };
        self.forget(task_id, lease_token);
        released
    }

    /// `release_all_owned_leases`：关闭时释放全部剩余租约。
    pub async fn release_all(&self, error: &str) {
        let owned: Vec<(String, String)> = self
            .state()
            .owned
            .iter()
            .map(|(task_id, (token, _))| (task_id.clone(), token.clone()))
            .collect();
        for (task_id, lease_token) in owned {
            if let Err(release_error) = self
                .admissions
                .release_claim(&task_id, &lease_token, Some(error))
                .await
            {
                tracing::error!("关闭时释放整理任务租约失败：{task_id} - {release_error}");
            }
            self.forget(&task_id, &lease_token);
        }
    }

    /// `claim_recovery_batch`：按执行并发度认领当前可安全占用的恢复租约槽位。
    ///
    /// # Errors
    ///
    /// 数据库错误原样返回。
    pub async fn claim_recovery_batch(
        &self,
        transfer_threads: usize,
    ) -> TransferResult<Vec<TransferAdmission>> {
        let capacity = transfer_threads.max(1).saturating_sub(self.owned_count());
        if capacity == 0 {
            return Ok(Vec::new());
        }
        self.admissions
            .claim_recoverable(
                &self.owner_id,
                RECOVERY_CLAIM_LIMIT.min(capacity),
                WORKER_LEASE_SECONDS,
                &self.postponed(),
            )
            .await
    }

    /// `claim_admitted_task`：取得已准入任务的唯一租约并绑定到任务；绑定失败时释放 claim。
    ///
    /// # Errors
    ///
    /// 已被其他 worker 认领或绑定失败时返回 [`TransferError::LeaseLost`]。
    pub async fn claim_admitted(
        &self,
        task: &mut TransferTask,
        task_id: &str,
    ) -> TransferResult<()> {
        let Some(claimed) = self
            .admissions
            .claim_task(task_id, &self.owner_id, WORKER_LEASE_SECONDS)
            .await?
        else {
            return Err(TransferError::lease_lost(format!(
                "整理任务已由其他 worker claim：{task_id}"
            )));
        };
        if let Err(error) = self.bind_claimed(task, &claimed) {
            self.release_admission(&claimed, Some(&error.to_string()))
                .await;
            return Err(error);
        }
        Ok(())
    }

    /// `admit_transfer`：固定存储身份、持久登记源文件并在入队前取得执行租约。
    ///
    /// `snapshot` 为入口已固定的存储身份表；任务已绑定时忽略。
    ///
    /// # Errors
    ///
    /// 源文件身份缺失为 [`TransferError::Invalid`]；准入冲突与租约错误原样返回。
    pub async fn admit_transfer(
        &self,
        task: &mut TransferTask,
        snapshot: Option<StorageSnapshot>,
        build_input: impl FnOnce(&TransferTask) -> TransferResult<TransferPlanningInput>,
    ) -> TransferResult<TransferAdmission> {
        if let Some(snapshot) = snapshot
            && task.needs_storage_identity()
        {
            task.bind_storage_identity(snapshot);
        }
        let storage = task.fileitem.storage.clone().unwrap_or_default();
        let src_path = task.fileitem.path_str().unwrap_or_default().to_owned();
        if storage.is_empty() || src_path.is_empty() {
            return Err(TransferError::invalid("整理任务缺少源文件身份"));
        }
        let planning_input = match task.planning_input() {
            Some(input) => input.clone(),
            None => build_input(task)?,
        };
        task.bind_planning_input(planning_input.clone())?;
        let aliases = task.storage_aliases();
        let legacy = if aliases.len() > 1 {
            &aliases[1..]
        } else {
            &[]
        };
        let admission = self
            .admissions
            .admit(AdmitRequest {
                storage: &storage,
                src_path: &src_path,
                planning_input: &planning_input,
                replace_inactive: task.manual == Some(true),
                legacy_storages: legacy,
            })
            .await?;
        task.bind_admission_task_id(admission.task_id.clone());
        self.claim_admitted(task, &admission.task_id).await?;
        Ok(admission)
    }

    /// 整理链入口的准入（Python `do_transfer` → `_build_transfer_tasks` 的
    /// `bind_planning_input(__build_planning_input(task, cleanup_dest_fileitem=...))` 与
    /// `put_to_queue` 的 `admit_transfer`）：冻结规划输入、持久登记源文件并取得执行租约。
    ///
    /// `task` 须已带有识别得到的元数据/媒体信息与请求参数；`snapshot` 为本轮请求固定的存储身份表；
    /// `cleanup_dest_fileitem` 只给批次中第一个非预览任务（显式重做时待清理的旧目标）。
    /// 预览任务不准入，返回 `None`。
    ///
    /// # Errors
    ///
    /// 同 [`Self::admit_transfer`]。
    pub async fn admit_task(
        &self,
        task: &mut TransferTask,
        snapshot: Option<StorageSnapshot>,
        cleanup_dest_fileitem: Option<&FileItem>,
    ) -> TransferResult<Option<TransferAdmission>> {
        if task.is_preview() {
            return Ok(None);
        }
        if let Some(snapshot) = snapshot
            && task.needs_storage_identity()
        {
            task.bind_storage_identity(snapshot);
        }
        let input = build_planning_input(task, cleanup_dest_fileitem)?;
        task.bind_planning_input(input)?;
        self.admit_transfer(task, None, |_| {
            Err(TransferError::planning_state("整理任务缺少规划输入"))
        })
        .await
        .map(Some)
    }

    /// `_filter_automatic_pending_transfers` 的单项判定：源文件（含旧类型别名）已有持久任务时返回其标识，
    /// 自动发现（目录监控、下载器轮询）据此跳过，由原任务继续处理。
    ///
    /// # Errors
    ///
    /// 数据库错误原样返回。
    pub async fn pending_task_for(
        &self,
        fileitem: &FileItem,
        snapshot: Option<&StorageSnapshot>,
    ) -> TransferResult<Option<String>> {
        let storage = fileitem
            .storage
            .clone()
            .filter(|storage| !storage.is_empty())
            .unwrap_or_else(|| LOCAL.to_owned());
        let Some(path) = fileitem.path_str() else {
            return Ok(None);
        };
        let aliases = snapshot.map_or_else(|| vec![storage.clone()], |s| s.get_aliases(&storage));
        for alias in aliases {
            if let Some(task_id) = self
                .admissions
                .get_task_id_by_identity(&alias, path)
                .await?
            {
                return Ok(Some(task_id));
            }
        }
        Ok(None)
    }

    /// `claim_task_for_execution`：校验已有租约，或为未认领任务补取唯一租约（预览除外）。
    ///
    /// # Errors
    ///
    /// 同 [`Self::admit_transfer`] 与 [`Self::assert_owned`]。
    pub async fn claim_for_execution(
        &self,
        task: &mut TransferTask,
        snapshot: Option<StorageSnapshot>,
        build_input: impl FnOnce(&TransferTask) -> TransferResult<TransferPlanningInput>,
    ) -> TransferResult<()> {
        if task.is_preview() {
            return Ok(());
        }
        if task.lease_token().is_some_and(|token| !token.is_empty()) {
            return self.assert_owned(task);
        }
        match task.admission_task_id().filter(|id| !id.is_empty()) {
            None => self
                .admit_transfer(task, snapshot, build_input)
                .await
                .map(|_| ()),
            Some(task_id) => {
                let task_id = task_id.to_owned();
                self.claim_admitted(task, &task_id).await
            }
        }
    }
}
