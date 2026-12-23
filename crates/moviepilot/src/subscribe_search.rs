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
use mp_subscribe::redact;
use mp_subscribe_search::consumer::RESUME_LIMIT;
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use mp_api::subscriptions::SubscriptionRuntime;
    use mp_config::Settings;
    use mp_runtime::clock::{Clock as _, SystemClock};
    use mp_runtime::event::{EventBus, EventType};
    use mp_runtime::progress::ProgressStore;
    use mp_runtime::scheduler::SchedulerConfig;
    use mp_subscribe_queue::SearchQueue;
    use mp_subscribe_queue::queue::EnqueueRequest;

    use super::*;
    use crate::config_reload::tests::{TempConfig, open};
    use crate::cookiecloud::CookieCloudJob;
    use crate::subscribe_check::tests::Unknown;

    #[test]
    fn arguments_decide_the_request() {
        let object = |value: Value| value.as_object().unwrap().clone();
        assert_eq!(resume_args(&Map::new()), (RESUME_LIMIT, Vec::new()));
        let args = resume_args(&object(json!({"limit": 2, "manual_sids": [3, "x", 5]})));
        assert_eq!(args, (2, vec![3, 5]));
        let request = search_request(&object(json!({"state": "R", "scheduled_interval": 24})));
        assert_eq!(request.state.as_deref(), Some("R"));
        assert_eq!(request.scheduled_interval, Some(24));
        assert!(!request.manual);
        assert_eq!(search_request(&Map::new()).state, None);
    }

    /// 三个任务的名称与计划；`SUBSCRIBE_SEARCH`、`SUBSCRIBE_SEARCH_INTERVAL` 变更后重建；停机后不再认领任务。
    #[tokio::test(flavor = "multi_thread")]
    async fn jobs_follow_the_settings_and_stop() {
        let config = TempConfig::new();
        let (_db, state, auth) = open("subscribe_search_job", &config).await;
        let pool = auth.pool();
        let ten_hours_ago =
            mp_runtime::clock::format_local(SystemClock.now() - SignedDuration::from_hours(10));
        sqlx::query(
            "INSERT INTO subscribe (activity_key, name, year, type, media_source, media_id, state, last_search) \
             VALUES ('key-1', '电影甲', '2024', '电影', 'themoviedb', '200', 'R', $1)",
        )
        .bind(ten_hours_ago)
        .execute(pool)
        .await
        .unwrap();
        state.set_subscriptions(SubscriptionRuntime {
            media: Some(Arc::new(Unknown::default())),
            ..SubscriptionRuntime::default()
        });
        let bus = EventBus::new();
        bus.start();
        let scheduler = Scheduler::new(
            SchedulerConfig::from_settings(&auth.settings()),
            Arc::new(SystemClock),
            ProgressStore::new(),
        );
        SubscribeSearchJobs::new(state.clone(), Arc::clone(&auth)).register(&scheduler);
        CookieCloudJob::new(state.clone(), Arc::clone(&auth), bus.clone()).register(&scheduler);
        scheduler.init().await.unwrap();

        let next = |job: &str| {
            let next = scheduler.next_run_time(job)?;
            Some(next.duration_since(SystemClock.now()).as_secs())
        };
        let change = async |enabled: bool, hours: i64| {
            {
                let mut settings = auth.settings_handle().write().unwrap();
                let mut values = settings.values().clone();
                values.subscribe_search = enabled;
                values.subscribe_search_interval = hours;
                *settings = Settings::from_values(settings.environment().clone(), values);
            }
            let keys = json!({"key": ["SUBSCRIBE_SEARCH", "SUBSCRIBE_SEARCH_INTERVAL"]});
            bus.post(EventType::ConfigChanged, Some(keys), None);
            for _ in 0..1000 {
                // 重建先清空再装上，清空的一瞬间两个任务都不在；后看另一个，它在就说明已经装好
                let rebuilt = next("subscribe_search").is_some() == enabled;
                if rebuilt && next("new_subscribe_search").is_some() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("定时任务没有重建");
        };
        assert!(next("new_subscribe_search").unwrap() <= 300);
        assert!(next("subscribe_search_queue").unwrap() <= 10);
        change(false, 24).await;
        assert!(next("new_subscribe_search").is_some());

        let tasks = async || {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM subscriptionsearchtask")
                .fetch_one(pool)
                .await
                .unwrap()
        };
        // 每次改成另一种状态再改回，确认新周期已随重建生效
        change(true, 24).await;
        assert!(next("subscribe_search").unwrap() <= 300);
        assert!(scheduler.start("subscribe_search", None).await);
        assert_eq!(tasks().await, 0, "十小时前搜索过，周期为 24 小时");
        change(false, 24).await;
        change(true, 5).await;
        assert!(scheduler.start("subscribe_search", None).await);
        assert_eq!(tasks().await, 1, "周期改为 5 小时后已到期");

        state.search_runtime().stop.stop();
        let request = EnqueueRequest {
            subscription_ids: &[1],
            source: "manual",
            priority: 120,
            ..EnqueueRequest::default()
        };
        let queue = SearchQueue::new(pool.clone(), Arc::new(SystemClock));
        queue.enqueue(&request).await.unwrap();
        let before = tasks().await;
        for job in [
            "subscribe_search_queue",
            "new_subscribe_search",
            "subscribe_search",
        ] {
            assert!(scheduler.start(job, None).await);
        }
        assert_eq!(tasks().await, before, "停机后不再安排搜索");
        let queued = "SELECT count(*) FROM subscriptionsearchtask WHERE state = 'queued'";
        let queued: i64 = sqlx::query_scalar(queued).fetch_one(pool).await.unwrap();
        assert_eq!(queued, 1, "停机后不再认领任务");
        scheduler.stop().await;
        bus.stop().await;
    }
}
