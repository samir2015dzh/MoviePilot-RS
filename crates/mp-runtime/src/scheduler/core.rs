//! 调度核心（Python `app/scheduler/facade.py` 及各 owner，加上 `APScheduler` `BackgroundScheduler`
//! 的计划循环）。
//!
//! 结构：
//!
//! - **任务目录**（`_jobs`）：任务 ID 到运行时状态，保存声明、代际、运行标记与最近一次结果。
//! - **计划表**（`APScheduler` job store）：计划 ID 到触发器与下次运行时间；到期后提交执行实例，
//!   默认 `coalesce=True`、`max_instances=1`、`misfire_grace_time=None`。
//! - **执行**：异步任务在 tokio 上运行（受超时与停止取消约束），阻塞任务在阻塞线程池运行；
//!   计划触发占用 `workers` 个执行槽之一（Python 线程池大小 `settings.CONF.scheduler`）。
//!
//! 计划循环可以由 [`Scheduler::init`] 启动的后台驱动推进，也可以在测试里配合
//! [`ManualClock`](crate::clock::ManualClock) 直接调用 [`Scheduler::process_due`]，无需真实等待。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use indexmap::IndexMap;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, Semaphore, watch};
use tokio::task::{JoinError, JoinHandle};
use tracing::{debug, error, info, warn};

use super::cron::CronTrigger;
use super::info::{ScheduleInfo, ScheduleProgress};
use super::job::{JobContext, JobFailure, JobFn, JobSpec, ProgressCallback};
use super::timer::time_difference;
use super::trigger::Trigger;
use crate::clock::{Clock, format_local};
use crate::event::{EventBus, EventType};
use crate::progress::{ProgressStore, truthy};

/// 进度缓存键前缀（Python `SCHEDULER_PROGRESS_PREFIX`）。
pub const SCHEDULER_PROGRESS_PREFIX: &str = "scheduler";
/// 默认提供者显示名。
pub const SYSTEM_PROVIDER: &str = "[系统]";
/// 插件一次性任务的 ID 段（Python `PLUGIN_ONCE_JOB_SEGMENT`）。
pub const PLUGIN_ONCE_JOB_SEGMENT: &str = "once";
/// 计划循环单次等待的上限：系统时钟跳变后最多这么久就重新计算。
const MAX_WAIT: Duration = Duration::from_mins(1);

/// 调度配置（Python `SchedulerRuntimeConfig` 中调度器本身用到的部分）。
#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    /// 触发器时区（`TZ`）。
    pub timezone: TimeZone,
    /// 执行槽数量（`settings.CONF.scheduler`）。
    pub workers: usize,
    /// 调试模式不启动调度（`DEV`）。
    pub dev: bool,
    /// 异步任务未声明超时时的默认预算（`SCHEDULER_JOB_TIMEOUT`，0 为不限时）。
    pub default_job_timeout: u64,
}

impl SchedulerConfig {
    /// 从配置读取；时区名无效时退回 UTC 并记录警告。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        let timezone = TimeZone::get(&settings.tz).unwrap_or_else(|err| {
            warn!("时区 {} 无效，定时服务改用 UTC：{err}", settings.tz);
            TimeZone::UTC
        });
        Self {
            timezone,
            workers: usize::try_from(settings.conf().scheduler.max(1)).unwrap_or(1),
            dev: settings.dev,
            default_job_timeout: u64::try_from(settings.scheduler_job_timeout).unwrap_or(0),
        }
    }
}

/// 调度器生命周期。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    /// 新建。
    New,
    /// 启动中。
    Starting,
    /// 运行中。
    Running,
    /// 热重载中。
    Reloading,
    /// 停止中。
    Stopping,
    /// 已停止。
    Stopped,
}

impl fmt::Display for Lifecycle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::New => "new",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Reloading => "reloading",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
        })
    }
}

/// 计划声明。
#[derive(Debug, Clone)]
pub enum JobSchedule {
    /// 固定间隔；`run_now` 时首次立即执行（Python `next_run_time=datetime.now()`）。
    Interval {
        /// 间隔。
        every: SignedDuration,
        /// 是否立即执行第一次。
        run_now: bool,
    },
    /// 固定间隔，首次在指定延迟后执行（Python `next_run_time=datetime.now() + timedelta(...)`）。
    IntervalAfter {
        /// 间隔。
        every: SignedDuration,
        /// 首次执行前的延迟。
        first_after: SignedDuration,
    },
    /// cron。
    Cron(CronTrigger),
    /// 单次。
    At(Timestamp),
}

/// 任务目录条目：声明与可选的计划。
#[derive(Debug, Clone)]
pub struct CatalogEntry {
    /// 任务声明。
    pub spec: JobSpec,
    /// 计划；`None` 表示只登记状态（通常配合 `manual`）。
    pub schedule: Option<JobSchedule>,
    /// 错过触发的宽限；`None` 为不限（默认）。
    pub misfire_grace: Option<SignedDuration>,
    /// 轮询式计划到点时传给任务的参数，不影响手动启动；上一次仍在运行时静默跳过，不报告重入。
    pub poll_kwargs: Option<Map<String, Value>>,
}

impl CatalogEntry {
    /// 带计划的条目。
    #[must_use]
    pub const fn scheduled(spec: JobSpec, schedule: JobSchedule) -> Self {
        Self {
            spec,
            schedule: Some(schedule),
            misfire_grace: None,
            poll_kwargs: None,
        }
    }

