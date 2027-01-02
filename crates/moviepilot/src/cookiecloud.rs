//! `CookieCloud` 同步任务的装配（工单 #66；Python 定时服务的 `cookiecloud` 与 `SiteChain.sync_cookies`）。
//!
//! 任务始终登记，可以手动启动；凭据与来源完整且间隔有效时才有计划，启动 5 分钟后执行第一次。相关配置变更时重建
//! 定时任务，避免没有配置时定时报错。
//!
//! 同步结果放入网页实时消息；同步后经 [`crate::site_rss`] 补全站点 RSS 地址。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};

use mp_api::AppState;
use mp_auth::service::AuthService;
use mp_cookiecloud::{CookieCloudSettings, CookieCloudSync, MessageLevel, SyncHost};
use mp_message::system::{Level, SystemMessage};
use mp_resource::transport::BoxFuture;
use mp_runtime::event::{EventBus, EventHandler, EventType};
use mp_runtime::scheduler::{
    CatalogEntry, JobContext, JobFailure, JobFn, JobSchedule, JobSpec, Scheduler, SchedulerConfig,
};
use serde_json::{Map, Value, json};
use tracing::{info, warn};

/// 首次执行前的延迟（Python `next_run_time=now + 5 分钟`）。
const FIRST_RUN_MINUTES: i64 = 5;
/// 间隔上限（十年），避免极大的配置值溢出时间运算。
pub const MAX_INTERVAL_MINUTES: i64 = 10 * 366 * 24 * 60;
/// 触发定时任务重建的配置键（Python `Scheduler.CONFIG_WATCH` 中本版已用到的部分；`MediaServers` 要先重建
/// 服务器实例，见 [`crate::mediaserver`]）。
const CONFIG_WATCH: [&str; 27] = [
    "DEV",
    "TZ",
    "COOKIECLOUD_INTERVAL",
    "COOKIECLOUD_HOST",
    "COOKIECLOUD_KEY",
    "COOKIECLOUD_PASSWORD",
    "COOKIECLOUD_ENABLE_LOCAL",
    "SITEDATA_REFRESH_INTERVAL",
    "MEDIASERVER_SYNC_INTERVAL",
    "AUTO_UPDATE_RESOURCE",
    "SUBSCRIBE_SEARCH",
    "SUBSCRIBE_SEARCH_INTERVAL",
    "SUBSCRIBE_MODE",
    "SUBSCRIBE_RSS_INTERVAL",
    "DATA_CLEANUP_ENABLE",
    "DATA_CLEANUP_MESSAGE_DAYS",
    "DATA_CLEANUP_DOWNLOAD_HISTORY_DAYS",
    "DATA_CLEANUP_SITE_USERDATA_DAYS",
    "DATA_CLEANUP_TRANSFER_HISTORY_DAYS",
    "DATA_CLEANUP_DOWNLOAD_FAILURE_DAYS",
    "DATA_CLEANUP_SUBSCRIBE_HISTORY_DAYS",
    "DATA_CLEANUP_SUBSCRIBE_ACTIVITY_EMPTY_DAYS",
    "DATA_CLEANUP_SUBSCRIBE_ACTIVITY_DAYS",
    "DATA_CLEANUP_OUTBOX_COMPLETED_DAYS",
    "DATA_CLEANUP_OUTBOX_DEAD_DAYS",
    "DB_BACKUP_ENABLE",
    "DB_BACKUP_CRON",
    // Python 每次执行或重载时实时读取，不在 `CONFIG_WATCH` 里；这里的调度器持有快照，变更时一并重建。
    "SCHEDULER_JOB_TIMEOUT",
    "BIG_MEMORY_MODE",
];
/// 事件处理器标识（Python 按 `模块.类.方法` 登记）。
const HANDLER_ID: &str = "app.scheduler.facade.Scheduler.handle_config_changed";

/// `CookieCloud` 同步任务。
#[derive(Clone)]
pub struct CookieCloudJob {
    state: AppState,
    auth: Arc<AuthService>,
    bus: EventBus,
    handle: tokio::runtime::Handle,
    stopping: Arc<AtomicBool>,
}

