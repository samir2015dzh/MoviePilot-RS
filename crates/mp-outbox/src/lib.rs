//! 持久副作用 Outbox：暂存、认领租约、退避重试、死信与恢复执行（对应 Python
//! `app/application/outbox.py`、`app/db/adapters/outbox.py`、`app/startup/composition/outbox.py`
//! 的通用部分，以及 `app/application/webhook.py` 的出站 webhook 签名与投递）。
//!
//! 只提供基础设施与可插拔的主题处理器登记表，不含业务处理器；业务工单按主题登记处理器。
//!
//! # 与 Python 版的对应
//!
//! | Python | Rust |
//! |---|---|
//! | `OutboxIntent`、`ClaimedOutboxMessage`、`OutboxLeaseLostError` | [`OutboxIntent`]、[`ClaimedOutboxMessage`]、[`OutboxError::LeaseLost`] |
//! | `SqlAlchemyOutboxStager.stage` | [`stage`]（在调用方事务连接上执行，不提交） |
//! | `SqlAlchemyOutboxDispatchStore` 的 `claim`/`claim_by_event_key`/`renew`/`complete`/`retry`/`stage_fanout` | [`OutboxStore`] 同名方法 |
//! | `OutboxDispatcher`（`handlers` + `fallback_handler`） | [`OutboxDispatcher`] + [`HandlerRegistry`]（精确主题 + 前缀） |
//! | `deliver_outbox_effect` | [`deliver_outbox_effect`] |
//! | `OutboxRecovery`、`dispatch_pending_outbox`、`stop_outbox_recovery` | [`OutboxRecovery::dispatch`]、[`OutboxRecovery::stop`] |
//! | 调度任务 `outbox_dispatch` | [`OutboxRecovery::catalog_entry`] |
//! | `_stage_event_handlers` 的子记录键与主题 | [`event_handler_intents`] |
//! | `sign_webhook_body`/`build_webhook_request`/`deliver_webhook`/`post_webhook`/`build_webhook_intent` | [`sign_webhook_body`]/[`build_webhook_request`]/[`deliver_webhook`]/[`HttpWebhookTransport`]/[`build_webhook_intent`] |
//!
//! # 行格式兼容
//!
//! - 表 `outboxmessage` 的列与状态值（`pending`/`processing`/`completed`/`dead`）不变。
//! - 时间列写 UTC `datetime.isoformat()` 文本（`2026-12-07T01:02:03.123456+00:00`，微秒为零时省略小数），
//!   SQL 中按字符串比较，与 Python 版相同。
//! - `payload` 写入 Python `json.dumps` 默认格式（`ensure_ascii=True`，`", "`/`": "` 分隔符），
//!   暂存时追加 `idempotency_key`；读取时取原始文本解析，保持键顺序。
//! - 认领：按 `id` 取最早一条到期且租约可取得的候选，再以旧 `attempt` 做条件更新；并发落败者得到
//!   `None`。续租、完成、重试都要求 `status = 'processing'` 且 `attempt` 匹配。
//! - 退避 `min(3600, 2 ** min(12, max(0, attempt - 1)))` 秒；第 5 次失败进入死信；`last_error`
//!   截取前 4000 个字符。
//!
//! 契约基准：`contracts/outbox/store.json` 记录 Python 版 `SQLAlchemy` 适配器在一次性库上执行的操作序列、
//! 每步结果与表行原文，`tests/store.rs` 用 Rust 实现回放并逐字节比对，同时把 Python 写入的行交给
//! Rust 认领；`contracts/outbox/units.json` 覆盖 webhook 签名与请求、出站意图、逐处理器展开、退避与
//! `json.dumps` 样例（`tests/units.rs`）。
//!
//! # 与 Python 版的差异
//!
//! - **只认领有处理器的主题。** Python 认领任意主题，没有处理器时按 `KeyError` 重试直至死信。
//!   迁移期 Rust 进程可能与 Python 进程共用同一数据库、或者尚未移植业务处理器，认领后无处理器会把
//!   Python 写入的消息推进死信；因此 Rust 只认领 [`HandlerRegistry`] 中登记的精确主题或前缀，
//!   其余消息保持 `pending` 等待能处理它们的版本。没有任何处理器时不认领。
//! - 处理器在独立 tokio 任务中执行，panic 按普通失败重试（Python 只有异常）。
//! - 恢复执行者在 tokio 上运行（Python 提交到宿主线程池）；`stop` 的语义（停止接收、有限等待、
//!   超时返回 `false`）相同。
//! - 超出 `i64`/`u64` 范围的整数在载荷重写（`stage_fanout` 追加展开标记）时会变成浮点数，
//!   Python 保留任意精度整数。
//! - webhook 传输错误的类型名按 mp-http 错误类别映射（`Timeout`、`ConnectionError`、`InvalidURL`、
//!   `InvalidHeader`、`TooManyRedirects`、`RequestException`），与 requests 的异常类名不完全相同。
//! - webhook 载荷的 `event`、`delivery_id` 若是对象或数组，Python 用 `str()`（repr）转文本，Rust 写成
//!   JSON 文本；业务只写字符串，不受影响。
//! - **完成后去掉凭据。** 下载事件的载荷带有站点 Cookie、下载地址与种子内容，Python 完成后一直留在表里；Rust 在标记
//!   完成的同一事务里清空，以前完成的记录由 [`CredentialCleanup`] 随 `outbox_dispatch` 任务分批补清。待投递、处理中
//!   与死信的记录不动。
//! - 指标（`record_metric`）未移植；可通过 [`OutboxDispatcher::with_failure_observer`] 观察重试与死信。

mod credentials;
mod dispatcher;
mod fanout;
mod model;
mod recovery;
mod store;
mod webhook;

pub use credentials::CredentialCleanup;
pub use dispatcher::{
    DeliverOutcome, EffectResult, FailureObserver, HandlerFailure, HandlerRegistry,
    OutboxDispatcher, OutboxHandler, TopicSource, deliver_outbox_effect, handler,
    retry_delay_seconds,
};
pub use fanout::{event_handler_intent, event_handler_intents, sha256_hex};
pub use model::*;
pub use recovery::ReadyCheck;
pub use recovery::{
    OUTBOX_DISPATCH_INTERVAL_SECONDS, OUTBOX_DISPATCH_JOB_ID, OUTBOX_DISPATCH_JOB_NAME,
    OUTBOX_DISPATCH_LIMIT, OutboxRecovery,
};
pub use store::{ClaimFilter, HandledTopics, OutboxStore, stage};
pub use webhook::{
    HEADER_DELIVERY, HEADER_EVENT, HEADER_SIGNATURE, HEADER_TIMESTAMP, HttpWebhookTransport,
    SIGNATURE_PREFIX, TransportError, WEBHOOK_EVENT_AI_QUEUE_ENQUEUED,
    WEBHOOK_EVENT_AI_QUEUE_MANUAL_REVIEW, WEBHOOK_EVENT_TRANSFER_FAILED, WEBHOOK_TIMEOUT_SECONDS,
    WEBHOOK_USER_AGENT, WebhookConfig, WebhookDeliveryError, WebhookTransport,
    build_webhook_intent, build_webhook_request, deliver_webhook, shared_transport,
    sign_webhook_body, utc_now_text,
};
