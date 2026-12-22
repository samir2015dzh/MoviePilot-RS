//! 数据库维护（工单 #94；Python `app/application/{backup,maintenance}.py`、`app/adapters/system/backup/`、
//! `app/db/maintenance.py`）。
//!
//! - [`backup`]：调用 `pg_dump` 创建、校验、列出、删除备份，按天数与份数保留；命令行的离线还原。
//! - [`cleanup`]：按保留天数分批清理消息、历史、失败记录、搜索任务与 Outbox。
//!
//! 接口、定时任务与命令行入口在 `mp-api` 与 `moviepilot`。

pub mod backup;
pub mod cleanup;
mod stop;

pub use stop::StopSignal;

/// 可跨线程的装箱 future。
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;
