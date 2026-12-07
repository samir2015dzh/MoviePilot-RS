//! 定时调度：触发器、任务声明与调度核心（对应 Python `app/scheduler/*`、`app/runtime/scheduling.py`、
//! `app/startup/initializers/scheduler.py`）。
//!
//! 本 crate 只提供调度基础设施，不含业务任务；与 Python 版的差异见 crate 根文档。

mod core;
pub mod cron;
mod info;
mod job;
pub mod timer;
pub mod trigger;

pub use self::core::{
    CatalogEntry, CatalogProvider, JobSchedule, Lifecycle, PLUGIN_ONCE_JOB_SEGMENT,
    SCHEDULER_PROGRESS_PREFIX, SYSTEM_PROVIDER, Scheduler, SchedulerConfig, SchedulerError,
    SystemMessageSink, format_timedelta,
};
pub use cron::{CronTrigger, PyDateTime};
pub use info::{ScheduleInfo, ScheduleProgress};
pub use job::{
    JobContext, JobFailure, JobFn, JobOverlapPolicy, JobRecoveryPolicy, JobResult, JobSpec,
};
pub use trigger::{IntervalTrigger, Trigger};
