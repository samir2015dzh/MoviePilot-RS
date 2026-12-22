//! 订阅刷新的定时任务（工单 #81；Python 定时服务的 `subscribe_refresh`）。
//!
//! 首页抓取模式每分钟检查一次到期站点，各站点的实际访问时刻由保存的排程决定，重启后沿用；站点订阅模式按
//! `SUBSCRIBE_RSS_INTERVAL` 刷新全部相关站点。`/subscribe/refresh` 与定时服务页面手动启动时立即刷新全部相关站点。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jiff::SignedDuration;
use mp_api::AppState;
use mp_auth::service::AuthService;
use mp_runtime::scheduler::{
    CatalogEntry, JobContext, JobFailure, JobFn, JobSchedule, JobSpec, Scheduler,
};
use mp_subscribe::metadata::CheckHost;
use mp_subscribe_refresh::RefreshRequest;
use serde_json::{Map, Value, json};

use crate::cookiecloud::MAX_INTERVAL_MINUTES;

/// 首页抓取模式首次检查前的延迟（秒）。
const FIRST_POLL_SECONDS: i64 = 15;

/// 订阅刷新任务。
#[derive(Clone)]
pub struct SubscribeRefreshJob {
    state: AppState,
    auth: Arc<AuthService>,
    handle: tokio::runtime::Handle,
    stopping: Arc<AtomicBool>,
}

/// 一次执行的宿主：任务进度与停止标志。
struct Host {
    ctx: JobContext,
    stopping: Arc<AtomicBool>,
}

impl CheckHost for Host {
    fn stopped(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>) {
        self.ctx.progress(Some(value), Some(text), data.as_ref());
    }
}

/// 任务参数；没有给出的按定时服务页面的手动启动处理。
fn request(kwargs: &Map<String, Value>) -> RefreshRequest {
    let text = |name| kwargs.get(name).and_then(Value::as_str).map(str::to_owned);
    RefreshRequest {
        mtype: text("mtype"),
        source: text("source").unwrap_or_else(|| "automatic".to_owned()),
        scheduled: kwargs.get("scheduled") == Some(&Value::Bool(true)),
    }
}

impl SubscribeRefreshJob {
    /// 组合；须在异步运行时内调用。
    pub fn new(state: AppState, auth: Arc<AuthService>) -> Self {
        Self {
            state,
            auth,
            handle: tokio::runtime::Handle::current(),
            stopping: Arc::default(),
        }
    }

    /// 系统正在停止：不再访问新站点、匹配订阅或提交下载，在途站点限时收尾。
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    /// 刷新一轮（Python 是普通函数）：在阻塞线程上执行到底，不受异步任务的超时预算约束，重载定时服务也不会打断。
    fn run(&self, ctx: JobContext) -> Result<(), JobFailure> {
        let request = request(&ctx.kwargs);
        let host = Host {
            ctx,
            stopping: Arc::clone(&self.stopping),
        };
        if host.stopped() {
            return Ok(());
        }
        self.handle.block_on(async {
            let service = self
                .state
                .subscribe_refresh(&self.auth)
                .await
                .map_err(|error| JobFailure::error(format!("{error:?}")))?;
            service
                .refresh(&request, &host)
                .await
                .map_err(JobFailure::error)
        })
    }

    /// 按当前配置生成任务目录条目。
    fn entry(&self) -> CatalogEntry {
        let job = self.clone();
        let func = JobFn::blocking(move |ctx| job.run(ctx));
        let spec = |name: &str| {
            JobSpec::new("subscribe_refresh", name, func, "subscription").with_timeout(Some(0))
        };
        let settings = self.auth.settings();
        if settings.subscribe_mode == "spider" {
            let schedule = JobSchedule::IntervalAfter {
                every: SignedDuration::from_mins(1),
                first_after: SignedDuration::from_secs(FIRST_POLL_SECONDS),
            };
            let kwargs = Map::from_iter([("scheduled".to_owned(), json!(true))]);
            return CatalogEntry::scheduled(spec("订阅刷新"), schedule).polling(kwargs);
        }
        let minutes = settings
            .subscribe_rss_interval
            .clamp(1, MAX_INTERVAL_MINUTES);
        CatalogEntry::scheduled(
            spec("RSS订阅刷新"),
            JobSchedule::Interval {
                every: SignedDuration::from_mins(minutes),
                run_now: false,
            },
        )
    }

    /// 登记任务目录；`SUBSCRIBE_MODE`、`SUBSCRIBE_RSS_INTERVAL` 变更时由 [`crate::cookiecloud`] 的监听重建。
    pub fn register(&self, scheduler: &Scheduler) {
        let job = self.clone();
        scheduler.add_catalog(Arc::new(move |_config| vec![job.entry()]));
    }
}