/// 一次执行的宿主：任务进度、事件总线与停止标志。
struct Host {
    state: AppState,
    auth: Arc<AuthService>,
    ctx: JobContext,
    bus: EventBus,
    stopping: Arc<AtomicBool>,
}

impl SyncHost for Host {
    fn stopped(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>) {
        self.ctx.progress(Some(value), Some(text), data.as_ref());
    }

    fn site_updated(&self, domain: &str) {
        self.bus.post(
            EventType::SiteUpdated,
            Some(json!({"domain": domain})),
            None,
        );
    }

    fn message(&self, title: &str, text: &str, level: MessageLevel) {
        let level = match level {
            MessageLevel::Success => {
                info!("【{title}】{text}");
                Level::Success
            }
            MessageLevel::Error => {
                warn!("【{title}】{text}");
                Level::Error
            }
        };
        if let Some(messenger) = self.state.messenger() {
            let message = SystemMessage::system(title, text, level);
            messenger.service().system().put(message);
        }
    }

    fn ensure_site_rss<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(crate::site_rss::ensure(&self.state, &self.auth, domain))
    }
}

/// 定时计划；来源或凭据不完整、间隔不是正整数时没有计划。
fn schedule(settings: &CookieCloudSettings, interval: Option<i64>) -> Option<JobSchedule> {
    let minutes = interval.filter(|m| *m > 0 && settings.configured())?;
    Some(JobSchedule::IntervalAfter {
        every: jiff::SignedDuration::from_mins(minutes.min(MAX_INTERVAL_MINUTES)),
        first_after: jiff::SignedDuration::from_mins(FIRST_RUN_MINUTES),
    })
}

impl CookieCloudJob {
    /// 组合；须在异步运行时内调用。
    pub fn new(state: AppState, auth: Arc<AuthService>, bus: EventBus) -> Self {
        Self {
            state,
            auth,
            bus,
            handle: tokio::runtime::Handle::current(),
            stopping: Arc::default(),
        }
    }

    /// 系统正在停止：在途的同步处理完当前域名后结束。
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    /// 同步任务（Python 是普通函数）：在阻塞线程上执行到底，不受异步任务的超时预算约束。
    fn run(&self, ctx: JobContext) -> Result<(), JobFailure> {
        let manual = ctx.kwargs.get("manual") == Some(&Value::Bool(true));
        let settings = Arc::clone(self.auth.settings_handle());
        let sync = CookieCloudSync::new(
            self.state.site_access(&self.auth),
            Arc::new(move || {
                CookieCloudSettings::from_settings(
                    &settings.read().unwrap_or_else(PoisonError::into_inner),
                )
            }),
        );
        let host = Host {
            state: self.state.clone(),
            auth: Arc::clone(&self.auth),
            ctx,
            bus: self.bus.clone(),
            stopping: Arc::clone(&self.stopping),
        };
        match self.handle.block_on(sync.sync(manual, &host)) {
            Ok((true, _)) => Ok(()),
            Ok((false, message)) => Err(JobFailure::Returned(Some(message))),
            Err(error) => Err(JobFailure::error(error)),
        }
    }

    /// 按当前配置生成任务目录条目。
    fn entry(&self) -> CatalogEntry {
        let job = self.clone();
        let func = JobFn::blocking(move |ctx| job.run(ctx));
        let settings = self.auth.settings();
        CatalogEntry {
            schedule: schedule(
                &CookieCloudSettings::from_settings(&settings),
                settings.cookiecloud_interval,
            ),
            ..CatalogEntry::unscheduled(JobSpec::new(
                "cookiecloud",
                "同步CookieCloud站点",
                func,
                "site",
            ))
        }
    }

