//! 订阅刷新（工单 #81；Python `app/chain/subscribe/poll.py`、`refresh.py` 的 `refresh` 与 `match.py` 的批次部分）。
//!
//! - [`schedule`]：按站点的每日时间片、失败冷却与可保存的排程快照；
//! - [`poll`]：首页抓取模式的自动刷新，有限并发访问到期站点，合并后匹配全部订阅；
//! - [`round`]：一轮匹配，逐条订阅取得执行准入、写自己的日志与活动；单条订阅的匹配在
//!   [`mp_subscribe::matching`]；
//! - [`service`]：刷新入口，手动与站点订阅模式立即刷新全部相关站点；
//! - [`ports`]：站点抓取与排程快照的端口。
//!
//! 日志与错误只写站点编号和错误类别，不带请求地址；站点抓取的细节由 `mp-rss` 记录。

pub mod poll;
pub mod ports;
pub mod round;
pub mod schedule;
pub mod service;

pub use ports::{RefreshSites, ScheduleStore};
pub use round::{MatchBatch, MatchRound, MatchShared};
pub use schedule::{RefreshPolicy, RefreshSchedule};
pub use service::{RefreshRequest, RefreshService};
