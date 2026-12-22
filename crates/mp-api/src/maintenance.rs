//! 数据库备份、数据清理与缓存清理的组合（工单 #94）。
//!
//! - [`DatabaseMaintenance`]：备份与清理服务，由 [`AppState::database`] 提供；接口见 [`crate::routes::database`]，
//!   定时任务在 `moviepilot`。自检（#93）用其中的 `backup`：`check_all` 逐个校验、`latest_valid` 取最近一次可用的备份、
//!   `last_attempt` 取本进程最近一次备份的时间与结果。
//! - [`clear_cache`]：手动清理缓存，定时服务的 `clear_cache` 与聊天命令 `/clear_cache`（#88）都直接调用它。

use std::sync::Arc;

use mp_auth::service::AuthService;
use mp_maintenance::StopSignal;
use mp_maintenance::backup::{DatabaseBackupService, SystemTools};
use mp_maintenance::cleanup::{CleanupError, CleanupPolicy, DataCleanupService, Progress};
use mp_media::FanartClient;
use serde_json::Value;

use crate::AppState;

/// 数据库备份与数据清理服务。
pub struct DatabaseMaintenance {
    /// 备份。
    pub backup: Arc<DatabaseBackupService>,
    cleanup: DataCleanupService,
    stop: StopSignal,
}

impl std::fmt::Debug for DatabaseMaintenance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabaseMaintenance")
            .finish_non_exhaustive()
    }
}

impl DatabaseMaintenance {
    /// 按认证服务的连接池与当前配置创建。
    #[must_use]
    pub fn new(service: &AuthService) -> Self {
        let stop = StopSignal::default();
        Self {
            backup: Arc::new(DatabaseBackupService::from_settings(
                service.settings_handle(),
                service.pool().clone(),
                crate::catalog::app_version(),
                stop.clone(),
            )),
            cleanup: DataCleanupService::new(service.pool().clone(), stop.clone()),
            stop,
        }
    }

    /// 按当前配置清理一次历史数据（Python `DatabaseGovernance.cleanup`），返回报告。
    ///
    /// # Errors
    ///
    /// 见 [`CleanupError`]。
    pub async fn cleanup(
        &self,
        service: &AuthService,
        progress: Option<Progress<'_>>,
    ) -> Result<Value, CleanupError> {
        let policy = CleanupPolicy::from_settings(&service.settings());
        self.cleanup
            .execute(&policy, jiff::Timestamp::now(), None, progress)
            .await
    }

    /// 外部命令的执行器，停止后结束在途的命令。
    #[must_use]
    pub fn tools(&self) -> SystemTools {
        SystemTools::new(self.stop.clone())
    }

    /// 系统正在停止：结束在途的 `pg_dump`、`pg_restore`，清理在当前批次后结束，之后不再开始新的备份与清理。
    pub fn stop(&self) {
        self.stop.stop();
    }

    /// 等在途的备份与清理结束，先调用 [`Self::stop`]。
    pub async fn idle(&self) {
        self.backup.idle().await;
        self.cleanup.idle().await;
    }
}

/// 清理缓存（Python 各模块的 `clear_cache`）：TMDB 接口与识别缓存、豆瓣与 Fanart 接口缓存；另外清理一次过期的
/// 图片缓存文件（Python 只在启动时清理）。
///
/// 只清空可以重新获取的缓存，不删数据；聊天命令的「缓存清理完成！」由调用方（#88）发送。
///
/// # Errors
///
/// 后台线程异常结束。
pub async fn clear_cache(state: &AppState, service: &Arc<AuthService>) -> Result<(), String> {
    let recognizer = state.recognizer(service);
    let images = state.images(service);
    let settings = service.settings().clone();
    tokio::task::spawn_blocking(move || {
        recognizer.clear_cache();
        tracing::info!("开始清除Fanart缓存 ...");
        FanartClient::from_settings(&settings).clear_cache();
        tracing::info!("Fanart缓存清除完成");
        images.remove_expired(settings.global_image_cache_days);
    })
    .await
    .map_err(|error| format!("缓存清理中断：{error}"))
}
