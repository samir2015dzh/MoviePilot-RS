//! 订阅搜索的定时任务（工单 #82；Python 定时服务的 `subscribe_search`、`new_subscribe_search` 与
//! `subscribe_search_queue`）。
//!
//! | 任务 | 计划 | 作用 |
//! | --- | --- | --- |
//! | `subscribe_search` | 每 5 分钟，仅在 `SUBSCRIBE_SEARCH` 开启时 | 搜索已到期的订阅，周期为 `SUBSCRIBE_SEARCH_INTERVAL` 小时或订阅自己的设置 |
//! | `new_subscribe_search` | 每 5 分钟 | 补搜仍为新增状态的订阅 |
//! | `subscribe_search_queue` | 启动 5 秒后开始，每 10 秒 | 继续等待中、停机交还或租约过期的任务；接口的手动搜索也由它执行 |
//!
//! 停机由搜索的停止标志（`SearchRuntime::stop`）通知：在途页面请求立即结束，当前任务带着检查点交还队列。

use std::sync::Arc;

use jiff::SignedDuration;
use mp_api::AppState;
use mp_auth::service::AuthService;
use mp_runtime::scheduler::{
    CatalogEntry, JobContext, JobFailure, JobFn, JobSchedule, JobSpec, Scheduler,
};
use mp_subscribe::metadata::CheckHost;
use mp_subscribe_search::consumer::RESUME_LIMIT;
use mp_subscribe_search::error::redact;
use mp_subscribe_search::{SearchRequest, SubscriptionSearch};
use serde_json::{Map, Value, json};

/// 定时检查的间隔（分钟）。
const CHECK_MINUTES: i64 = 5;
/// 队列轮询的间隔与首次延迟（秒）。
const POLL_SECONDS: i64 = 10;
const FIRST_POLL_SECONDS: i64 = 5;

/// 订阅搜索的三个任务。
#[derive(Clone)]
pub struct SubscribeSearchJobs {
    state: AppState,
    auth: Arc<AuthService>,
    handle: tokio::runtime::Handle,
}

/// 任务进度。
struct Host(JobContext);

impl CheckHost for Host {
    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>) {
        self.0.progress(Some(value), Some(text), data.as_ref());
    }
}

/// 继续队列任务的参数：最多处理的任务数与手动搜索的订阅。
fn resume_args(kwargs: &Map<String, Value>) -> (usize, Vec<i64>) {
    let limit = kwargs.get("limit").and_then(Value::as_u64);
    let limit = limit.and_then(|limit| usize::try_from(limit).ok());
    let ids = kwargs.get("manual_sids").and_then(Value::as_array);
    let ids = ids.into_iter().flatten().filter_map(Value::as_i64);
    (limit.unwrap_or(RESUME_LIMIT), ids.collect())
}

/// 定时检查的请求；周期只来自任务声明。
fn search_request(kwargs: &Map<String, Value>) -> SearchRequest {
    SearchRequest {
        state: kwargs
            .get("state")
            .and_then(Value::as_str)
            .map(str::to_owned),
        scheduled_interval: kwargs.get("scheduled_interval").and_then(Value::as_i64),
        ..SearchRequest::default()
    }
}

impl SubscribeSearchJobs {
    /// 组合；须在异步运行时内调用。
    pub fn new(state: AppState, auth: Arc<AuthService>) -> Self {
        Self {
            state,
            auth,
            handle: tokio::runtime::Handle::current(),
        }
    }

    async fn service(&self) -> Result<SubscriptionSearch, JobFailure> {
        self.state
            .subscription_search(&self.auth)
            .await
            .map_err(|error| JobFailure::error(format!("{error:?}")))
    }

    /// 执行一轮（Python 是普通函数）：在阻塞线程上执行到底，不受异步任务的超时预算约束，重载定时服务也不会打断。
    fn run(&self, ctx: JobContext, resume: bool) -> Result<(), JobFailure> {
        if self.state.search_runtime().stop.is_stopped() {
            return Ok(());
        }
        let kwargs = ctx.kwargs.clone();
        let host = Host(ctx);
        self.handle.block_on(async {
            let service = self.service().await?;
            let result = if resume {
                let (limit, ids) = resume_args(&kwargs);
                service.resume(limit, &ids, &host).await
            } else {
                let request = search_request(&kwargs);
                service.run(&request, &host).await.map(|_| ())
            };
            result.map_err(|error| JobFailure::error(redact(&error.to_string())))
        })
    }

    fn spec(&self, id: &str, name: &str, kwargs: Value, resume: bool) -> JobSpec {
        let job = self.clone();
        let func = JobFn::blocking(move |ctx| job.run(ctx, resume));
        let kwargs = match kwargs {
            Value::Object(kwargs) => kwargs,
            _ => Map::new(),
        };
        JobSpec::new(id, name, func, "subscription").with_kwargs(kwargs)
    }

    /// 按当前配置生成任务目录条目。
    fn entries(&self) -> Vec<CatalogEntry> {
        let settings = self.auth.settings();
        let every = JobSchedule::Interval {
            every: SignedDuration::from_mins(CHECK_MINUTES),
            run_now: false,
        };
        let fallback = self.spec(
            "subscribe_search",
            "订阅搜索补全",
            json!({"state": "R", "scheduled_interval": settings.subscribe_search_interval}),
            false,
        );
        let new = self.spec(
            "new_subscribe_search",
            "新增订阅搜索",
            json!({"state": "N"}),
            false,
        );
        let queue = self
            .spec(
                "subscribe_search_queue",
                "恢复订阅搜索队列",
                json!({}),
                true,
            )
            .with_timeout(Some(0));
        let poll = JobSchedule::IntervalAfter {
            every: SignedDuration::from_secs(POLL_SECONDS),
            first_after: SignedDuration::from_secs(FIRST_POLL_SECONDS),
        };
        vec![
            if settings.subscribe_search {
                CatalogEntry::scheduled(fallback, every.clone())
            } else {
                CatalogEntry::unscheduled(fallback)
            },
            CatalogEntry::scheduled(new, every),
            CatalogEntry::scheduled(queue, poll).polling(Map::new()),
        ]
    }

    /// 登记任务目录；`SUBSCRIBE_SEARCH`、`SUBSCRIBE_SEARCH_INTERVAL` 变更时由 [`crate::cookiecloud`] 的监听重建。
    pub fn register(&self, scheduler: &Scheduler) {
        let jobs = self.clone();
        scheduler.add_catalog(Arc::new(move |_config| jobs.entries()));
    }
}
