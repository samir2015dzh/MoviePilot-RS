//! 站点数据的装配（工单 #68；Python 定时服务的 `sitedata_refresh` 与 `SiteChain` 的 `SiteUpdated` 处理函数）。
//!
//! 任务始终登记，可以手动启动；`SITEDATA_REFRESH_INTERVAL` 有效时才有计划，变更时随定时任务一起重建
//! （见 [`crate::cookiecloud`]）。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mp_api::AppState;
use mp_auth::service::AuthService;
use mp_runtime::event::{BoxFuture, EventBus, EventHandler, EventType, HandlerError};
use mp_runtime::scheduler::{
    CatalogEntry, JobContext, JobFailure, JobFn, JobSchedule, JobSpec, Scheduler,
};
use mp_site_access::{RefreshHost, SiteData};
use serde_json::{Map, Value};

use crate::cookiecloud::MAX_INTERVAL_MINUTES;

/// 事件处理器所属类（Python 按 `模块.类.方法` 登记）。
const HANDLER_CLASS: &str = "app.chain.site.SiteChain";

/// 站点数据刷新任务与站点更新事件的处理。
#[derive(Clone)]
pub struct SiteDataJob {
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

impl RefreshHost for Host {
    fn stopped(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>) {
        self.ctx.progress(Some(value), Some(text), data.as_ref());
    }
}

/// 定时计划：间隔的单位是小时；不是正数时没有计划。
fn schedule(hours: i64) -> Option<JobSchedule> {
    let minutes = Some(hours).filter(|hours| *hours > 0)?.saturating_mul(60);
    Some(JobSchedule::Interval {
        every: jiff::SignedDuration::from_mins(minutes.min(MAX_INTERVAL_MINUTES)),
        run_now: false,
    })
}

/// 一次站点更新事件的处理。
type Handle = for<'a> fn(&'a SiteData, &'a Value) -> BoxFuture<'a, Result<(), String>>;

const HANDLERS: [(&str, Handle); 3] = [
    ("cache_site_icon", |data, event| {
        Box::pin(data.on_updated_icon(event))
    }),
    ("clear_site_data", |data, event| {
        Box::pin(data.on_updated_clear(event))
    }),
    ("cache_site_userdata", |data, event| {
        Box::pin(data.on_updated_refresh(event))
    }),
];

impl SiteDataJob {
    /// 组合；须在异步运行时内调用。
    pub fn new(state: AppState, auth: Arc<AuthService>) -> Self {
        Self {
            state,
            auth,
            handle: tokio::runtime::Handle::current(),
            stopping: Arc::default(),
        }
    }

    /// 系统正在停止：在途的刷新处理完当前站点后结束。
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    /// 刷新全部站点（Python 是普通函数）：在阻塞线程上执行到底，不受异步任务的超时预算约束。
    fn run(&self, ctx: JobContext) -> Result<(), JobFailure> {
        let host = Host {
            ctx,
            stopping: Arc::clone(&self.stopping),
        };
        let data = self.state.site_data(&self.auth);
        self.handle
            .block_on(data.refresh_all(&host))
            .map(|_| ())
            .map_err(JobFailure::error)
    }

    fn entry(&self) -> CatalogEntry {
        let job = self.clone();
        let func = JobFn::blocking(move |ctx| job.run(ctx));
        CatalogEntry {
            schedule: schedule(self.auth.settings().sitedata_refresh_interval),
            ..CatalogEntry::unscheduled(JobSpec::new(
                "sitedata_refresh",
                "站点数据刷新",
                func,
                "site",
            ))
        }
    }

    /// 登记任务目录与站点更新事件的处理。
    pub fn register(&self, scheduler: &Scheduler, bus: &EventBus) {
        let job = self.clone();
        scheduler.add_catalog(Arc::new(move |_config| vec![job.entry()]));
        for (name, handle) in HANDLERS {
            let (state, auth) = (self.state.clone(), Arc::clone(&self.auth));
            let handler =
                EventHandler::asynchronous(format!("{HANDLER_CLASS}.{name}"), move |event| {
                    let data = state.site_data(&auth);
                    Box::pin(
                        async move { handle(&data, &event.event_data).await.map_err(HandlerError) },
                    )
                })
                .with_class(HANDLER_CLASS);
            bus.add_listener(EventType::SiteUpdated, handler, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::RwLock;

    use mp_runtime::clock::SystemClock;
    use mp_runtime::progress::ProgressStore;
    use mp_runtime::scheduler::SchedulerConfig;

    use super::*;

    #[test]
    fn schedule_follows_interval_hours() {
        let Some(JobSchedule::Interval { every, run_now }) = schedule(6) else {
            panic!("应有计划");
        };
        assert_eq!((every.as_mins(), run_now), (360, false));
        assert!(schedule(0).is_none());
        assert!(schedule(-1).is_none());
        assert!(schedule(i64::MAX).is_some());
    }

    /// 任务与三个事件处理器都已登记；资源包没有启动时任务记为失败，不影响其他处理器。
    #[tokio::test(flavor = "multi_thread")]
    async fn job_and_event_handlers_are_registered() {
        // 指向不存在的目录，不读取本机配置。
        let env = mp_config::Environment::new([(
            "CONFIG_DIR".to_owned(),
            "/nonexistent/moviepilot-test".to_owned(),
        )]);
        let values = mp_config::SettingValues::defaults(&env);
        let settings = mp_config::Settings::from_values(env, values);
        let config = SchedulerConfig::from_settings(&settings);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://nobody@127.0.0.1:1/none")
            .unwrap();
        let auth = Arc::new(AuthService::new(pool, Arc::new(RwLock::new(settings))));
        let state = AppState::new(Arc::new(mp_api::Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&auth));
        let bus = EventBus::new();
        bus.start();
        let scheduler = Scheduler::new(config, Arc::new(SystemClock), ProgressStore::new());
        let job = SiteDataJob::new(state, auth);
        job.register(&scheduler, &bus);
        let entry = job.entry();
        assert_eq!(entry.spec.job_id, "sitedata_refresh");
        assert!(entry.schedule.is_some());
        let mut handlers: Vec<String> = bus
            .visualize_handlers()
            .into_iter()
            .filter(|h| h.event_type == "site.updated")
            .map(|h| h.handler_identifier)
            .collect();
        handlers.sort();
        assert_eq!(
            handlers,
            ["cache_site_icon", "cache_site_userdata", "clear_site_data"]
                .map(|name| format!("{HANDLER_CLASS}.{name}"))
        );
        scheduler.init().await.unwrap();
        assert!(scheduler.start("sitedata_refresh", None).await);
        let progress = scheduler.get_progress("sitedata_refresh").unwrap();
        assert_eq!(progress.status.as_deref(), Some("failed"));
        job.stop();
        scheduler.stop().await;
        bus.stop().await;
    }
}
