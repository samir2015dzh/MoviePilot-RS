//! 整理状态机二：执行与结算（工单 #47）。
//!
//! 对应 Python `app/application/transfer/execution.py`（步骤意图、证据、执行检查点与人工复核投影）、
//! `app/db/adapters/transfer/execution.py`（执行仓储）、`app/chain/transfer/execution.py`（持久步骤 runner）、
//! `app/modules/filemanager/transhandler.py`（冻结计划执行与覆盖模式）、`app/chain/transfer/settlement.py`
//! （结算命令与原子结算）以及 `app/chain/transfer/checkpoint.py` 的 `restore_planned_task`。
//!
//! 入口是 [`executor::TaskExecutor::execute`]：输入一个已由 #46（`mp-transfer`）准入、规划并取得租约的
//! 任务（`task_id` 与租约令牌），按冻结计划逐步执行外部操作，结果与整理历史、结算回执在同一事务中提交；
//! 异常按 `__handle_transfer_execution_error` 收口（隔离为人工复核或丢弃冲突任务）。
//!
//! 模块划分：
//! - [`model`]/[`identity`]：状态枚举、步骤意图与证据、执行检查点及其规范 JSON 与指纹；
//! - [`store`]/[`repository`]：执行仓储（步骤与任务状态的 CAS 条件更新、租约 fencing、人工复核）；
//! - [`runner`]：持久步骤 runner（遗留 STARTED 步骤按外部观测恢复，故障注入点供崩溃验收使用）；
//! - [`plan`]/[`handler`]：冻结计划视图与本地存储上的执行（复制/移动/链接、覆盖、附加文件、版本清理）；
//! - [`facts`]/[`settlement`]/[`transferinfo`]：整理历史写入事实、结算命令与 `TransferInfo`；
//! - [`feedback`]：对外错误文案（`public_error_message`/`_public_transfer_message`，#48 复用）；
//! - [`executor`]：执行、结算与收口编排，[`settlement::SettlementEffects`]（结算事务内附加写入，#48 outbox，
//!   经 [`settlement::SettlementEventContext`] 取得计划、源文件、整理结果与覆盖裁定以选择主题并生成载荷）与
//!   [`executor::TransferFollowup`]（结算提交后的通知、AI 接管、刮削与下载器联动，由 #46/#48 与下载器接入）。
//!
//! 与 Python 版的有意差异：
//! - 只接入本地存储（远程存储、插件存储与存储提供方插件不可用），不经 FUSE/文件系统代理；
//! - 整理拦截与覆盖检查事件没有插件处理器，按“放行”处理；
//! - 大小写折叠用 Unicode 小写近似 `str.casefold`；
//! - 旧版 provider 计划（无冻结步骤列表的历史计划）不支持，按计划损坏收口；
//! - [`error::ExecError::Runtime`] 不区分 Python `RuntimeError` 的子类；
//! - 准入冲突（`TransferAdmissionConflictError`）的公开文案属于 #46 准入，不在本 crate；
//! - 结算提交后的动作（通知、AI 接管、作业视图、刮削、下载器标记与移动清理）只经 [`executor::TransferFollowup`]
//!   钩子暴露，本 crate 不实现；下载器打标签与移动删种在 `mp-transfer-flow::downloader`（#59），
//!   `DownloadFileDeleted` 事件的删种由主程序接到下载器运行时（#59）；
//! - 定时 `transfer` 作业、整理队列与 `do_transfer` 入口（候选收集、识别与准入前构建任务）不在本 crate。

pub mod error;
pub mod executor;
pub mod facts;
pub mod feedback;
pub mod handler;
pub mod identity;
pub mod model;
pub mod plan;
pub mod repository;
pub mod runner;
pub mod settlement;
pub mod store;
pub mod transferinfo;

pub use error::{ExecError, ExecResult};