    /// 设为轮询式计划，见 [`Self::poll_kwargs`]。
    #[must_use]
    pub fn polling(mut self, kwargs: Map<String, Value>) -> Self {
        self.poll_kwargs = Some(kwargs);
        self
    }

    /// 只登记、不计划的条目。
    #[must_use]
    pub const fn unscheduled(spec: JobSpec) -> Self {
        Self {
            spec,
            schedule: None,
            misfire_grace: None,
            poll_kwargs: None,
        }
    }
}

/// 目录提供者：每次初始化或热重载时按当前配置生成条目。
pub type CatalogProvider = Arc<dyn Fn(&SchedulerConfig) -> Vec<CatalogEntry> + Send + Sync>;

/// 系统消息出口（Python `MessageHelper().put(title=..., message=..., role="system", level="error")`）。
pub type SystemMessageSink = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// 调度器错误。
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SchedulerError {
    /// 目录中任务 ID 重复（Python `ValueError("JobSpec job_id 不得重复")`）。
    #[error("JobSpec job_id 不得重复：{0}")]
    DuplicateJob(String),
}

#[derive(Debug, Clone)]
struct RuntimeJob {
    spec: JobSpec,
    generation: u64,
    timeout: Option<u64>,
    running: bool,
    last_started_at: Option<String>,
    last_finished_at: Option<String>,
    last_error: Option<String>,
    once: bool,
    once_pending: bool,
    pid: Option<String>,
}

#[derive(Debug, Clone)]
struct ScheduledJob {
    name: String,
    target: String,
    trigger: Trigger,
    next_run_time: Option<Timestamp>,
    misfire_grace: Option<SignedDuration>,
    poll_kwargs: Option<Map<String, Value>>,
    coalesce: bool,
    max_instances: usize,
}

impl ScheduledJob {
    /// `APScheduler` `str(job)`。
    fn describe(&self, tz: &TimeZone) -> String {
        let status = self.next_run_time.map_or_else(
            || "paused".to_owned(),
            |next| {
                format!(
                    "next run at: {}",
                    next.to_zoned_datetime(tz.clone())
                        .strftime("%Y-%m-%d %H:%M:%S %Z")
                )
            },
        );
        format!("{} (trigger: {}, {status})", self.name, self.trigger)
    }
}

struct State {
    lifecycle: Lifecycle,
    jobs: IndexMap<String, RuntimeJob>,
    scheduled: IndexMap<String, ScheduledJob>,
    instances: HashMap<String, usize>,
    generations: HashMap<String, u64>,
    active: HashMap<String, HashSet<u64>>,
    reload_snapshot: Option<Vec<ScheduleInfo>>,
    /// 停止调度器时取消正在执行的异步任务；热重载不触发。
    cancel: watch::Sender<bool>,
    /// 结束当前的计划循环。
    halt: watch::Sender<bool>,
    driver: Option<JoinHandle<()>>,
    workers: Arc<Semaphore>,
}

impl State {
    fn accepting(&self) -> bool {
        matches!(self.lifecycle, Lifecycle::Starting | Lifecycle::Running)
    }

    fn is_active(&self, job_id: &str) -> bool {
        self.active.get(job_id).is_some_and(|set| !set.is_empty())
    }

    fn release(&mut self, job_id: &str, generation: u64) {
        if let Some(set) = self.active.get_mut(job_id) {
            set.remove(&generation);
            if set.is_empty() {
                self.active.remove(job_id);
            }
        }
    }

    fn assign_generation(&mut self, job_id: &str) -> u64 {
        let next = self.generations.get(job_id).copied().unwrap_or(0) + 1;
        self.generations.insert(job_id.to_owned(), next);
        next
    }
}

struct Inner {
    clock: Arc<dyn Clock>,
    progress: ProgressStore,
    config: Mutex<SchedulerConfig>,
    bus: Mutex<Option<EventBus>>,
    message_sink: Mutex<Option<SystemMessageSink>>,
    catalog: Mutex<Vec<CatalogProvider>>,
    state: Mutex<State>,
    op_lock: tokio::sync::Mutex<()>,
    wake: Notify,
    inflight: AtomicUsize,
    idle: Notify,
}

/// 调度器；克隆后共享同一实例。
#[derive(Clone)]
pub struct Scheduler {
    inner: Arc<Inner>,
}

impl fmt::Debug for Scheduler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scheduler")
            .field("lifecycle", &self.lifecycle())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 在途任务计数守卫。
struct InflightGuard(Arc<Inner>);

