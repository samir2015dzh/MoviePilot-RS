//! 整理结算后的后续处理（工单 #48）：整理失败 AI 队列、成功与失败通知聚合、`transfer.*` Outbox 主题。
//!
//! 对应 Python `app/application/transfer/aiqueue.py`、`app/db/adapters/transfer/aiqueue.py` 的服务与事务
//! 部分，`app/application/transfer/notifications.py`、`app/application/transfer/feedback.py` 的通知
//! 文案，`app/chain/transfer/{retry,history,settlement,format}.py` 中的通知按钮、回调解析、成功合并、
//! 失败自动入队与结算后的结果事件、通知，以及 `app/startup/composition/outbox.py` 的整理结果主题与
//! webhook 投递处理器。
//!
//! 这些都是整理结算之后的副作用，放在同一个 crate：AI 队列的状态变化要外发 webhook，失败通知按钮要
//! 读取队列状态，失败自动入队又依赖队列服务。表结构与 AI 队列的连接版读写（`mp_history::aiqueue`）由
//! `mp-history`（#45）提供，接管判定、执行快照、身份修正授权与重新规划由 `mp-transfer`（#46）提供，
//! 结算附加写入与提交后钩子（`SettlementEffects`、`TransferFollowup`）及对外错误文案由 `mp-transfer-exec`
//! （#47）提供；本 crate 只在其上组装用例、结果事件与通知。
//!
//! - [`aiqueue`]：入队资格（接管校验）、租约认领、幂等回写、条目上下文与 webhook 事件；队列记录与
//!   webhook 的 Outbox 意图在同一事务内写入。
//! - [`execution`]：AI 队列用到的持久整理任务端口（契约回放替换替身）；生产实现委托 `mp-transfer`。
//! - [`results`]：结算事务内暂存 `transfer.*` 结果事件（[`results::TransferResultEffects`]）。
//! - [`followup`]：结算提交后的 AI 接管与成功、失败通知聚合（[`followup::TransferResultFollowup`]）。
//! - [`feedback`]：失败阶段标签、失败文案、失败通知快照与渲染。
//! - [`notifications`]：失败与成功通知的分组键、成功通知合并、失败通知按钮与回调解析、失败消息、
//!   失败自动入队判断。
//! - [`aggregator`]：批次等待与 30 秒静默窗口的线程安全通知聚合器。
//! - [`outbox`]：`transfer.*` 父主题展开（含 `transfer.failed` 的 webhook）与 `webhook.delivery` 投递。
//!
//! 契约基准 `contracts/transfer_followup/*.json` 由 `scripts/export_transfer_followup_contract.py` 在一次性
//! PostgreSQL 上运行 Python 服务、接口与组合根导出；本 crate 与 `mp-api` 的测试逐项回放（结果、调用、
//! 表内容与 Outbox 载荷文本逐字节比较）。
//!
//! # 与 Python 版的有意差异
//!
//! - 失败通知按钮回调中的历史标识只接受 ASCII 十进制数字（Python `str.isdigit()` 还接受其他 Unicode
//!   数字，如全角或阿拉伯-印度数字），超出 `i64` 的标识视为无法解析。
//! - 成功通知分组键在既没有下载 hash 也没有源文件项时返回 `None`（Python 抛出 `AttributeError`），由调用方
//!   直接发送该通知。
//! - 结果事件的目录源按本地存储判定蓝光目录（Rust 版整理只接入本地存储），判定在结算事务内进行；
//!   Python 经存储链查询，且在结算事务之前。
//! - 结算后续处理（[`followup`]）把任务视为后台任务（结算执行器只服务持久队列），前台手动整理的成功通知
//!   静默规则由整理工作流处理；整理批次（`transfer_batch_id`）内的成功通知等到工作流释放该批次时才发出；通知经
//!   [`followup::TransferMessenger`] 交给消息服务，由后者渲染成功通知模板并分发到渠道。
//! - 聚合器的事件循环抽象为 [`aggregator::DebounceLoop`]，生产用 tokio 运行时实现；发送回调返回错误时
//!   只记录日志（Python 捕获回调异常）。
//! - `event.handler.*` 子投递的派发由各处理器的宿主登记：整理完成后的订阅入库进度由 `moviepilot` 派发（#80），
//!   其余随插件与事件系统登记，在此之前 Rust 版展开的子投递留在表中，可由之后登记的处理器或 Python 版恢复。

pub mod aggregator;
pub mod aiqueue;
pub mod error;
pub mod execution;
pub mod feedback;
pub mod followup;
pub mod notifications;
pub mod outbox;
pub mod results;

pub use aggregator::{DebounceLoop, TokioDebounceLoop, TransferNotificationAggregator};
pub use aiqueue::{AiQueueReplan, AiQueueSettings, EnqueueResult, TransferAiQueueService};
pub use error::{AiQueueError, AiQueueResult};
pub use execution::{PgExecutionPort, TransferExecutionPort};
pub use followup::{FollowupSettings, TransferMessenger, TransferResultFollowup};
pub use outbox::TransferOutboxHandlers;
pub use results::{ResultExtensions, TransferResultEffects};
