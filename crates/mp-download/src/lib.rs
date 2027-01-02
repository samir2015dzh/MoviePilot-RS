//! MoviePilot 下载领域（Python `app/application/download/` 与 `app/chain/download/`）。
//!
//! - [`runtime`]：已装配的下载器模块（`ChainBase` 的下载器入口），改动任务的调用持 [`locks`] 的任务锁；
//! - [`tasks`]：`DownloadTaskService`、`DownloadTaskMutationService`（查询、启停、删除、高级修改）；
//! - [`organization`]：已有任务的识别、归类与 qBittorrent 根目录重命名；
//! - [`history`]：下载历史读取端口；
//! - [`submission`]：单个下载提交链（`download_single`）与下载三主题的 Outbox 处理器（工单 #56）；
//! - [`batch`]：批量下载四阶段与缺集记账（工单 #58）；
//! - [`existence`]：媒体存在性与缺集计算（`get_no_exists_info`，工单 #58）；
//! - [`pending`]：待确认下载的查询、清理与核对（按哈希复核、转正结算、过期释放；工单 #57）；
//! - [`records`]：下载待确认与失败记录的规则（键、指纹、冷却时间、载荷序列化与还原），以及下载成功结算
//!   的原子写入（历史、文件与 `download.added*` 三个 Outbox 主题同事务）。仓储本身在
//!   [`mp_history::download_pending`] 与 [`mp_history::download_failure`]。
//!
//! 与 Python 的差异：下载器任务锁按条带分段的 `tokio` 互斥锁实现（同一任务内按哈希可重入），
//! 只在本进程内生效，与 Python 相同。

pub mod batch;
pub mod existence;
pub mod history;
pub mod locks;
pub mod organization;
pub mod pending;
pub mod records;
pub mod runtime;
mod source_deleted;
pub mod submission;
pub mod tasks;
pub mod unsaved;
pub mod validation;

pub use batch::{
    BatchHooks, BatchOptions, BatchOutcome, BatchPort, NoExists, NotExistMediaInfo, SubmitterBatch,
    batch_download,
};
pub use existence::{ExistenceSource, NoExistsOptions, get_no_exists_info};
pub use history::DownloadHistoryLookup;
pub use locks::{DOWNLOADER_TASK_LOCKS, KeyedLocks};
pub use organization::{
    ClassifyRequest, OrganizeError, RecognizeQuery, SourceRecognizer, organize_existing_source,
};
pub use pending::{ConfirmedPendingDownload, PendingReconciliationResult};
pub use runtime::DownloaderRuntime;
