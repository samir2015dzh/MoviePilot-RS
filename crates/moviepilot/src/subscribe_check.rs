//! 订阅元数据检查的定时任务（工单 #79；Python 定时服务的 `subscribe_tmdb`）：每 6 小时一次，可由
//! `/subscribe/check` 手动启动并以 `mtype` 限定媒体类型。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mp_api::AppState;
use mp_auth::service::AuthService;
use mp_runtime::scheduler::{
    CatalogEntry, JobContext, JobFailure, JobFn, JobSchedule, JobSpec, Scheduler,
};
use mp_subscribe::metadata::CheckHost;
use serde_json::{Map, Value};

/// 检查间隔（小时）。
const INTERVAL_HOURS: i64 = 6;

/// 订阅元数据检查任务。
#[derive(Clone)]
pub struct SubscribeCheckJob {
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

impl SubscribeCheckJob {
    /// 组合；须在异步运行时内调用。
    pub fn new(state: AppState, auth: Arc<AuthService>) -> Self {
        Self {
            state,
            auth,
            handle: tokio::runtime::Handle::current(),
            stopping: Arc::default(),
        }
    }

    /// 系统正在停止：在途的检查处理完当前订阅后结束。
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    /// 检查一轮（Python 是普通函数）：在阻塞线程上执行到底，不受异步任务的超时预算约束。
    fn run(&self, ctx: JobContext) -> Result<(), JobFailure> {
        let mtype = ctx
            .kwargs
            .get("mtype")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let host = Host {
            ctx,
            stopping: Arc::clone(&self.stopping),
        };
        self.handle.block_on(async {
            let chain = self
                .state
                .subscribe_chain_with_library(&self.auth)
                .await
                .map_err(|error| JobFailure::error(format!("{error:?}")))?;
            chain
                .check(&host, true, mtype.as_deref())
                .await
                .map_err(JobFailure::error)
        })
    }

    /// 登记任务目录。
    pub fn register(&self, scheduler: &Scheduler) {
        let job = self.clone();
        let func = JobFn::blocking(move |ctx| job.run(ctx));
        let spec = JobSpec::new("subscribe_tmdb", "订阅元数据更新", func, "subscription");
        let entry = CatalogEntry::scheduled(
            spec,
            JobSchedule::Interval {
                every: jiff::SignedDuration::from_hours(INTERVAL_HOURS),
                run_now: false,
            },
        );
        scheduler.add_catalog(Arc::new(move |_config| vec![entry.clone()]));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Mutex, RwLock};

    use mp_api::Health;
    use mp_api::subscriptions::SubscriptionRuntime;
    use mp_meta::{MetaInfo, ParseOptions};
    use mp_recognize::MediaInfo;
    use mp_runtime::clock::SystemClock;
    use mp_runtime::progress::ProgressStore;
    use mp_runtime::scheduler::SchedulerConfig;
    use mp_subscribe::chain::{MediaRequest, SubscriptionMedia};
    use mp_subscribe::lookup::BoxFuture;
    use serde_json::json;

    use super::*;
    use crate::test_db::TestDb;

    /// 识别不到任何媒体，只记录被识别的媒体 ID。
    #[derive(Default)]
    pub(crate) struct Unknown(Mutex<Vec<String>>);

    impl SubscriptionMedia for Unknown {
        fn parse_options(&self) -> Arc<ParseOptions> {
            Arc::default()
        }

        fn recognize<'a>(
            &'a self,
            _meta: Option<&'a mut MetaInfo>,
            request: MediaRequest<'a>,
        ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
            let id = request.media_id.unwrap_or_default().to_owned();
            self.0.lock().unwrap().push(id);
            Box::pin(async { Ok(None) })
        }

        fn recognize_by_meta<'a>(
            &'a self,
            _meta: &'a mut MetaInfo,
            _media_source: Option<&'a str>,
            _episode_group: Option<&'a str>,
        ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
            Box::pin(async { Ok(None) })
        }

        fn obtain_images<'a>(&'a self, _media: &'a mut MediaInfo) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
    }

    /// 任务每 6 小时一次且启动时不立即执行；手动启动可限定媒体类型，停止后不再处理订阅。
    #[tokio::test(flavor = "multi_thread")]
    async fn job_checks_subscriptions_of_the_requested_type() {
        let db = TestDb::create("subscribe_check_job").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        for (name, kind, id) in [("剧甲", "电视剧", "100"), ("电影甲", "电影", "200")] {
            sqlx::query(
                "INSERT INTO subscribe (name, year, type, media_source, media_id, state) \
                 VALUES ($1, '2024', $2, 'themoviedb', $3, 'R')",
            )
            .bind(name)
            .bind(kind)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        }
        // 指向不存在的目录，不读取本机配置。
        let env = mp_config::Environment::new([(
            "CONFIG_DIR".to_owned(),
            "/nonexistent/moviepilot-test".to_owned(),
        )]);
        let values = mp_config::SettingValues::defaults(&env);
        let settings = mp_config::Settings::from_values(env, values);
        let config = SchedulerConfig::from_settings(&settings);
        let auth = Arc::new(AuthService::new(pool, Arc::new(RwLock::new(settings))));
        let state = AppState::new(Arc::new(Health::default()), "/api/v1");
        state.set_auth(Arc::clone(&auth));
        let media = Arc::new(Unknown::default());
        state.set_subscriptions(SubscriptionRuntime {
            media: Some(media.clone()),
            ..SubscriptionRuntime::default()
        });
        let scheduler = Scheduler::new(config, Arc::new(SystemClock), ProgressStore::new());
        let job = SubscribeCheckJob::new(state, auth);
        job.register(&scheduler);
        scheduler.init().await.unwrap();

        let listed = scheduler.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name.as_deref(), Some("订阅元数据更新"));
        let next = listed[0].next_run.clone().unwrap();
        assert!(next.contains("5小时") || next.contains("6小时"), "{next}");
        assert!(media.0.lock().unwrap().is_empty());

        let only = |mtype: &str| Some(Map::from_iter([("mtype".to_owned(), json!(mtype))]));
        for (kwargs, expected) in [
            (None, vec!["100", "200"]),
            (only("电影"), vec!["200"]),
            (only("音乐"), vec![]),
        ] {
            assert!(scheduler.start("subscribe_tmdb", kwargs).await);
            let progress = scheduler.get_progress("subscribe_tmdb").unwrap();
            assert_eq!(progress.status.as_deref(), Some("success"));
            let mut seen = std::mem::take(&mut *media.0.lock().unwrap());
            seen.sort();
            seen.dedup();
            assert_eq!(seen, expected);
        }

        job.stop();
        assert!(scheduler.start("subscribe_tmdb", None).await);
        assert!(media.0.lock().unwrap().is_empty());
        scheduler.stop().await;
    }
}