    /// 登记任务目录与配置热重载。
    pub fn register(&self, scheduler: &Scheduler) {
        let job = self.clone();
        scheduler.add_catalog(Arc::new(move |_config| vec![job.entry()]));
        let scheduler = scheduler.clone();
        let auth = Arc::clone(&self.auth);
        let handler = EventHandler::asynchronous(HANDLER_ID, move |event| {
            let keys: Vec<String> = crate::transfer_runtime::changed_keys(event)
                .into_iter()
                .filter(|key| CONFIG_WATCH.contains(&key.as_str()))
                .collect();
            let scheduler = scheduler.clone();
            let auth = Arc::clone(&auth);
            Box::pin(async move {
                if keys.is_empty() {
                    return Ok(());
                }
                info!("配置 {} 变更，重载 定时服务...", keys.join(", "));
                let config = SchedulerConfig::from_settings(&auth.settings());
                if let Err(error) = scheduler.reload(config).await {
                    warn!("重载定时服务失败：{error}");
                }
                Ok(())
            })
        })
        .with_class("app.scheduler.facade.Scheduler");
        self.bus
            .add_listener(EventType::ConfigChanged, handler, None);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::RwLock;
    use std::time::Duration;

    use mp_runtime::clock::SystemClock;
    use mp_runtime::progress::ProgressStore;

    use super::*;

    #[test]
    fn schedule_requires_source_credentials_and_interval() {
        let full = CookieCloudSettings {
            host: "https://cc.example.org".into(),
            key: Some("user1".into()),
            password: Some("pass".into()),
            ..CookieCloudSettings::default()
        };
        let Some(JobSchedule::IntervalAfter { every, first_after }) = schedule(&full, Some(60))
        else {
            panic!("应有计划");
        };
        assert_eq!((every.as_mins(), first_after.as_mins()), (60, 5));
        for interval in [None, Some(0), Some(-5)] {
            assert!(schedule(&full, interval).is_none());
        }
        assert!(schedule(&full, Some(i64::MAX)).is_some());
        let blank = CookieCloudSettings {
            password: Some("  ".into()),
            ..full.clone()
        };
        assert!(schedule(&blank, Some(60)).is_none());
        let local = CookieCloudSettings {
            host: String::new(),
            enable_local: true,
            ..full.clone()
        };
        assert!(schedule(&local, Some(60)).is_some());
        let nowhere = CookieCloudSettings {
            host: String::new(),
            ..full
        };
        assert!(schedule(&nowhere, Some(60)).is_none());
    }

    /// 默认配置没有凭据：任务照常登记、手动启动记为失败；配置补齐后经配置变更事件重建出计划。
    #[tokio::test(flavor = "multi_thread")]
    async fn job_is_registered_and_follows_configuration() {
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
        let job = CookieCloudJob::new(state, Arc::clone(&auth), bus.clone());
        job.register(&scheduler);
        scheduler.init().await.unwrap();
        // 没有计划的任务不出现在列表里。
        assert!(scheduler.list().is_empty());

        assert!(scheduler.start("cookiecloud", None).await);
        let progress = scheduler.get_progress("cookiecloud").unwrap();
        assert_eq!(progress.status.as_deref(), Some("failed"));
        assert_eq!(progress.error.as_deref(), Some("CookieCloud参数不正确"));

        {
            let mut settings = auth.settings_handle().write().unwrap();
            let mut values = settings.values().clone();
            values.cookiecloud_key = Some("user1".into());
            values.cookiecloud_password = Some("pass".into());
            *settings = mp_config::Settings::from_values(settings.environment().clone(), values);
        }
        bus.post(
            EventType::ConfigChanged,
            Some(json!({"key": "TMDB_API_KEY"})),
            None,
        );
        bus.post(
            EventType::ConfigChanged,
            Some(json!({"key": ["COOKIECLOUD_KEY", "COOKIECLOUD_PASSWORD"]})),
            None,
        );
        for _ in 0..500 {
            if scheduler
                .list()
                .first()
                .is_some_and(|j| j.next_run.is_some())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let next = scheduler.list()[0].next_run.clone().unwrap();
        assert!(next.contains("4分") || next.contains("5分"), "{next}");
        job.stop();
        scheduler.stop().await;
    }
}
