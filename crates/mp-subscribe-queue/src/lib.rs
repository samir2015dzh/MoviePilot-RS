//! 订阅搜索的持久队列与站点预算（工单 #75；Python `app/application/subscription/{execution,sitebudget,status}.py`、
//! `app/application/search/session.py` 与 `app/db/` 下的对应仓储）。
//!
//! - [`queue`]：批次与任务（`subscriptionsearchbatch`、`subscriptionsearchtask`）的入队去重、认领、续租、
//!   推迟、收口、取消与批次汇总；
//! - [`site`]：站点租约、请求间隔与失败冷却（`subscriptionsitebudget`）；
//! - [`budget`]：实现搜索核心的 [`mp_search::ports::SiteBudget`] 端口，以及等待汇总；
//! - [`session`]：分页检查点（`searchsession`）的读写与接管；
//! - [`checkpoint`]：检查点载荷的编解码（格式 3，兼容 2）；
//! - [`admission`]：同一订阅的搜索与匹配在进程内互斥；
//! - [`status`]：执行状态与批次进度的投影，接到订阅列表和批次接口；
//! - [`activity`]：入队、收口与取消时写入的订阅活动，以及搜索核心活动端口的实现（#78）；
//! - [`observability`]：轮次日志、进度文案与正常返回任务的收口（#78）；
//! - [`model`]：脱离连接使用的快照。
//!
//! 队列的消费者（定时任务与接口）是 `mp-subscribe-search`（#82）。
//!
//! # 锁的次序
//!
//! 事务都在读已提交隔离级别下运行，次序固定，不会互相等成环：
//!
//! 1. 队列变更先取同一把事务级建议锁，然后依次改任务、检查点、批次，最后在保存点里改订阅活动；其他写活动的
//!    事务（轮次保存、订阅删除时的回收）不会再去取这把锁；
//! 2. 检查点变更先以共享锁锁住所属任务行，再改自己的检查点行；清理其他任务的过期检查点放在最后，
//!    遇到被锁的行直接跳过；
//! 3. 站点预算每个事务只锁一行，不与以上两类混用。
//!
//! # 与 Python 的差异
//!
//! Python 靠单条语句的比较交换，不锁任务与批次之间的次序，并发下有四处缺陷，这里用上面的锁消除：
//!
//! - 同批两个任务同时收口时各自看不到对方未提交的终态，批次会永远停在运行中；
//! - 取消先锁批次再锁任务，收口与认领相反；两次入队的订阅次序相反时也会互相等待，由数据库判死锁；
//! - 消费者较多时连续五次没抢到就当作没有任务，这里排队认领，只在确实没有时返回空；
//! - 写检查点时对任务租约只做同语句检查而不加锁，认领可以插在检查与写入之间，使旧执行者的写入
//!   落在新执行者读取之后。
//!
//! 另有两处补充：[`queue::SearchQueue::renew_task`] 供长时间的搜索续租（Python 没有续租，超过租约时长的
//! 搜索会被别的消费者重复执行）；搜索被丢弃时归还站点租约（Python 的线程不能中途取消）。

pub mod activity;
pub mod admission;
pub mod budget;
pub mod checkpoint;
pub mod error;
pub mod model;
pub mod observability;
pub mod queue;
pub mod session;
pub mod site;
pub mod status;
pub mod time;

pub use budget::{BudgetMetrics, SearchDeferred, SubscriptionSiteBudget};
pub use error::{QueueError, QueueResult};
pub use queue::SearchQueue;
pub use session::SessionStore;
pub use site::SiteStore;
pub use status::ExecutionStatus;
