//! 运行时基础设施：事件总线、调度器、进度快照与时钟。
//!
//! 只提供基础设施，不含业务处理器与业务定时任务；业务工单通过 [`scheduler::Scheduler::add_catalog`]
//! 登记任务目录、通过 [`event::EventBus::add_listener`] 登记处理器。
//!
//! # 与 Python 版的对应
//!
//! | Python | Rust |
//! |---|---|
//! | `app/schemas/types.py` 的 `EventType`、`ChainEventType`、`EVENT_TYPE_NAMES` | [`event::EventType`]、[`event::ChainEventType`]（`title()`） |
//! | `app/runtime/event/contracts.py`（`EventContract`、`normalize_event_type`、`validate_event_payload`） | [`event::event_contract`]、[`event::EventKind::normalize`]、[`event::validate_event_payload`] |
//! | `app/runtime/event/snapshot.py` | [`event::snapshot_event_data`]、[`event::Event::snapshot`] |
//! | `app/runtime/events.py` 的 `Event`、`EventManager` | [`event::Event`]、[`event::EventBus`] |
//! | `app/runtime/progress.py` 的 `ProgressHelper` | [`progress::ProgressStore`]、[`progress::ProgressHelper`] |
//! | `app/scheduler/facade.py` 的 `Scheduler`（`init`/`stop`/`start`/`list`/`get_progress`/插件一次性任务） | [`scheduler::Scheduler`] |
//! | `app/scheduler/catalog.py` 的 `JobSpec`、`JobRecoveryPolicy`、`JobOverlapPolicy` | [`scheduler::JobSpec`]、[`scheduler::JobRecoveryPolicy`]、[`scheduler::JobOverlapPolicy`] |
//! | `app/schemas/dashboard.py` 的 `ScheduleInfo`、`ScheduleProgress` | [`scheduler::ScheduleInfo`]、[`scheduler::ScheduleProgress`] |
//! | `APScheduler` 3.11 的 `CronTrigger`、`IntervalTrigger`、`DateTrigger` 与 `_process_jobs` | [`scheduler::cron`]、[`scheduler::trigger`]、[`scheduler::Scheduler::process_due`] |
//! | `app/runtime/scheduling.py` 的 `TimerUtils` | [`scheduler::timer`] |
//!
//! 契约基准：`contracts/events/events.json`（成员、名称、契约、持久事件主题）与
//! `contracts/scheduler/triggers.json`（触发时间序列、规范化、时间差、仪表盘模型默认值），
//! 由 `scripts/export_runtime_contract.py` 从 Python 版导出，`tests/contracts.rs` 比对。
//!
//! # 与 Python 版的有意差异
//!
//! 调度器：
//!
//! - 计划循环由 tokio 任务驱动，单次等待最多 1 分钟（系统时钟跳变后及时重算）；测试用
//!   [`clock::ManualClock`] 直接调用 `process_due`，不睡眠。
//! - 执行槽用信号量表示（`workers` 个，对应 Python 线程池大小）；阻塞任务在 tokio 阻塞线程池执行，
//!   异步任务在 tokio 上执行并受超时与停止取消约束。停止时取消异步任务、等待阻塞任务自然结束。
//! - `SystemError` 事件的 `traceback` 字段填错误文本（Rust 没有 Python 回溯）。
//! - 夏令时空档里的触发时间：`APScheduler` 返回“虚构”的墙上时间（如纽约 `02:00-05:00`），
//!   Rust 返回同一瞬时（显示为 `03:00-04:00`）；触发时刻相同，只有显示文本不同。
//! - `TimerUtils.build_schedule_trigger` 走 pytz 时单次触发器的 `str()` 显示固定偏移名
//!   （`UTC+08:00`），Rust 统一显示时区缩写（`CST`）。
//! - cron 数字只接受 ASCII；不支持触发器的 `start_date`/`end_date`/`jitter`（Python 版未使用）。
//! - 不支持 `APScheduler` 的持久化 job store 与多执行器配置；`misfire_grace_time` 默认不限（与 Python 相同）。
//!
//! 事件：
//!
//! - 载荷模型只登记名称；校验函数由业务工单按模型名注册（[`event::PayloadModels`]），未注册的模型不校验，
//!   快照的 `payload`/`input`/`output` 为 `None` 且不记错误（Python 用 pydantic 模型实际校验）。
//! - 广播处理器在独立 tokio 任务中执行（异步与阻塞处理器分别在运行时与阻塞线程池），处理器拿到事件数据的
//!   深拷贝。阻塞处理器 panic 按处理器异常处理（通知并广播 `SystemError`）；异步处理器 panic 只结束
//!   该处理器的任务，不影响总线与其他处理器，但不产生错误通知。
//! - 处理器标识是显式字符串（Python 由函数的模块与限定名推导），插件定向投递按标识与类名匹配。
//!
//! 进度：同步与异步入口合一，不支持 Redis 后端。

pub mod clock;
pub mod event;
pub mod progress;
pub mod scheduler;
