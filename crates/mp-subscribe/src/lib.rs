//! 订阅仓储与规则（Python `app/application/subscription/`、`app/db/oper/subscribe*.py` 与
//! `app/db/adapters/subscription*.py`）。
//!
//! - [`model`]：活动订阅与订阅历史快照、写入字段白名单、媒体身份；
//! - [`repository`] / [`history`] / [`activity`]：`subscribe`、`subscribehistory`、`subscribeactivity`
//!   三张表的仓储，函数接收调用方连接，事务边界由调用方决定；
//! - [`round`]：一轮搜索、匹配或刷新的活动累计、恢复与收口（#78）；
//! - [`scope`]：把一次处理的日志归集到该订阅的日志文件（#78）；
//! - [`service`]：新增、修改、状态、重置、删除、按媒体身份删除、完成与历史删除等写命令；业务写入、
//!   活动与 Outbox 意图在同一事务提交，提交后按稳定事件键投递；
//! - [`chain`]：订阅链的依赖与端口；[`create`] 识别媒体并新增订阅，[`metadata`] 检查元数据与总集数，[`missing`]
//!   计算订阅当前目标的缺集；
//! - [`completion`]：下载记录、待确认下载结算与完成判定；[`policy`] 提交下载前复核候选；[`progress`] 缺集重算与整理
//!   入库后的同步；[`references`] 站点与规则组引用清理；
//! - [`candidates`]：共享候选的身份索引与保守路由；[`matching`] 预识别候选、确定订阅目标，并按站点、身份、季集、筛选
//!   条件与规则组匹配单条订阅（#81，搜索 #82 共用）；[`selection`] 订阅生效的站点、附加参数与规则组；
//! - [`lookup`]：以共同 TMDB 身份确认跨来源订阅；
//! - [`query`] / [`view`]：公开视图、列表与定位查询、定时搜索到期判断；
//! - [`priority`]：洗版优先级、按集优先级与缺集计算规则；
//! - [`outbox`]：订阅各主题的 Outbox 处理器；
//! - [`meta`]：订阅元数据与媒体类型归一。
//!
//! 端口：身份投影 [`lookup::IdentityProjector`] 由启动流程接入识别链（#77）；执行状态
//! [`view::ExecutionStatusSource`] 由 `mp-subscribe-queue` 实现（#75）；下载 [`chain::SubscriptionDownloads`] 与文件明细
//! [`files::FileSources`] 由 `mp-api` 实现；新订阅的自动搜索 [`chain::NewSubscriptionSearch`] 由
//! `mp-subscribe-search` 的 `SearchScheduler` 写入搜索队列。

pub mod activity;
pub mod candidates;
pub mod chain;
pub mod completion;
pub mod create;
pub mod error;
pub mod files;
pub mod history;
pub mod lookup;
pub mod matching;
pub mod meta;
pub mod metadata;
pub mod missing;
pub mod model;
pub mod outbox;
pub mod page;
pub mod policy;
pub mod priority;
pub mod progress;
pub mod query;
pub mod references;
pub mod repository;
pub mod round;
pub mod scope;
pub mod selection;
pub mod service;
mod sql;
pub mod view;

pub use chain::SubscribeChain;
pub use error::{SubscribeError, SubscribeResult, redact};
pub use model::{
    SubscriptionHistoryPatch, SubscriptionHistorySnapshot, SubscriptionIdentity, SubscriptionPatch,
    SubscriptionSnapshot,
};
pub use service::{SubscriptionActor, SubscriptionService};
