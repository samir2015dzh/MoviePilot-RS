//! 订阅搜索的执行（工单 #82；Python `app/chain/search/scan.py`、`app/chain/subscribe/search.py` 与
//! `searchtask.py`）。
//!
//! 入口（接口、新订阅、定时任务）只把订阅写进 [`mp_subscribe_queue`] 的持久队列，由消费者逐个认领执行：
//!
//! - [`submit`]：手动搜索与新订阅的入队；
//! - [`consumer`]：定时检查的入队、消费与恢复；
//! - `task`：一条任务从认领到收口；
//! - `execution`：取消、时限、续租与提交下载前的核验；
//! - `process`、`filter`：一条订阅的目标准备、候选筛选、提交与完成对账；
//! - [`scan`]：逐页搜索、检查点与择优。
//!
//! # 不重复下载
//!
//! 同一任务可能因进程退出或租约过期被重复执行，由四层保证不重复提交：
//!
//! 1. 每页的结果先写检查点再择优，已提交的目标与处理过的候选随检查点恢复；
//! 2. 提交一批前重读订阅并重新核对媒体库、下载记录与待确认的提交，缺集未知时不下载；
//! 3. 添加下载前持有下载器的任务锁，续租成功并确认订阅没有被取消、暂停、删除或修改；
//! 4. 下载器中已有的相同任务不重复添加（见 `mp-download` 的提交链）。
//!
//! 失去租约的执行者写不了检查点，也收不了任务。

pub mod consumer;
pub mod error;
mod execution;
mod filter;
mod process;
mod record;
pub mod scan;
pub mod submit;
mod task;

pub use consumer::{LogNotifier, SearchNotifier, SearchRequest, SubscriptionSearch};
pub use error::{SearchFailure, SearchOutcome};
pub use process::Monotonic;
pub use submit::{SearchScheduler, SearchSubmission};
