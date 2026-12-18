//! 整理仓储层与整理历史（工单 #45；对应 Python `app/db/oper/transferhistory.py`、
//! `app/db/oper/downloadhistory.py`、`app/db/oper/transferpending.py`、`app/db/oper/transferexecutionstep.py`、
//! `app/db/oper/transfersettlementreceipt.py`、`app/db/adapters/transfer/aiqueue.py` 的持久化部分，以及
//! `app/application/history/*` 与 `app/application/transfer/{feedback,history,recovery}.py` 的历史应用层）。
//!
//! 命名为 `mp-history` 而不是按表拆成多个仓储 crate：历史的删除与清空要在同一事务里同时读写
//! `transferpending`、`transferexecutionstep` 与 `transferhistory`（放弃失败任务、放弃损坏任务、只清空
//! 没有持久回执的旧历史），拆开会形成循环依赖。整理执行运行时（#46/#47）在其上另建 crate。
//!
//! 仓储（每个函数接收 `&mut PgConnection`，由调用方决定事务边界；SQL 与 Python 适配器逐条对应）：
//!
//! - [`transfer_history`]：`transferhistory` 的查询、分页、统计、替换写入、结算 upsert、外部登记插入与删除。
//! - [`download_history`]：`downloadhistory`、`downloadfiles` 的查询、新增、删除与文件状态标记。
//! - [`download_pending`]、[`download_failure`]（#54）：待确认下载记录与下载失败冷却台账（规则在 `mp-download`）。
//! - [`pending`]：`transferpending` 的准入、按租约 CAS 认领、心跳、释放、失败投影与终态删除。
//! - [`step`]、[`receipt`]：执行步骤与结算回执（回执修订号连续递增校验）。
//! - [`aiqueue`]：`transferaiqueue` 的入队、按租约认领、回放与按令牌结算（只含持久化部分）；连接版函数
//!   可与 Outbox 暂存放进同一调用方事务，[`aiqueue::AiQueueRepository`] 保留独立短事务的用法。
//!
//! 应用层：
//!
//! - [`projection`]：历史快照与接口 DTO（失败阶段、恢复动作、重试计数与耗尽判定的派生）。
//! - [`retry`]：失败重试计数缓存（按文件版本指纹重置）、重试门禁与最大重试次数。
//! - [`feedback`]：失败原因到用户可操作阶段的分类。
//! - [`query`]：整理/下载历史列表（标题通配与 jieba 分词检索）、按日统计与本月媒体统计。
//! - [`write`]：整理成功、失败历史的写入投影。
//! - [`mutation`]、[`media_delete`]：删除（可选删除源/目标媒体文件及空目录）、清空、清理确认。
//! - [`recovery`]：放弃失败任务、放弃损坏任务、重新规划的持久层前置校验。
//! - [`registration`]：外部已完成整理的事实核验与不可覆盖登记。
//!
//! 时间文本格式与 Python 相同：历史 `date` 为宿主本地 `%Y-%m-%d %H:%M:%S`，租约为 UTC
//! `%Y-%m-%d %H:%M:%S.%f`，AI 队列为 UTC `isoformat(timespec="microseconds")`；时区经
//! [`clock::HistoryClock`] 注入。契约基准 `contracts/history/*.json` 由 `scripts/export_history_contract.py`
//! 在临时 PostgreSQL 上运行 Python 仓储、服务与接口导出，本 crate 与 `mp-api` 的测试逐项回放。
//!
//! # 与 Python 版的有意差异
//!
//! - 重新规划（`POST /history/transfer/{id}/replan`）只执行持久层前置校验（历史与结算版本、任务存在、
//!   取得恢复权、计划检查点字段）；冻结计划（`TransferPlanCheckpoint`）的解析与规划输入改写随整理执行
//!   核心（#46）移植，此前通过前置校验的请求在回滚后返回 [`recovery::REPLAN_UNAVAILABLE`]。
//! - 删除整理记录时源文件已删除的 `DownloadFileDeleted` 事件只作为结果载荷返回，事件总线随插件与
//!   事件系统移植后再投递。
//! - 只接入本地存储：其他存储的文件查询为空、删除不执行，与没有对应存储模块时的 Python 结果相同；
//!   外部登记对非本地存储按“无法确认存储文件状态”拒绝。
//! - 历史 JSON 快照转文件项时字段类型不符即视为无效快照（Python pydantic 抛出异常后同样按
//!   “删除失败”处理）。
//! - `get_by_*` 等 `int` 主键参数超出 `int4` 范围时直接视为不存在（Python 交给数据库比较，结果相同）。
//! - 失败重试计数缓存为进程内缓存，与 Python `TTLCache` 相同不跨进程共享。
//!
//! # 留待后续工单
//!
//! - #46：`TransferPlanCheckpoint`/执行快照的解析与校验、`request_replan` 的规划输入改写、
//!   `request_retry`、人工复核、损坏任务的租约内清理（`discard_corrupt_task`）、执行步骤的准备与提交。
//! - #47：由 `MetaInfo`/`MediaInfo`/`TransferInfo` 提取 [`write`] 所需事实、整理链调用历史写入与重试门禁、
//!   `POST /transfer/manual/history`、结算回执与历史的联合结算事务。
//! - #48：AI 队列服务（Outbox 投递、Webhook、接管校验）与相关接口。

pub mod aiqueue;
pub mod clock;
pub mod download_failure;
pub mod download_history;
pub mod download_pending;
pub mod error;
pub mod feedback;
pub mod media_delete;
pub mod mutation;
pub mod pending;
pub mod projection;
pub mod py;
pub mod query;
pub mod receipt;
pub mod recovery;
pub mod registration;
pub mod retry;
pub mod step;
pub mod transfer_history;
pub mod write;

pub use clock::HistoryClock;
pub use error::{HistoryError, HistoryResult};
pub use media_delete::MediaFileDeleter;
pub use mutation::{DeleteResult, MutationResult, TransferHistoryMutation};
pub use projection::{DownloadHistorySnapshot, TransferHistorySnapshot};
pub use recovery::{DiscardResult, ReplanRequest, TransferRecovery};
pub use registration::{
    RegistrationActor, RegistrationDeclaration, RegistrationError, RegistrationResult,
    TransferRegistration,
};
pub use retry::{FailedRetryCache, RetryPolicy};
