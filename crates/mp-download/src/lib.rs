//! 下载任务应用层（Python `app/application/download/` 与 `app/chain/download/tasks.py`）。
//!
//! - [`runtime`]：已装配的下载器模块（`ChainBase` 的下载器入口），改动任务的调用持 [`locks`] 的任务锁；
//! - [`tasks`]：`DownloadTaskService`、`DownloadTaskMutationService`（查询、启停、删除、高级修改）；
//! - [`organization`]：已有任务的识别、归类与 qBittorrent 根目录重命名；
//! - [`history`]：下载历史读取端口。
//!
//! 与 Python 的差异：下载器任务锁按条带分段的 `tokio` 互斥锁实现（同一任务内按哈希可重入），
//! 只在本进程内生效，与 Python 相同。

pub mod history;
pub mod locks;
pub mod organization;
pub mod runtime;
pub mod tasks;
pub mod validation;

pub use history::DownloadHistoryLookup;
pub use locks::{DOWNLOADER_TASK_LOCKS, KeyedLocks};
pub use organization::{
    ClassifyRequest, OrganizeError, RecognizeQuery, SourceRecognizer, organize_existing_source,
};
pub use runtime::DownloaderRuntime;
