//! 媒体服务器的装配（工单 #76；Python 定时服务的 `mediaserver_sync` 与媒体服务器模块的配置重载）。
//!
//! 同步任务始终登记，可以手动启动（可带 `server` 只同步一台）；每台已启用且间隔为正的服务器另有独立的周期任务，
//! 首次在登记 10 分钟后执行。系统配置 `MediaServers` 变更时先重建服务器实例，再重建定时任务；默认间隔
//! `MEDIASERVER_SYNC_INTERVAL` 变更时只重建定时任务（见 [`crate::cookiecloud`]）。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mp_auth::service::AuthService;
use mp_library::{
    LibrarySync, MediaServerChain, MediaServerItemStore, MediaServerRuntime, SyncHost,
    sync_schedules,
};
use mp_runtime::event::{EventBus, EventHandler, EventType, HandlerError};
use mp_runtime::scheduler::{
    CatalogEntry, JobContext, JobFailure, JobFn, JobSchedule, JobSpec, Scheduler, SchedulerConfig,
};
use serde_json::{Map, Value};
use tracing::{info, warn};

use crate::cookiecloud::MAX_INTERVAL_MINUTES;

/// 系统配置键。
const CONFIG_KEY: &str = "MediaServers";
/// 首次执行前的延迟（Python `next_run_time=now + 10 分钟`）。
const FIRST_RUN_MINUTES: i64 = 10;
/// 配置变更处理器标识（Python 按 `模块.类.方法` 登记）。
const HANDLER_ID: &str = "app.modules.emby.EmbyModule.handle_config_changed";

/// 媒体服务器同步任务与配置重载。
#[derive(Clone)]
pub struct MediaServerJob {
    runtime: MediaServerRuntime,
    auth: Arc<AuthService>,
    handle: tokio::runtime::Handle,
    stopping: Arc<AtomicBool>,
    /// 重载逐个执行，后保存的配置不会被先读到的旧值盖掉
    reloading: Arc<tokio::sync::Mutex<()>>,
}

/// 一次执行的宿主：任务进度与停止标志。
struct Host {
    ctx: JobContext,
    stopping: Arc<AtomicBool>,
}

impl SyncHost for Host {
    fn stopped(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>) {
        self.ctx.progress(Some(value), Some(text), data.as_ref());
    }
}

impl MediaServerJob {
    /// 组合；须在异步运行时内调用。
    pub fn new(runtime: MediaServerRuntime, auth: Arc<AuthService>) -> Self {
        Self {
            runtime,
            auth,
            handle: tokio::runtime::Handle::current(),
            stopping: Arc::default(),
            reloading: Arc::default(),
        }
    }

    /// 系统正在停止：在途的同步在下一个条目前结束，不清理陈旧条目。
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    /// 执行一轮同步（Python 是普通函数）：在阻塞线程上执行到底，不受异步任务的超时预算约束。
    fn run(&self, ctx: JobContext) -> Result<(), JobFailure> {
        let server = ctx
            .kwargs
            .get("server")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let secret = self.auth.settings().resource_secret_key.clone();
        let sync = LibrarySync::new(
            self.runtime.clone(),
            MediaServerChain::new(self.runtime.clone(), secret),
            MediaServerItemStore::new(self.auth.pool().clone()),
        );
        let host = Host {
            ctx,
            stopping: Arc::clone(&self.stopping),
        };
        self.handle
            .block_on(sync.sync(&host, server.as_deref()))
            .map_err(JobFailure::error)
    }

    fn entries(&self) -> Vec<CatalogEntry> {
        let job = self.clone();
        let func = JobFn::blocking(move |ctx| job.run(ctx));
        let mut entries = vec![CatalogEntry::unscheduled(JobSpec::new(
            "mediaserver_sync",
            "同步媒体服务器",
            func.clone(),
            "mediaserver",
        ))];
        let default_hours = self.auth.settings().mediaserver_sync_interval;
        for plan in sync_schedules(&self.runtime.configs(true), default_hours) {
            let mut kwargs = Map::new();
            kwargs.insert("server".into(), Value::String(plan.server));
            let minutes = plan.hours.saturating_mul(60).min(MAX_INTERVAL_MINUTES);
            entries.push(CatalogEntry::scheduled(
                JobSpec::new(plan.job_id, plan.name, func.clone(), "mediaserver")
                    .with_kwargs(kwargs),
                JobSchedule::IntervalAfter {
                    every: jiff::SignedDuration::from_mins(minutes),
                    first_after: jiff::SignedDuration::from_mins(FIRST_RUN_MINUTES),
                },
            ));
        }
        entries
    }

    /// 按已保存的配置重建服务器实例。
    async fn reload_servers(&self) -> Result<(), String> {
        let _reloading = self.reloading.lock().await;
        let configs = mp_api::store::system_config(self.auth.pool(), CONFIG_KEY)
            .await
            .map_err(|error| error.to_string())?;
        self.runtime.reload(configs).await;
        Ok(())
    }

    /// 重新保存了相同的配置：有服务器初始化失败时重试，正常运行的不动（Python `reconcile_unhealthy_keys`）。
    pub async fn recover(&self) -> Result<(), String> {
        if self.runtime.module().get_init_errors().is_empty() {
            return Ok(());
        }
        info!("媒体服务器有实例初始化失败，重试...");
        self.reload_servers().await
    }