impl InflightGuard {
    fn new(inner: &Arc<Inner>) -> Self {
        inner.inflight.fetch_add(1, Ordering::SeqCst);
        Self(inner.clone())
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if self.0.inflight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

/// 外层结束时一并取消的任务。
struct AbortOnDrop(JoinHandle<Result<(), JobFailure>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 一次执行取得的所有权。
struct Prepared {
    job_id: String,
    name: String,
    generation: u64,
    func: JobFn,
    kwargs: Map<String, Value>,
    timeout: Option<u64>,
    provider: String,
}

/// 把 Python 浮点数字段读成 `f64`（`float(value)`，失败为 0）。
fn py_float(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Python `data.get(key) or fallback`（只接受字符串结果）。
fn str_or(value: Option<&Value>, fallback: Option<String>) -> Option<String> {
    match value {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(v) if truthy(v) => Some(v.to_string()),
        _ => fallback,
    }
}

/// Python 打印秒数：整数值不带小数部分。
fn display_seconds(seconds: f64) -> String {
    if seconds.fract() == 0.0 && seconds.abs() < 1e15 {
        format!("{seconds:.0}")
    } else {
        mp_core::pyjson::float_repr(seconds)
    }
}

impl Scheduler {
    /// 新建调度器（未启动）。
    #[must_use]
    pub fn new(config: SchedulerConfig, clock: Arc<dyn Clock>, progress: ProgressStore) -> Self {
        let workers = Arc::new(Semaphore::new(config.workers.max(1)));
        Self {
            inner: Arc::new(Inner {
                clock,
                progress,
                config: Mutex::new(config),
                bus: Mutex::new(None),
                message_sink: Mutex::new(None),
                catalog: Mutex::new(Vec::new()),
                state: Mutex::new(State {
                    lifecycle: Lifecycle::New,
                    jobs: IndexMap::new(),
                    scheduled: IndexMap::new(),
                    instances: HashMap::new(),
                    generations: HashMap::new(),
                    active: HashMap::new(),
                    reload_snapshot: None,
                    cancel: watch::channel(false).0,
                    halt: watch::channel(false).0,
                    driver: None,
                    workers,
                }),
                op_lock: tokio::sync::Mutex::new(()),
                wake: Notify::new(),
                inflight: AtomicUsize::new(0),
                idle: Notify::new(),
            }),
        }
    }

    /// 绑定事件总线：任务异常时广播 `SystemError`。
    pub fn set_event_bus(&self, bus: Option<EventBus>) {
        *lock(&self.inner.bus) = bus;
    }

    /// 绑定系统消息出口。
    pub fn set_message_sink(&self, sink: Option<SystemMessageSink>) {
        *lock(&self.inner.message_sink) = sink;
    }

    /// 追加目录提供者；下一次 [`init`](Self::init) 或热重载时生效。
    pub fn add_catalog(&self, provider: CatalogProvider) {
        lock(&self.inner.catalog).push(provider);
    }

    /// 当前生命周期。
    #[must_use]
    pub fn lifecycle(&self) -> Lifecycle {
        lock(&self.inner.state).lifecycle
    }

    /// 当前配置。
    #[must_use]
    pub fn config(&self) -> SchedulerConfig {
        lock(&self.inner.config).clone()
    }

    /// 进度存储。
    #[must_use]
    pub fn progress_store(&self) -> &ProgressStore {
        &self.inner.progress
    }

    /// 进度缓存键（Python `_get_progress_key`）。
    #[must_use]
    pub fn progress_key(job_id: &str) -> String {
        format!("{SCHEDULER_PROGRESS_PREFIX}:{job_id}")
    }

    fn format_time(&self) -> String {
        format_local(self.inner.clock.now())
    }

    // ------------------------------------------------------------------
    // 生命周期
    // ------------------------------------------------------------------

    /// 初始化并启动（Python `Scheduler.init`）：先停止旧实例，调试模式只进入 `stopped`。
    ///
    /// # Errors
    ///
    /// 目录中存在重复任务 ID 时返回错误，调度器保持停止。
    pub async fn init(&self) -> Result<(), SchedulerError> {
        let _op = self.inner.op_lock.lock().await;
        self.stop_inner().await;
        self.start_inner()
    }

    /// 以新配置热重载（Python `on_config_changed`）：保留旧列表快照直到新计划启动，
    /// 已开始的任务继续运行至自然结束。
    ///
    /// # Errors
    ///
    /// 同 [`init`](Self::init)。
    pub async fn reload(&self, config: SchedulerConfig) -> Result<(), SchedulerError> {
        let _op = self.inner.op_lock.lock().await;
        let snapshot = self.list();
        let driver = {
            let mut state = lock(&self.inner.state);
            if matches!(state.lifecycle, Lifecycle::Stopping | Lifecycle::Reloading) {
                return Ok(());
            }
            state.lifecycle = Lifecycle::Reloading;
            state.reload_snapshot = Some(snapshot);
            state.scheduled.clear();
            state.halt.send_replace(true);
            state.driver.take()
        };
        if let Some(driver) = driver {
            let _ = driver.await;
        }
        *lock(&self.inner.config) = config;
        self.start_inner()
    }

    fn start_inner(&self) -> Result<(), SchedulerError> {
        let config = self.config();
        if config.dev {
            let mut state = lock(&self.inner.state);
            state.lifecycle = Lifecycle::Stopped;
            state.reload_snapshot = None;
            return Ok(());
        }
        let providers = lock(&self.inner.catalog).clone();
        let entries: Vec<CatalogEntry> = providers.iter().flat_map(|p| p(&config)).collect();
        let mut seen = HashSet::new();
        for entry in &entries {
            if !seen.insert(entry.spec.job_id.clone()) {
                lock(&self.inner.state).lifecycle = Lifecycle::Stopped;
                return Err(SchedulerError::DuplicateJob(entry.spec.job_id.clone()));
            }
        }
        let now = self.inner.clock.now();
        let (halt, halted) = watch::channel(false);
        {
            let mut state = lock(&self.inner.state);
            state.lifecycle = Lifecycle::Starting;
            state.halt = halt;
            // 停止后重新启动才换新的取消信号；热重载时旧任务仍在用原来的，之后停止还要能取消它们。
            if *state.cancel.borrow() {
                state.cancel = watch::channel(false).0;
            }
            state.workers = Arc::new(Semaphore::new(config.workers.max(1)));
            state.jobs.clear();
            state.scheduled.clear();
            for entry in entries {
                let job_id = entry.spec.job_id.clone();
                let runtime = Self::runtime_job(&mut state, &config, entry.spec.clone());
                state.jobs.insert(job_id.clone(), runtime);
                if let Some(schedule) = entry.schedule {
                    let scheduled = Self::scheduled_job(
                        &config,
                        &entry.spec,
                        schedule,
                        (entry.misfire_grace, entry.poll_kwargs),
                        now,
                    );
                    state.scheduled.insert(job_id, scheduled);
                }
            }
        }
        let driver = tokio::spawn(self.clone().drive(halted));
        let mut state = lock(&self.inner.state);
        state.driver = Some(driver);
        state.lifecycle = Lifecycle::Running;
        state.reload_snapshot = None;
        Ok(())
    }

    fn runtime_job(state: &mut State, config: &SchedulerConfig, spec: JobSpec) -> RuntimeJob {
        let generation = state.assign_generation(&spec.job_id);
        // Python `_assign_job_generation`：声明 0 为不限时；异步任务未声明时取全局默认。
        let timeout = match spec.timeout_seconds {
            Some(0) => None,
            None if spec.func.is_async() => {
                (config.default_job_timeout > 0).then_some(config.default_job_timeout)
            }
            declared => declared,
        };
        RuntimeJob {
            spec,
            generation,
            timeout,
            running: false,
            last_started_at: None,
            last_finished_at: None,
            last_error: None,
            once: false,
            once_pending: false,
            pid: None,
        }
    }

    fn scheduled_job(
        config: &SchedulerConfig,
        spec: &JobSpec,
        schedule: JobSchedule,
        (misfire_grace, poll_kwargs): (Option<SignedDuration>, Option<Map<String, Value>>),
        now: Timestamp,
    ) -> ScheduledJob {
        let (trigger, next_run_time) = match schedule {
            JobSchedule::Interval { every, run_now } => {
                let trigger = Trigger::interval(every, now);
                let next = if run_now {
                    Some(now)
                } else {
                    trigger.next_fire_time(None, now)
                };
                (trigger, next)
            }
            JobSchedule::IntervalAfter { every, first_after } => (
                Trigger::interval(every, now),
                now.checked_add(first_after).ok(),
            ),
            JobSchedule::Cron(cron) => {
                let trigger = Trigger::Cron(cron);
                let next = trigger.next_fire_time(None, now);
                (trigger, next)
            }
            JobSchedule::At(at) => (Trigger::Date(at, config.timezone.clone()), Some(at)),
        };
        ScheduledJob {
            name: spec.name.clone(),
            target: spec.job_id.clone(),
            trigger,
            next_run_time,
            misfire_grace,
            poll_kwargs,
            coalesce: true,
            max_instances: 1,
        }
    }

    /// 停止（Python `stop_async`）：关闭提交入口、清空计划、取消异步任务，等待在途任务收尾。
    pub async fn stop(&self) {
        let _op = self.inner.op_lock.lock().await;
        self.stop_inner().await;
    }

    async fn stop_inner(&self) {
        let driver = {
            let mut state = lock(&self.inner.state);
            if matches!(state.lifecycle, Lifecycle::New | Lifecycle::Stopped)
                && state.driver.is_none()
            {
                if state.lifecycle == Lifecycle::Stopped {
                    return;
                }
                state.lifecycle = Lifecycle::Stopped;
                return;
            }
            state.lifecycle = Lifecycle::Stopping;
            state.scheduled.clear();
            state.reload_snapshot = None;
            state.halt.send_replace(true);
            state.cancel.send_replace(true);
            state.driver.take()
        };
        if let Some(driver) = driver {
            let _ = driver.await;
        }
        self.wait_idle().await;
        lock(&self.inner.state).lifecycle = Lifecycle::Stopped;
        info!("定时任务停止完成");
    }

    async fn wait_idle(&self) {
        loop {
            let notified = self.inner.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.inflight.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }

    async fn drive(self, mut halted: watch::Receiver<bool>) {
        loop {
            let wait = self.process_due();
            let sleep = wait
                .and_then(|d| Duration::try_from(d).ok())
                .map_or(MAX_WAIT, |d| d.min(MAX_WAIT));
            tokio::select! {
                () = tokio::time::sleep(sleep) => {}
                () = self.inner.wake.notified() => {}
                _ = halted.wait_for(|stop| *stop) => break,
            }
        }
    }

    // ------------------------------------------------------------------
    // 计划循环
    // ------------------------------------------------------------------

    /// 按当前时钟处理一轮到期计划（`APScheduler` `_process_jobs`），返回距下一次到期的时长。
    ///
    /// 到期计划计算全部错过的触发时刻，合并为最后一次后提交；已有运行实例时记录
    /// “maximum number of running instances reached”并跳过本轮。单次计划提交后移除。
    pub fn process_due(&self) -> Option<SignedDuration> {
        let now = self.inner.clock.now();
        let tz = self.config().timezone;
        let mut submits = Vec::new();
        let workers;
        let next_wakeup;
        {
            let mut state = lock(&self.inner.state);
            if !state.accepting() {
                return None;
            }
            workers = state.workers.clone();
            let mut removed = Vec::new();
            let State {
                scheduled,
                instances,
                ..
            } = &mut *state;
            for (id, job) in scheduled.iter_mut() {
                let Some(first) = job.next_run_time else {
                    continue;
                };
                if first > now {
                    continue;
                }
                let mut run_times = Vec::new();
                let mut next = Some(first);
                while let Some(at) = next {
                    if at > now || run_times.len() >= 100_000 {
                        break;
                    }
                    run_times.push(at);
                    next = job.trigger.next_fire_time(Some(at), now);
                }
                let Some(&last) = run_times.last() else {
                    continue;
                };
                let runs = if job.coalesce { vec![last] } else { run_times };
                let running = instances.get(id).copied().unwrap_or(0);
                if running >= job.max_instances && job.poll_kwargs.is_some() {
                    debug!("定时任务 {id} 仍在运行，合并本次轮询");
                } else if running >= job.max_instances {
                    warn!(
                        "Execution of job \"{}\" skipped: maximum number of running instances reached ({})",
                        job.describe(&tz),
                        job.max_instances
                    );
                } else {
                    instances.insert(id.clone(), running + 1);
                    submits.push((id.clone(), job.clone(), runs));
                }
                match job.trigger.next_fire_time(Some(last), now) {
                    Some(next) => job.next_run_time = Some(next),
                    None => removed.push(id.clone()),
                }
            }
            for id in removed {
                scheduled.shift_remove(&id);
            }
            next_wakeup = scheduled.values().filter_map(|j| j.next_run_time).min();
        }
        for (id, job, runs) in submits {
            debug!("提交定时任务 {}", job.describe(&tz));
            let this = self.clone();
            let guard = InflightGuard::new(&self.inner);
            let workers = workers.clone();
            let tz = tz.clone();
            tokio::spawn(async move {
                let _guard = guard;
                let permit = workers.acquire_owned().await.ok();
                for run_time in runs {
                    if let Some(grace) = job.misfire_grace {
                        let late = this.inner.clock.now().duration_since(run_time);
                        if late > grace {
                            warn!(
                                "Run time of job \"{}\" was missed by {}",
                                job.describe(&tz),
                                format_timedelta(late)
                            );
                            continue;
                        }
                    }
                    let busy = || lock(&this.inner.state).is_active(&job.target);
                    if job.poll_kwargs.is_none() || !busy() {
                        this.start(&job.target, job.poll_kwargs.clone()).await;
                    }
                }
                drop(permit);
                let mut state = lock(&this.inner.state);
                if let Some(count) = state.instances.get_mut(&id) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        state.instances.remove(&id);
                    }
                }
            });
        }
        next_wakeup.map(|at| at.duration_since(now).max(SignedDuration::ZERO))
    }

    /// 计划中的下次运行时间（测试与诊断用）。
    #[must_use]
    pub fn next_run_time(&self, schedule_id: &str) -> Option<Timestamp> {
        lock(&self.inner.state)
            .scheduled
            .get(schedule_id)
            .and_then(|j| j.next_run_time)
    }

    /// 动态追加或替换一个带计划的任务（插件服务、一次性任务等）。调度器未运行时返回 `false`。
    #[must_use]
    pub fn add_job(&self, entry: CatalogEntry) -> bool {
        let config = self.config();
        let now = self.inner.clock.now();
        {
            let mut state = lock(&self.inner.state);
            if !state.accepting() {
                return false;
            }
            let job_id = entry.spec.job_id.clone();
            let runtime = Self::runtime_job(&mut state, &config, entry.spec.clone());
            state.jobs.insert(job_id.clone(), runtime);
            state.scheduled.shift_remove(&job_id);
            if let Some(schedule) = entry.schedule {
                let options = (entry.misfire_grace, entry.poll_kwargs);
                let scheduled = Self::scheduled_job(&config, &entry.spec, schedule, options, now);
                state.scheduled.insert(job_id, scheduled);
            }
        }
        self.inner.wake.notify_one();
        true
    }

    /// 移除任务及其计划；正在运行的实例不会被中断。
    pub fn remove_job(&self, job_id: &str) {
        let mut state = lock(&self.inner.state);
        state.scheduled.shift_remove(job_id);
        state.jobs.shift_remove(job_id);
    }

    // ------------------------------------------------------------------
    // 执行
    // ------------------------------------------------------------------

    fn prepare_job(&self, job_id: &str) -> Option<Prepared> {
        let started_at = self.format_time();
        let prepared = {
            let mut state = lock(&self.inner.state);
            if !state.accepting() {
                return None;
            }
            let active = state.is_active(job_id);
            let job = state.jobs.get_mut(job_id)?;
            if active || job.running {
                warn!("定时任务 {job_id} - {} 正在运行 ...", job.spec.name);
                return None;
            }
            job.running = true;
            job.last_started_at = Some(started_at.clone());
            job.last_finished_at = None;
            job.last_error = None;
            if job.once {
                job.once_pending = false;
            }
            let prepared = Prepared {
                job_id: job_id.to_owned(),
                name: job.spec.name.clone(),
                generation: job.generation,
                func: job.spec.func.clone(),
                kwargs: job.spec.kwargs.clone(),
                timeout: job.timeout,
                provider: job
                    .spec
                    .provider_name
                    .clone()
                    .unwrap_or_else(|| SYSTEM_PROVIDER.to_owned()),
            };
            state
                .active
                .insert(job_id.to_owned(), HashSet::from([prepared.generation]));
            prepared
        };
        let helper = self.inner.progress.helper(Self::progress_key(job_id));
        helper.start();
        let display = if prepared.name.is_empty() {
            job_id
        } else {
            prepared.name.as_str()
        };
        let data = json!({
            "id": job_id,
            "_generation": prepared.generation,
            "name": prepared.name,
            "provider": prepared.provider,
            "status": "running",
            "success": null,
            "started_at": started_at,
            "finished_at": null,
            "error": null,
        });
        helper.update(
            Some(0.0),
            Some(&format!("{display} 开始执行 ...")),
            data.as_object(),
        );
        Some(prepared)
    }

    fn context(&self, prepared: &Prepared, kwargs: Option<Map<String, Value>>) -> JobContext {
        let inner = Arc::downgrade(&self.inner);
        let job_id = prepared.job_id.clone();
        let generation = prepared.generation;
        let mut base = Map::new();
        base.insert("id".into(), Value::String(prepared.job_id.clone()));
        base.insert("_generation".into(), json!(generation));
        base.insert("name".into(), Value::String(prepared.name.clone()));
        base.insert("provider".into(), Value::String(prepared.provider.clone()));
        base.insert("status".into(), Value::String("running".into()));
        base.insert("success".into(), Value::Null);
        JobContext {
            job_id: prepared.job_id.clone(),
            kwargs: kwargs
                .filter(|k| !k.is_empty())
                .unwrap_or_else(|| prepared.kwargs.clone()),
            progress: Some(ProgressCallback {
                helper: self
                    .inner
                    .progress
                    .helper(Self::progress_key(&prepared.job_id)),
                base,
                is_current: Arc::new(move || {
                    inner.upgrade().is_some_and(|inner| {
                        lock(&inner.state)
                            .jobs
                            .get(&job_id)
                            .is_some_and(|job| job.generation == generation)
                    })
                }),
            }),
        }
    }

    /// 执行任务（Python `Scheduler.start`）。
    ///
    /// 准入失败（未运行、任务不存在、已在运行）返回 `false`。阻塞任务等待执行结束后返回；
    /// 异步任务提交后立即返回，在后台执行并收尾。`kwargs` 非空时替换声明的默认参数。
    pub async fn start(&self, job_id: &str, kwargs: Option<Map<String, Value>>) -> bool {
        let Some(prepared) = self.prepare_job(job_id) else {
            return false;
        };
        let ctx = self.context(&prepared, kwargs);
        let guard = InflightGuard::new(&self.inner);
        let this = self.clone();
        match prepared.func.clone() {
            JobFn::Async(func) => {
                let mut cancel = lock(&self.inner.state).cancel.subscribe();
                tokio::spawn(async move {
                    let _guard = guard;
                    // 单独成任务：执行中 panic 也会回到这里收尾，不会一直显示“正在运行”。
                    let mut running = AbortOnDrop(tokio::spawn(async move { func(ctx).await }));
                    let timeout = prepared.timeout;
                    let outcome = tokio::select! {
                        result = async {
                            match timeout {
                                Some(secs) => tokio::time::timeout(Duration::from_secs(secs), &mut running.0).await.ok(),
                                None => Some((&mut running.0).await),
                            }
                        } => Some(result),
                        _ = cancel.wait_for(|stop| *stop) => None,
                    };
                    let (success, error) = match outcome {
                        None => (false, Some("任务已取消".to_owned())),
                        Some(None) => {
                            let message =
                                format!("任务执行超时（{} 秒）", timeout.unwrap_or_default());
                            this.handle_job_error(&prepared.job_id, &prepared.name, &message);
                            (false, Some(message))
                        }
                        Some(Some(Ok(result))) => this.outcome(&prepared, result),
                        Some(Some(Err(join))) => this.crashed(&prepared, &join),
                    };
                    // 先等被取消的任务真正退出，再允许下一次启动。
                    running.0.abort();
                    if !running.0.is_finished() {
                        let _ = (&mut running.0).await;
                    }
                    this.finish_job(&prepared, success, error.as_deref());
                });
                true
            }
            JobFn::Blocking(func) => {
                let handle = tokio::spawn(async move {
                    let _guard = guard;
                    let joined = tokio::task::spawn_blocking(move || func(ctx)).await;
                    let (success, error) = match joined {
                        Ok(result) => this.outcome(&prepared, result),
                        Err(join) => this.crashed(&prepared, &join),
                    };
                    this.finish_job(&prepared, success, error.as_deref());
                });
                let _ = handle.await;
                true
            }
        }
    }

    fn crashed(&self, prepared: &Prepared, join: &JoinError) -> (bool, Option<String>) {
        let message = format!("任务异常退出：{join}");
        self.handle_job_error(&prepared.job_id, &prepared.name, &message);
        (false, Some(message))
    }

    fn outcome(
        &self,
        prepared: &Prepared,
        result: Result<(), JobFailure>,
    ) -> (bool, Option<String>) {
        match result {
            Ok(()) => (true, None),
            Err(JobFailure::Returned(message)) => (
                false,
                Some(
                    message
                        .filter(|m| !m.is_empty())
                        .unwrap_or_else(|| "定时任务返回失败".to_owned()),
                ),
            ),
            Err(JobFailure::Error(message)) => {
                self.handle_job_error(&prepared.job_id, &prepared.name, &message);
                (false, Some(message))
            }
        }
    }

    /// 记录任务异常、推送系统消息并广播 `SystemError`（Python `_handle_job_error`）。
    fn handle_job_error(&self, job_id: &str, name: &str, message: &str) {
        error!("定时任务 {name} 执行失败：{message}");
        if let Some(sink) = lock(&self.inner.message_sink).clone() {
            sink(&format!("{name} 执行失败"), message);
        }
        if let Some(bus) = lock(&self.inner.bus).clone() {
            bus.post(
                EventType::SystemError,
                Some(json!({
                    "type": "scheduler",
                    "scheduler_id": job_id,
                    "scheduler_name": name,
                    "error": message,
                    "traceback": message,
                })),
                None,
            );
        }
    }

    /// 写入终态与进度并释放运行所有权（Python `_finish_job`）。
    fn finish_job(&self, prepared: &Prepared, success: bool, error: Option<&str>) {
        let finished_at = self.format_time();
        let job_id = prepared.job_id.as_str();
        let generation = prepared.generation;
        {
            let mut state = lock(&self.inner.state);
            let current = state
                .jobs
                .get_mut(job_id)
                .filter(|job| job.generation == generation);
            let Some(job) = current else {
                state.release(job_id, generation);
                return;
            };
            job.running = false;
            job.last_finished_at = Some(finished_at.clone());
            job.last_error = error.map(str::to_owned);
        }
        let helper = self.inner.progress.helper(Self::progress_key(job_id));
        let value = if success {
            100.0
        } else {
            py_float(helper.get().as_ref().and_then(|p| p.get("value")))
        };
        let data = json!({
            "id": job_id,
            "_generation": generation,
            "name": prepared.name,
            "provider": prepared.provider,
            "status": if success { "success" } else { "failed" },
            "success": success,
            "finished_at": finished_at,
            "error": error,
        });
        helper.end(
            &format!(
                "{} {}",
                prepared.name,
                if success {
                    "执行完成"
                } else {
                    "执行失败"
                }
            ),
            data.as_object(),
            Some(value),
        );
        lock(&self.inner.state).release(job_id, generation);
    }

    // ------------------------------------------------------------------
    // 查询
    // ------------------------------------------------------------------

    /// 查询执行进度（Python `get_progress`）；任务与进度都不存在时返回 `None`。
    #[must_use]
    pub fn get_progress(&self, job_id: &str) -> Option<ScheduleProgress> {
        if job_id.is_empty() {
            return None;
        }
        let state = lock(&self.inner.state);
        self.progress_locked(&state, job_id)
    }

    fn progress_locked(&self, state: &State, job_id: &str) -> Option<ScheduleProgress> {
        let job = state.jobs.get(job_id);
        let job_name = job.map_or_else(|| job_id.to_owned(), |j| j.spec.name.clone());
        let provider_name = job.map(|j| {
            j.spec
                .provider_name
                .clone()
                .unwrap_or_else(|| SYSTEM_PROVIDER.to_owned())
        });
        let running = job.is_some_and(|j| state.is_active(job_id) || j.running);
        let mut detail = self
            .inner
            .progress
            .helper(Self::progress_key(job_id))
            .get()
            .unwrap_or_default();
        if job.is_none() && detail.is_empty() {
            return None;
        }
        let mut data = match detail.get("data") {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        let progress_generation = data.shift_remove("_generation");
        if let (Some(job), Some(generation)) = (job, progress_generation)
            && !generation.is_null()
            && generation.as_u64() != Some(job.generation)
        {
            detail = Map::new();
            data = Map::new();
        }
        let value = py_float(detail.get("value")).clamp(0.0, 100.0);
        let value = if value.is_nan() { 0.0 } else { value };
        Some(ScheduleProgress {
            id: Some(job_id.to_owned()),
            name: str_or(data.get("name"), Some(job_name)),
            provider: str_or(data.get("provider"), provider_name),
            execution_group: job
                .map_or("default", |j| j.spec.execution_group())
                .to_owned(),
            enable: Some(detail.get("enable").map_or(running, truthy)),
            value: Some(value),
            text: detail
                .get("text")
                .and_then(|t| t.as_str().map(str::to_owned)),
            status: str_or(
                data.get("status"),
                Some(if running { "running" } else { "waiting" }.to_owned()),
            ),
            success: data.get("success").and_then(Value::as_bool),
            started_at: str_or(
                data.get("started_at"),
                job.and_then(|j| j.last_started_at.clone()),
            ),
            finished_at: str_or(
                data.get("finished_at"),
                job.and_then(|j| j.last_finished_at.clone()),
            ),
            error: str_or(data.get("error"), job.and_then(|j| j.last_error.clone())),
            data: Some(data),
        })
    }

    fn info(
        &self,
        state: &State,
        job_id: &str,
        name: Option<String>,
        provider: Option<String>,
        status: &str,
        next_run: Option<String>,
    ) -> ScheduleInfo {
        let progress = self.progress_locked(state, job_id);
        let execution_group = state
            .jobs
            .get(job_id)
            .map_or("default", |j| j.spec.execution_group())
            .to_owned();
        ScheduleInfo {
            id: Some(job_id.to_owned()),
            name,
            provider,
            execution_group,
            status: Some(status.to_owned()),
            next_run,
            progress: Some(progress.as_ref().and_then(|p| p.value).unwrap_or(0.0)),
            progress_text: progress.as_ref().and_then(|p| p.text.clone()),
            progress_enable: Some(progress.as_ref().and_then(|p| p.enable).unwrap_or(false)),
            progress_detail: progress,
        }
    }

    /// 当前所有任务（Python `Scheduler.list`）：先列正在运行的插件任务，再按下次运行时间列计划，
    /// 最后列仅手动执行的任务。热重载期间返回重载前的快照。
    #[must_use]
    pub fn list(&self) -> Vec<ScheduleInfo> {
        let now = self.inner.clock.now();
        let state = lock(&self.inner.state);
        if !matches!(state.lifecycle, Lifecycle::Running) {
            if matches!(state.lifecycle, Lifecycle::Reloading | Lifecycle::Starting)
                && let Some(snapshot) = &state.reload_snapshot
            {
                return snapshot.clone();
            }
            return Vec::new();
        }
        let mut result = Vec::new();
        let mut added: Vec<String> = Vec::new();
        for (job_id, job) in &state.jobs {
            let provider = job.spec.provider_name.clone().filter(|p| !p.is_empty());
            if (state.is_active(job_id) || job.running)
                && !job.spec.name.is_empty()
                && provider.is_some()
            {
                if !added.contains(job_id) {
                    added.push(job_id.clone());
                }
                result.push(self.info(
                    &state,
                    job_id,
                    Some(job.spec.name.clone()),
                    provider,
                    "正在运行",
                    None,
                ));
            }
        }
        let mut scheduled: Vec<(&String, &ScheduledJob)> = state.scheduled.iter().collect();
        scheduled.sort_by_key(|(_, job)| job.next_run_time);
        for (schedule_id, scheduled_job) in scheduled {
            let job_id = schedule_id.split('|').next().unwrap_or_default().to_owned();
            if added.contains(&job_id) {
                continue;
            }
            added.push(job_id.clone());
            let Some(job) = state.jobs.get(&job_id) else {
                continue;
            };
            let status = if state.is_active(&job_id) || job.running {
                "正在运行"
            } else {
                "等待"
            };
            result.push(
                self.info(
                    &state,
                    &job_id,
                    Some(scheduled_job.name.clone()),
                    Some(
                        job.spec
                            .provider_name
                            .clone()
                            .unwrap_or_else(|| SYSTEM_PROVIDER.to_owned()),
                    ),
                    status,
                    Some(time_difference(scheduled_job.next_run_time, now)),
                ),
            );
        }
        for (job_id, job) in &state.jobs {
            if !job.spec.manual || added.contains(job_id) {
                continue;
            }
            added.push(job_id.clone());
            let status = if state.is_active(job_id) {
                "正在运行"
            } else {
                "等待"
            };
            result.push(
                self.info(
                    &state,
                    job_id,
                    Some(job.spec.name.clone()),
                    Some(
                        job.spec
                            .provider_name
                            .clone()
                            .unwrap_or_else(|| SYSTEM_PROVIDER.to_owned()),
                    ),
                    status,
                    None,
                ),
            );
        }
        result
    }

    // ------------------------------------------------------------------
    // 一次性任务
    // ------------------------------------------------------------------

    /// 插件一次性任务的运行时 ID（`{pid}_once_{job_id}`）。
    #[must_use]
    pub fn once_job_id(pid: &str, job_id: &str) -> String {
        format!("{pid}_{PLUGIN_ONCE_JOB_SEGMENT}_{job_id}")
    }

    /// 追加延迟执行一次的任务（Python `add_plugin_once_job`）。同一插件内同 ID 重复追加时替换
    /// 尚未执行的旧任务；调度器未运行或 ID 无效时返回 `false`。
    #[allow(clippy::too_many_arguments)]
    pub fn add_once_job(
        &self,
        pid: &str,
        job_id: &str,
        func: JobFn,
        name: &str,
        delay_seconds: f64,
        kwargs: Option<Map<String, Value>>,
        provider_name: Option<&str>,
    ) -> bool {
        if pid.is_empty() || job_id.is_empty() || job_id.contains('|') {
            error!("插件一次性任务 ID 无效：{pid} - {job_id}");
            return false;
        }
        let runtime_id = Self::once_job_id(pid, job_id);
        let config = self.config();
        let now = self.inner.clock.now();
        let provider = provider_name
            .filter(|p| !p.is_empty())
            .unwrap_or(pid)
            .to_owned();
        {
            let mut state = lock(&self.inner.state);
            if !state.accepting() {
                warn!("调度器未运行，无法注册插件一次性任务：{pid} - {name}");
                return false;
            }
            // 回收该插件已执行完的一次性任务状态。
            let finished: Vec<String> = state
                .jobs
                .iter()
                .filter(|(id, job)| {
                    job.once
                        && job.pid.as_deref() == Some(pid)
                        && !(job.once_pending
                            || state.scheduled.contains_key(*id)
                            || state.is_active(id)
                            || job.running)
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in finished {
                state.jobs.shift_remove(&id);
            }
            state.scheduled.shift_remove(&runtime_id);
            let spec = JobSpec::new(runtime_id.clone(), name, func, format!("plugin:{pid}"))
                .with_kwargs(kwargs.unwrap_or_default())
                .with_provider(provider.clone());
            let mut runtime = Self::runtime_job(&mut state, &config, spec.clone());
            runtime.once = true;
            runtime.once_pending = true;
            runtime.pid = Some(pid.to_owned());
            state.jobs.insert(runtime_id.clone(), runtime);
            let run_at = super::timer::after_seconds(now, delay_seconds);
            let scheduled =
                Self::scheduled_job(&config, &spec, JobSchedule::At(run_at), (None, None), now);
            state.scheduled.insert(runtime_id, scheduled);
        }
        self.inner.wake.notify_one();
        info!(
            "注册插件一次性任务：{provider} - {name}，{} 秒后执行",
            display_seconds(delay_seconds)
        );
        true
    }
}

/// Python `str(timedelta)`：`0:00:05.250000`、`1 day, 2:03:04`。
#[must_use]
pub fn format_timedelta(duration: SignedDuration) -> String {
    let micros = duration.as_micros();
    let total = micros.div_euclid(1_000_000);
    let frac = micros.rem_euclid(1_000_000);
    let days = total.div_euclid(86_400);
    let rest = total.rem_euclid(86_400);
    let mut text = String::new();
    if days != 0 {
        let _ = write!(
            text,
            "{days} day{}, ",
            if days.abs() == 1 { "" } else { "s" }
        );
    }
    let _ = write!(
        text,
        "{}:{:02}:{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    );
    if frac != 0 {
        let _ = write!(text, ".{frac:06}");
    }
    text
}
