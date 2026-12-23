//! 数据库备份、数据表清理与缓存清理的定时任务（工单 #94；Python 定时服务的 `database_backup`、`data_cleanup`、
//! `clear_cache`）。
//!
//! 任务随配置热重载重建（见 [`crate::cookiecloud`] 的 `CONFIG_WATCH`）；备份目录与保留策略每次执行时读取。

use std::path::PathBuf;
use std::sync::Arc;

use jiff::Timestamp;
use mp_api::AppState;
use mp_api::maintenance::{DatabaseMaintenance, clear_cache};
use mp_auth::service::AuthService;
use mp_runtime::scheduler::cron::CronTrigger;
use mp_runtime::scheduler::timer::build_schedule_trigger;
use mp_runtime::scheduler::trigger::Trigger;
use mp_runtime::scheduler::{
    CatalogEntry, JobContext, JobFailure, JobFn, JobRecoveryPolicy, JobSchedule, JobSpec,
    Scheduler, SchedulerConfig,
};
use tracing::{error, info, warn};

/// 数据表清理的执行时刻：每天 3:30。
const CLEANUP_AT: [(&str, &str); 2] = [("hour", "3"), ("minute", "30")];

/// 临时目录里不按天清理的：微信 `ClawBot` 的登录状态等文件缓存，以及下载好待安装的站点资源包。
const KEPT_TEMP: [&str; 2] = ["DEFAULT", "site-resource-update"];

/// 清理临时目录里超过 `TEMP_FILE_DAYS` 天的文件与空目录（Python `clear_temp`，那边在停机时做）。
///
/// 与 Python 不同，[`KEPT_TEMP`] 保留：登录状态只在收发消息时更新，按天删掉就得重新扫码。
pub async fn clear_temp(dir: PathBuf, days: i64) {
    let cleared = tokio::task::spawn_blocking(move || {
        mp_image::cache::remove_expired_files(&dir, days, &KEPT_TEMP)
    })
    .await
    .unwrap_or_else(|error| Err(error.into()));
    match cleared {
        Ok(0) => {}
        Ok(removed) => info!("已清理 {removed} 个过期的临时文件"),
        Err(error) => warn!("临时文件清理失败：{error}"),
    }
}

/// 数据库维护任务。
#[derive(Clone)]
pub struct MaintenanceJobs {
    state: AppState,
    auth: Arc<AuthService>,
    database: Arc<DatabaseMaintenance>,
    handle: tokio::runtime::Handle,
}

impl MaintenanceJobs {
    /// 组合；须在异步运行时内调用。备份的连接参数在这时确定，与已建好的连接池一致。
    pub fn new(state: AppState, auth: Arc<AuthService>) -> Self {
        Self {
            database: state.database(&auth),
            state,
            auth,
            handle: tokio::runtime::Handle::current(),
        }
    }

    /// 备份一次（Python 是普通函数）：在阻塞线程上执行到底，不受异步任务的超时预算约束，时限由子进程自己控制。
    fn run_backup(&self) -> Result<(), JobFailure> {
        self.handle
            .block_on(self.database.backup.create())
            .map(|_| ())
            .map_err(JobFailure::error)
    }

    /// 清理一次。
    fn run_cleanup(&self, ctx: &JobContext) -> Result<(), JobFailure> {
        let progress = |value: f64, text: &str| ctx.progress(Some(value), Some(text), None);
        self.handle
            .block_on(self.database.cleanup(&self.auth, Some(&progress)))
            .map(|_| ())
            .map_err(JobFailure::error)
    }

    /// 按当前配置生成任务：备份只在启用且填了周期时登记，清理启用时才有计划（未启用时手动启动也不删
    /// 数据），缓存清理只能手动执行。
    fn entries(&self, config: &SchedulerConfig) -> Vec<CatalogEntry> {
        let settings = self.auth.settings().clone();
        let (state, auth) = (self.state.clone(), Arc::clone(&self.auth));
        let clear = JobFn::asynchronous(move |_ctx| {
            let (state, auth) = (state.clone(), Arc::clone(&auth));
            async move { clear_cache(&state, &auth).await.map_err(JobFailure::error) }
        });
        let job = self.clone();
        let cleanup = JobSpec::new(
            "data_cleanup",
            "数据表清理",
            JobFn::blocking(move |ctx| job.run_cleanup(&ctx)),
            "database",
        );
        let at = CronTrigger::from_fields(&CLEANUP_AT, config.timezone.clone());
        let mut entries = vec![
            CatalogEntry::unscheduled(
                JobSpec::new("clear_cache", "缓存清理", clear, "runtime")
                    .manual()
                    .with_recovery(JobRecoveryPolicy::ManualOnly),
            ),
            match at {
                Ok(at) if settings.data_cleanup_enable => {
                    CatalogEntry::scheduled(cleanup, JobSchedule::Cron(at))
                }
                _ => CatalogEntry::unscheduled(cleanup),
            },
        ];
        let cron = settings.db_backup_cron.trim();
        if settings.db_backup_enable && !cron.is_empty() {
            // 保存设置时已校验；手工改坏 `app.env` 时只缺这一个任务，不影响其他定时服务。
            match build_schedule_trigger("cron", cron, &config.timezone, Timestamp::now()) {
                Ok(Trigger::Cron(trigger)) => {
                    let job = self.clone();
                    entries.push(CatalogEntry::scheduled(
                        JobSpec::new(
                            "database_backup",
                            "数据库备份",
                            JobFn::blocking(move |_ctx| job.run_backup()),
                            "database",
                        )
                        .with_recovery(JobRecoveryPolicy::DurableQueue),
                        JobSchedule::Cron(trigger),
                    ));
                }
                Ok(_) => error!("数据库备份周期格式不正确，未登记定时备份：{cron}"),
                Err(reason) => {
                    error!("数据库备份周期格式不正确，未登记定时备份：{cron}（{reason}）");
                }
            }
        }
        entries
    }

    /// 登记任务目录，按当前配置重建。
    pub fn register(&self, scheduler: &Scheduler) {
        let jobs = self.clone();
        scheduler.add_catalog(Arc::new(move |config| jobs.entries(config)));
    }
}

#[cfg(test)]
mod tests;