    /// 重建服务器实例与定时任务。
    async fn reload(&self, scheduler: &Scheduler) -> Result<(), String> {
        self.reload_servers().await?;
        let config = SchedulerConfig::from_settings(&self.auth.settings());
        if let Err(error) = scheduler.reload(config).await {
            warn!("重载定时服务失败：{error}");
        }
        Ok(())
    }

    /// 登记任务目录与配置热重载。
    pub fn register(&self, scheduler: &Scheduler, bus: &EventBus) {
        let job = self.clone();
        scheduler.add_catalog(Arc::new(move |_config| job.entries()));
        let (job, scheduler) = (self.clone(), scheduler.clone());
        let handler = EventHandler::asynchronous(HANDLER_ID, move |event| {
            let changed = crate::transfer_runtime::changed_keys(event)
                .iter()
                .any(|key| key == CONFIG_KEY);
            let (job, scheduler) = (job.clone(), scheduler.clone());
            Box::pin(async move {
                if !changed {
                    return Ok(());
                }
                info!("配置 {CONFIG_KEY} 变更，重载 媒体服务器与定时服务...");
                job.reload(&scheduler).await.map_err(HandlerError)
            })
        })
        .with_class("app.modules.emby.EmbyModule");
        bus.add_listener(EventType::ConfigChanged, handler, None);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::RwLock;
    use std::time::Duration;

    use mp_mediaserver::emby::ClientDeps;
    use mp_runtime::clock::SystemClock;
    use mp_runtime::progress::ProgressStore;
    use serde_json::json;

    use super::*;
    use crate::test_db::TestDb;

    /// 不可达的服务器（端口 1）：登记任务不要求服务器在线。
    fn server(name: &str, interval: Option<i64>) -> Value {
        json!({"name": name, "type": "emby", "enabled": true, "sync_interval": interval,
               "config": {"host": "http://127.0.0.1:1", "apikey": "emby-test-api-key-0000"}})
    }

    async fn save(auth: &AuthService, configs: Value) {
        sqlx::query("DELETE FROM systemconfig WHERE key = $1")
            .bind(CONFIG_KEY)
            .execute(auth.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, $2::text::json)")
            .bind(CONFIG_KEY)
            .bind(configs.to_string())
            .execute(auth.pool())
            .await
            .unwrap();
    }

    fn names(scheduler: &Scheduler) -> Vec<String> {
        let mut names: Vec<String> = scheduler
            .list()
            .into_iter()
            .filter_map(|j| j.name)
            .collect();
        names.sort();
        names
    }

    /// 手动任务始终登记；每台服务器有自己的周期任务，配置变更后连同服务器实例一起重建。
    #[tokio::test(flavor = "multi_thread")]
    async fn jobs_follow_media_server_configuration() {
        let db = TestDb::create("mediaserver_job").await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        // 指向不存在的目录，不读取本机配置。
        let env = mp_config::Environment::new([(
            "CONFIG_DIR".to_owned(),
            "/nonexistent/moviepilot-test".to_owned(),
        )]);
        let values = mp_config::SettingValues::defaults(&env);
        let settings = mp_config::Settings::from_values(env, values);
        let config = SchedulerConfig::from_settings(&settings);
        let auth = Arc::new(AuthService::new(pool, Arc::new(RwLock::new(settings))));
        let runtime =
            MediaServerRuntime::assemble(Value::Null, Arc::new(|| None), ClientDeps::default())
                .await;
        let bus = EventBus::new();
        bus.start();
        let scheduler = Scheduler::new(config, Arc::new(SystemClock), ProgressStore::new());
        let job = MediaServerJob::new(runtime.clone(), Arc::clone(&auth));
        job.register(&scheduler, &bus);
        scheduler.init().await.unwrap();
        // 没有计划的任务不出现在列表里，但可以手动启动。
        assert!(names(&scheduler).is_empty());
        assert!(scheduler.start("mediaserver_sync", None).await);
        let progress = scheduler.get_progress("mediaserver_sync").unwrap();
        assert_eq!(progress.status.as_deref(), Some("success"));

        save(
            &auth,
            json!([
                server("家里", None),
                server("书房", Some(12)),
                server("不同步", Some(0))
            ]),
        )
        .await;
        bus.post(
            EventType::ConfigChanged,
            Some(json!({"key": "Downloaders"})),
            None,
        );
        bus.post(
            EventType::ConfigChanged,
            Some(json!({"key": CONFIG_KEY})),
            None,
        );
        for _ in 0..1000 {
            if names(&scheduler).len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            names(&scheduler),
            ["同步媒体服务器 - 书房", "同步媒体服务器 - 家里"]
        );
        for info in scheduler.list() {
            let next = info.next_run.unwrap();
            assert!(next.contains("9分") || next.contains("10分"), "{next}");
        }
        assert_eq!(runtime.server_names(), ["家里", "书房", "不同步"]);
        assert_eq!(runtime.module().get_instances().len(), 3);

        // 周期任务带服务器名称；离线的服务器没有媒体库，本轮跳过。
        let id = scheduler
            .list()
            .into_iter()
            .find(|j| j.name.as_deref() == Some("同步媒体服务器 - 书房"))
            .and_then(|j| j.id)
            .unwrap();
        assert!(scheduler.start(&id, None).await);
        let progress = scheduler.get_progress(&id).unwrap();
        assert_eq!(progress.status.as_deref(), Some("success"));
        let data = progress.data.unwrap_or_default();
        assert_eq!(data.get("total"), Some(&json!(1)), "{data:?}");
        job.stop();
        scheduler.stop().await;
        bus.stop().await;
    }
}
