//! 整理工作流入口与整理队列（工单 #50）。
//!
//! 对应 Python `app/chain/transfer/{workflow,queue,filter,request,format,records,history}.py` 与
//! `app/application/transfer/{workflow,jobs}.py`：一次整理请求从源文件出发，经存储身份绑定、候选收集、
//! 历史闸门、元数据构造、识别、#46（`mp-transfer`）准入与规划、#47（`mp-transfer-exec`）执行与结算，
//! 产出与 Python `do_transfer` 同形的提交结果。
//!
//! # 入口
//!
//! [`workflow::TransferFlow::do_transfer`]（目录监控经 [`intake::FlowIntake`] 调用此入口）：
//!
//! ```ignore
//! pub async fn do_transfer(
//!     self: &Arc<Self>,
//!     request: TransferRequest,
//!     continue_callback: Option<ContinueFn>,
//! ) -> FlowResult<WorkflowResult>
//! ```
//!
//! 返回的 future 是 `Send` 的（内部在独立阻塞线程上驱动，见 [`detach`]），可直接在 axum 处理器或
//! `tokio::spawn` 中等待。
//!
//! 目录监控/下载器轮询等自动发现使用 [`workflow::TransferRequest::new`]（后台、非手动、非预览，
//! 已有持久任务的源文件跳过）；手动整理设置 `manual`、`background` 等字段。
//!
//! # 模块
//! - [`format`]：集数定位模板（`FormatParser`）；
//! - [`files`]/[`candidates`]：文件规则、候选收集与下载历史关联；
//! - [`meta`]：逐文件元数据构造与附加文件继承；
//! - [`recognizer`]：识别端口（由 `mp-api` 以识别链实现）；
//! - [`jobs`]：整理作业视图（`/transfer/queue`、`/transfer/queue/page` 的数据来源，含外部接管任务的失活清理）；
//! - [`submission`]：提交回执与返回结果；
//! - [`workflow`]：请求工作流与单任务执行（识别、规划、执行、收口）；
//! - [`queue`]：后台整理队列、worker 与恢复回放下游（[`queue::QueueSink`] 实现 `ReplaySink`）；
//! - [`scrape`]：整理批次的登记与收口，成功通知的释放与 `metadata.scrape` 事件（#113）；
//! - [`intake`]：目录监控的整理准入（`mp-monitor` 的 `TransferIntake`）。
//!
//! 契约基准：`contracts/transfer_workflow/{units,jobs,workflow}.json` 由 `scripts/export_transfer_workflow_contract.py`
//! 驱动 Python 实现导出，本 crate 的测试逐项回放；`tests/flow_e2e.rs` 在临时媒体库上验证同步、后台队列、
//! 重启恢复与目录监控准入的完整链路。刮削批次对照 `contracts/transfer_scrape/`（`scripts/export_transfer_scrape_contract.py`），
//! 由 `tests/scrape_contract.rs` 逐场景回放。
//!
//! # 与 Python 版的有意差异
//! - 只处理本地存储（远程存储、插件存储不可用）；
//! - 结算事务内的 `transfer.*` 结果事件与结算后的 AI 接管、通知聚合经 [`workflow::FlowDeps`] 的
//!   `effects`/`followup` 端口由宿主接入（生产为 #48 的 `TransferResultEffects`、`TransferResultFollowup`）；
//!   前台手动整理的成功结算不调用后续动作（Python 只对其保持成功通知静默，Rust 版这个端口在成功结算后只处理
//!   成功通知）；作业全部结束时另以作业汇总通知宿主（`__notify`）。未实现：进度条推送；作业视图状态在执行收口时
//!   直接更新；
//! - 整理批次（[`scrape`]）：构建任务的途中出错时，已登记的前台任务一并移除并关闭批次（Python 不移除，批次一直
//!   留在内存里）；worker 读取配置失败时同样结束批次；停机时丢弃未结束的批次并记日志；
//! - 下载器联动（#59，[`downloader`]）：定时整理只处理本地存储下的下载器任务（远程存储跳过并告警），
//!   本地文件状态读取出错时保留种子；Python `_cleanup_successful_transfer` 读取作业视图任务上不存在的
//!   `username`/`target_directory`（清理失败通知与关闭挂载盘空目录清理时抛 `AttributeError`），Rust 版在作业视图
//!   任务上保存这两项，按 Python 的意图执行；
//! - 队列用 tokio 无界通道与 `TRANSFER_THREADS` 个阻塞线程 worker（各自驱动一个当前线程上的执行 future，
//!   见 [`detach`]）代替线程与 `queue.Queue`；关闭时尚未领取的任务释放租约保留持久登记，由下次启动的恢复调度
//!   重新入队（Python 放回内存队列，进程退出后同样依赖恢复）；`TRANSFER_THREADS` 与扩展名在启动时读取，
//!   修改后重启生效（Rust 版还没有运行时修改部署配置的入口）；
//! - 非递归目录列举（[`candidates::list_files`]）固定为目录在前、同类按路径字节序：Python 按 `os.scandir`
//!   的文件系统枚举顺序，回执/入队顺序与附加文件归属的主文件因文件系统而异；契约导出把 Python 侧固定为同一顺序；
//! - 后台入队时，准入与认领两步之间刚登记的任务可能被本进程的恢复调度先认领（Python 同样存在这一竞争，
//!   提交回执报“未能加入整理队列”，任务仍由恢复调度执行）；这里视为已接收，见 [`queue`]；
//! - 重新整理（#88，[`redo`]）：Python 对已成功的记录先删除旧目标文件，再因“已整理过”跳过整理，却回报成功，媒体库里
//!   的文件就此丢失；Rust 版明确要求重新整理，不会丢文件；
//! - 识别（TMDB/豆瓣/Bangumi 查询、图片补全）经 [`recognizer::FlowRecognizer`] 端口，契约测试以固定识别结果驱动；
//! - 契约测试以 [`workflow::FlowDeps::queue_probe`] 替换入队（Python 契约替换 `put_to_queue`），生产装配不设置；
//! - 作业视图保留队列页面需要的媒体摘要（`TransferQueueMediaData`）与作业创建时的媒体来源
//!   （[`jobs::JobOrigin`]）；完整的 `GET /transfer/queue`（`TransferJob`）由 `mp-transfer-manual`（#51）据此投影。

pub mod candidates;
pub mod detach;
pub mod downloader;
pub mod error;
pub mod files;
pub mod format;
pub mod intake;
pub mod jobs;
pub mod meta;
pub mod queue;
pub mod recognizer;
pub mod redo;
pub mod scrape;
pub mod submission;
pub mod workflow;

pub use error::{FlowError, FlowResult};
pub use workflow::{TransferFlow, TransferRequest};
