//! 数据库备份与离线还原（Python `app/application/backup.py`）。
//!
//! 与 Python 的有意差异（都是收紧）：
//! - 备份目录先打开再按单级文件名操作，不跟随符号链接；链接、目录、管道都不算备份。
//! - 校验与还原把已打开的归档交给 `pg_restore` 的标准输入，校验、发布和还原的是同一个文件，中途换掉路径会失败或没有作用；
//!   Python 每次传路径。`pg_dump` 仍按路径写临时文件：写标准输出时它不能回填目录，归档会多出一份目录且没有数据偏移。
//! - 目标文件名已被占用时换下一个序号，不覆盖。
//! - 除进程内互斥外，还对备份目录加建议锁，命令行与服务同时备份时后到的一方得到同样的「正在执行」。
//! - 子进程有时限，停机时整组结束并回收；客户端版本低于服务端时在执行前就报错。
//! - 文件名中的数字只认 ASCII（Python 的 `\d` 也匹配全角等数字，程序自己不会生成）。

mod files;
mod postgres;
mod process;
mod service;

pub use files::{BackupFiles, BackupName, TemporaryBackup};
pub use postgres::{Connection, PostgresBackup, ServerMajor, server_major};
pub use process::{SystemTools, ToolCommand, ToolOutput, ToolRunner};
pub use service::{
    BackupArtifact, BackupAttempt, BackupBackend, BackupCheck, BackupPolicy, CheckedBackup, Clock,
    DatabaseBackupService, PolicyReader, ServiceOptions,
};

/// 备份操作的失败。文本不含数据库口令与宿主目录。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackupError {
    /// 已有备份在执行（Python `DatabaseBackupInProgressError`）。
    #[error("已有数据库备份任务正在执行")]
    InProgress,
    /// 名称、类型或策略不合法（Python `ValueError`）。
    #[error("{0}")]
    Invalid(String),
    /// 备份不存在（Python `FileNotFoundError`）。
    #[error("数据库备份不存在：{0}")]
    NotFound(String),
    /// 系统正在停止。
    #[error("系统正在停止，数据库备份操作已中断")]
    Stopped,
    /// 其他失败。
    #[error("{0}")]
    Failed(String),
}

impl BackupError {
    fn invalid(text: impl Into<String>) -> Self {
        Self::Invalid(text.into())
    }

    fn failed(text: impl Into<String>) -> Self {
        Self::Failed(text.into())
    }

    /// 文件操作失败：只带操作说明与系统错误，不带路径。
    fn io(action: &str, error: impl Into<std::io::Error>) -> Self {
        Self::Failed(format!("{action}失败：{}", error.into()))
    }
}
