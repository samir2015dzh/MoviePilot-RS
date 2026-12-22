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

#[cfg(test)]
mod tests {
    use std::sync::RwLock;
    use std::time::Duration;

    use mp_api::Health;
    use mp_api::subscriptions::SubscriptionRuntime;
    use mp_config::{Environment, SettingValues, Settings};
    use mp_resource::service::SitesApi;
    use mp_resource::transport::BoxFuture;
    use mp_runtime::clock::{Clock as _, SystemClock};
    use mp_runtime::event::{EventBus, EventType};
    use mp_runtime::progress::ProgressStore;
    use mp_runtime::scheduler::SchedulerConfig;
    use mp_sitebridge::BridgeError;

    use super::*;
    use crate::cookiecloud::CookieCloudJob;
    use crate::subscribe_check::tests::Unknown;
    use crate::test_db::TestDb;

    /// 没有任何站点的资源包。
    #[derive(Debug)]
    struct NoSites;

    impl SitesApi for NoSites {
        fn auth_level(&self) -> BoxFuture<'_, Result<i64, BridgeError>> {
            Box::pin(async { Ok(2) })
        }
        fn authsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
            Box::pin(async { Ok(json!({})) })
        }
        fn indexsites(&self) -> BoxFuture<'_, Result<Value, BridgeError>> {
            Box::pin(async { Ok(json!({})) })
        }
        fn indexer<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Value, BridgeError>> {
            Box::pin(async { Ok(Value::Null) })
        }
        fn indexers(&self) -> BoxFuture<'_, Result<Vec<Value>, BridgeError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn check<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
            Box::pin(async { Ok((false, String::new())) })
        }
        fn check_user<'a>(
            &'a self,
            _: Option<&'a str>,
            _: Option<Value>,
        ) -> BoxFuture<'a, Result<(bool, String), BridgeError>> {
            Box::pin(async { Ok((false, String::new())) })
        }
    }

    struct TempDir(std::path::PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn arguments_decide_the_source_and_the_schedule() {
        let parse = |value: Value| request(value.as_object().unwrap());
        assert_eq!(parse(json!({})), RefreshRequest::default());
        let manual = parse(json!({"source": "manual", "mtype": "电影"}));
        assert_eq!(manual.source, "manual");
        assert_eq!(manual.mtype.as_deref(), Some("电影"));
        assert!(!manual.scheduled);
        assert!(parse(json!({"scheduled": true})).scheduled);
        assert!(!parse(json!({"scheduled": "true"})).scheduled);
    }

    /// 两种模式各有名称与间隔，随配置变更重建；定时触发按时间片，手动启动立即刷新并记录活动；停机后不再开始。
    #[tokio::test(flavor = "multi_thread")]
    async fn job_follows_the_mode_and_stops() {
        let db = TestDb::create("subscribe_refresh_job").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO subscribe (activity_key, name, year, type, media_source, media_id, state) \
             VALUES ('key-1', '电影甲', '2024', '电影', 'themoviedb', '200', 'R')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let name = format!("mp-refresh-job-{}", std::process::id());
        let dir = TempDir(std::env::temp_dir().join(name));
        std::fs::create_dir_all(&dir.0).unwrap();
        let env = Environment::new([("CONFIG_DIR".to_owned(), dir.0.display().to_string())]);
        let mut values = SettingValues::defaults(&env);
        values.subscribe_mode = "spider".into();
        values.config_dir = Some(dir.0.display().to_string());
        let settings = Settings::from_values(env, values);
        let config = SchedulerConfig::from_settings(&settings);
        let auth = Arc::new(AuthService::new(
            pool.clone(),
            Arc::new(RwLock::new(settings)),
        ));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&auth));
        state.set_sites_api(Arc::new(NoSites));
        state.set_subscriptions(SubscriptionRuntime {
            media: Some(Arc::new(Unknown::default())),
            ..SubscriptionRuntime::default()
        });
        let bus = EventBus::new();
        bus.start();
        let scheduler = Scheduler::new(config, Arc::new(SystemClock), ProgressStore::new());
        let job = SubscribeRefreshJob::new(state.clone(), Arc::clone(&auth));
        job.register(&scheduler);
        // 配置变更的监听
        CookieCloudJob::new(state, Arc::clone(&auth), bus.clone()).register(&scheduler);
        scheduler.init().await.unwrap();

        let next = || {
            let next = scheduler.next_run_time("subscribe_refresh").unwrap();
            next.duration_since(SystemClock.now()).as_secs()
        };
        assert_eq!(scheduler.list()[0].name.as_deref(), Some("订阅刷新"));
        assert!(next() <= 15);

        // 定时触发：没有站点，不匹配，也不留活动；排程快照已写入
        let count = || async {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM subscribeactivity")
                .fetch_one(&pool)
                .await
                .unwrap()
        };
        let polling = Map::from_iter([("scheduled".to_owned(), json!(true))]);
        assert!(scheduler.start("subscribe_refresh", Some(polling)).await);
        let progress = scheduler.get_progress("subscribe_refresh").unwrap();
        assert_eq!(progress.status.as_deref(), Some("success"), "{progress:?}");
        assert_eq!(count().await, 0);
        let saved = dir.0.join("temp/torrents/__subscribe_refresh_schedule__");
        assert!(saved.is_file());
        // 手动启动：没有共享候选，逐条订阅记录这一事实
        assert!(scheduler.start("subscribe_refresh", None).await);
        assert_eq!(count().await, 1);

        let change = |mode: &str, minutes: i64| {
            {
                let mut settings = auth.settings_handle().write().unwrap();
                let mut values = settings.values().clone();
                values.subscribe_mode = mode.into();
                values.subscribe_rss_interval = minutes;
                *settings = Settings::from_values(settings.environment().clone(), values);
            }
            let keys = json!({"key": ["SUBSCRIBE_MODE", "SUBSCRIBE_RSS_INTERVAL"]});
            bus.post(EventType::ConfigChanged, Some(keys), None);
        };
        for (mode, minutes, name, range) in [
            ("rss", 30, "RSS订阅刷新", 1700..=1800),
            ("rss", 0, "RSS订阅刷新", 0..=60),
            ("rss", 90, "RSS订阅刷新", 5300..=5400),
            ("spider", 90, "订阅刷新", 0..=15),
        ] {
            change(mode, minutes);
            let rebuilt = || scheduler.list()[0].name.as_deref() == Some(name);
            for _ in 0..1000 {
                if rebuilt() && range.contains(&next()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                rebuilt() && range.contains(&next()),
                "{mode} {minutes} {}",
                next()
            );
        }

        let before = count().await;
        job.stop();
        assert!(scheduler.start("subscribe_refresh", None).await);
        assert_eq!(count().await, before);
        scheduler.stop().await;
    }
}
