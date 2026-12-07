//! 任务声明（Python `app/application/scheduling.py` 的 `JobSpec`、策略枚举）。

use std::fmt;
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::event::BoxFuture;
use crate::progress::ProgressHelper;

/// 同一任务仍在运行时的新触发处理策略（Python `JobOverlapPolicy`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobOverlapPolicy {
    /// 前一次尚未结束时跳过本次触发。
    #[default]
    Skip,
}

impl JobOverlapPolicy {
    /// 文本值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        "skip"
    }
}

/// 进程重启后的恢复策略（Python `JobRecoveryPolicy`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobRecoveryPolicy {
    /// 不补跑，等待下一次计划触发。
    #[default]
    NextSchedule,
    /// 依靠持久队列恢复未完成的执行意图。
    DurableQueue,
    /// 重启后仅允许手动触发。
    ManualOnly,
}

impl JobRecoveryPolicy {
    /// 文本值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NextSchedule => "next_schedule",
            Self::DurableQueue => "durable_queue",
            Self::ManualOnly => "manual_only",
        }
    }
}

/// 任务失败。
///
/// Python 区分两种失败：业务函数抛异常（记录错误日志、推送系统消息并广播 `SystemError`），
/// 以及返回 `(False, message)`（只写入失败终态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobFailure {
    /// 返回失败结果；`None` 时使用默认文本“定时任务返回失败”。
    Returned(Option<String>),
    /// 执行异常。
    Error(String),
}

impl JobFailure {
    /// 异常失败。
    pub fn error(message: impl fmt::Display) -> Self {
        Self::Error(message.to_string())
    }
}

/// 任务执行结果。
pub type JobResult = Result<(), JobFailure>;

/// 任务运行时上下文：本次调用的参数与进度回调。
#[derive(Clone)]
pub struct JobContext {
    /// 任务 ID。
    pub job_id: String,
    /// 本次调用的关键字参数（手动触发时为调用方传入的参数，否则为声明的 `kwargs`）。
    pub kwargs: Map<String, Value>,
    pub(crate) progress: Option<ProgressCallback>,
}

impl fmt::Debug for JobContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobContext")
            .field("job_id", &self.job_id)
            .field("kwargs", &self.kwargs)
            .finish_non_exhaustive()
    }
}

impl JobContext {
    /// 更新本任务进度（Python `progress_callback(value, text, data)`）；任务已被重建时忽略。
    pub fn progress(
        &self,
        value: Option<f64>,
        text: Option<&str>,
        data: Option<&Map<String, Value>>,
    ) {
        if let Some(callback) = &self.progress {
            callback.update(value, text, data);
        }
    }
}

/// 进度回调：只更新仍属于当前代际的任务。
#[derive(Clone)]
pub(crate) struct ProgressCallback {
    pub(crate) helper: ProgressHelper,
    pub(crate) base: Map<String, Value>,
    pub(crate) is_current: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl ProgressCallback {
    fn update(&self, value: Option<f64>, text: Option<&str>, data: Option<&Map<String, Value>>) {
        if !(self.is_current)() {
            return;
        }
        let mut merged = self.base.clone();
        if let Some(data) = data {
            for (key, value) in data {
                merged.insert(key.clone(), value.clone());
            }
        }
        self.helper.update(value, text, Some(&merged));
    }
}

type AsyncJobFn = dyn Fn(JobContext) -> BoxFuture<'static, JobResult> + Send + Sync;
type BlockingJobFn = dyn Fn(JobContext) -> JobResult + Send + Sync;

/// 任务函数：异步（Python 协程函数，在运行时上执行，受超时约束）或阻塞（Python 普通函数，
/// 在阻塞线程池执行，不受超时约束）。
#[derive(Clone)]
pub enum JobFn {
    /// 异步函数。
    Async(Arc<AsyncJobFn>),
    /// 阻塞函数。
    Blocking(Arc<BlockingJobFn>),
}

impl JobFn {
    /// 包装异步函数。
    pub fn asynchronous<F, Fut>(func: F) -> Self
    where
        F: Fn(JobContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = JobResult> + Send + 'static,
    {
        Self::Async(Arc::new(move |ctx| Box::pin(func(ctx))))
    }

    /// 包装阻塞函数。
    pub fn blocking<F>(func: F) -> Self
    where
        F: Fn(JobContext) -> JobResult + Send + Sync + 'static,
    {
        Self::Blocking(Arc::new(func))
    }

    /// 是否为异步函数（Python `inspect.iscoroutinefunction`）。
    #[must_use]
    pub const fn is_async(&self) -> bool {
        matches!(self, Self::Async(_))
    }
}

impl fmt::Debug for JobFn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.is_async() {
            "JobFn::Async"
        } else {
            "JobFn::Blocking"
        })
    }
}

/// 任务声明（Python `JobSpec`）。
#[derive(Debug, Clone)]
pub struct JobSpec {
    /// 唯一稳定标识。
    pub job_id: String,
    /// 展示名称。
    pub name: String,
    /// 业务函数。
    pub func: JobFn,
    /// 所属业务组件。
    pub owner: String,
    /// 重入策略。
    pub overlap: JobOverlapPolicy,
    /// 超时预算（秒）：正数为上限，`Some(0)` 为显式不限时，`None` 由全局默认补齐（仅异步任务）。
    pub timeout_seconds: Option<u64>,
    /// 是否允许手动触发（且未注册计划时仍出现在列表中）。
    pub manual: bool,
    /// 恢复策略。
    pub recovery: JobRecoveryPolicy,
    /// 默认关键字参数。
    pub kwargs: Map<String, Value>,
    /// 仪表盘显示的提供者（插件任务为插件名；系统任务为 `None`，显示为 `[系统]`）。
    pub provider_name: Option<String>,
}

impl JobSpec {
    /// 以默认策略声明任务。
    pub fn new(
        job_id: impl Into<String>,
        name: impl Into<String>,
        func: JobFn,
        owner: impl Into<String>,
    ) -> Self {
        Self {
            job_id: job_id.into(),
            name: name.into(),
            func,
            owner: owner.into(),
            overlap: JobOverlapPolicy::Skip,
            timeout_seconds: None,
            manual: false,
            recovery: JobRecoveryPolicy::NextSchedule,
            kwargs: Map::new(),
            provider_name: None,
        }
    }

    /// 设置恢复策略。
    #[must_use]
    pub const fn with_recovery(mut self, recovery: JobRecoveryPolicy) -> Self {
        self.recovery = recovery;
        self
    }

    /// 设置超时预算。
    #[must_use]
    pub const fn with_timeout(mut self, timeout_seconds: Option<u64>) -> Self {
        self.timeout_seconds = timeout_seconds;
        self
    }

    /// 标记可手动触发。
    #[must_use]
    pub const fn manual(mut self) -> Self {
        self.manual = true;
        self
    }

    /// 设置默认参数。
    #[must_use]
    pub fn with_kwargs(mut self, kwargs: Map<String, Value>) -> Self {
        self.kwargs = kwargs;
        self
    }

    /// 设置提供者名称。
    #[must_use]
    pub fn with_provider(mut self, provider_name: impl Into<String>) -> Self {
        self.provider_name = Some(provider_name.into());
        self
    }

    /// 执行组：`agent` 属主为 `agent`，其余为 `default`。
    #[must_use]
    pub fn execution_group(&self) -> &'static str {
        if self.owner == "agent" {
            "agent"
        } else {
            "default"
        }
    }
}
