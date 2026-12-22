//! 站点资源服务的组装（工单 #63）：闭源资源包辅助进程、认证等级、资源包更新与两个定时任务
//! （`user_auth` 每 10 分钟、`system_update_check` 每 6 小时）。
//!
//! 辅助进程的解释器取环境变量 `SITEBRIDGE_PYTHON`（默认 `python3.14`，版本必须与资源包的编译版本一致），资源目录取
//! `SITE_RESOURCE_PATH`（默认与 Python 版相同的 `ROOT_PATH/app/application/site`，切换时可以直接沿用）。解释器
//! 不能运行时不启动服务：站点资源相关接口返回 503，资源包更新接口提示不支持。

use std::path::PathBuf;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};
use std::time::Duration;

use mp_api::AppState;
use mp_config::Settings;
use mp_message::system::{Level, SystemMessage};
use mp_resource::fetch::real_sleeper;
use mp_resource::host::PgHostServices;
use mp_resource::service::{AuthContext, AuthMessage, SiteResourcesSettings};
use mp_resource::transport::{BoxFuture, MpHttpTransport};
use mp_resource::{
    ResourceConfig, ResourceFetcher, ResourcePlatform, SiteResources, UpdateManager,
};
use mp_runtime::scheduler::{CatalogEntry, JobFn, JobSchedule, JobSpec};
use mp_sitebridge::SiteBridgeSettings;
use serde_json::Value;
use sqlx::PgPool;
use tracing::{info, warn};

/// `user_auth` 间隔：10 分钟（Python `minutes=10`）。
const USER_AUTH_INTERVAL_SECONDS: i64 = 600;
/// `system_update_check` 间隔：6 小时（Python `hours=6`）。
const UPDATE_CHECK_INTERVAL_SECONDS: i64 = 6 * 3600;
/// 启动后首次检查资源更新的延迟（Python `next_run_time=now + 1 分钟`）。
const FIRST_UPDATE_CHECK_DELAY: Duration = Duration::from_mins(1);

/// 等待消息服务就绪的上限（单位 0.1 秒）。
const MESSENGER_WAIT_TENTHS: u32 = 300;

/// 站点页地址（Python `MP_DOMAIN("#/site")`；`APP_DOMAIN` 为空时为空）。
fn site_link(app_domain: &str) -> String {
    if app_domain.is_empty() {
        return String::new();
    }
    let mut host = app_domain.to_owned();
    if !host.ends_with('/') {
        host.push('/');
    }
    if !host.starts_with("http://") && !host.starts_with("https://") {
        host.insert_str(0, "http://");
    }
    let base = host.split('#').next().unwrap_or_default();
    format!("{base}#/site")
}

struct Context {
    pool: PgPool,
    settings: Arc<RwLock<Settings>>,
    state: AppState,
}

impl AuthContext for Context {
    fn stored_params(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            mp_api::store::system_config(&self.pool, "UserSiteAuthParams")
                .await
                .unwrap_or(Value::Null)
        })
    }

    fn auth_site(&self) -> String {
        self.settings
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .auth_site
            .clone()
    }

    fn site_link(&self) -> String {
        site_link(
            &self
                .settings
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .app_domain,
        )
    }

    fn publish(&self, message: AuthMessage) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            // 启动认证与消息服务的装配同时进行，先等后者就绪。
            for _ in 0..MESSENGER_WAIT_TENTHS {
                if self.state.messenger().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let Some(messenger) = self.state.messenger() else {
                info!("用户认证消息：{message:?}");
                return;
            };
            match message {
                AuthMessage::System { title, message } => {
                    messenger.service().system().put(SystemMessage {
                        level: None,
                        ..SystemMessage::system(&title, &message, Level::Info)
                    });
                }
                AuthMessage::Warning { title, message } => {
                    let message = SystemMessage::system(&title, &message, Level::Warning);
                    messenger.service().system().put(message);
                }
                AuthMessage::Notify { title, text, link } => {
                    let link = Some(link).filter(|link| !link.is_empty());
                    messenger.post_manual(title, text, link).await;
                }
            }
        })
    }
}

/// 认证等级来源（认证服务创建时注入，站点资源服务稍后就绪）。
pub type ResourcesCell = Arc<OnceLock<SiteResources>>;

/// 拉起站点资源服务；解释器不能运行时返回 `None`。
pub async fn assemble(
    pool: &PgPool,
    settings: &Arc<RwLock<Settings>>,
    state: &AppState,
    cell: &ResourcesCell,
) -> Option<SiteResources> {
    let python =
        PathBuf::from(std::env::var_os("SITEBRIDGE_PYTHON").unwrap_or_else(|| "python3.14".into()));
    let platform = match ResourcePlatform::probe(&python).await {
        Ok(platform) => platform,
        Err(error) => {
            warn!("站点资源辅助进程的解释器不可用（{error}），站点资源功能不可用");
            return None;
        }
    };
    let (site_dir, temp_path) = {
        let settings = settings.read().unwrap_or_else(PoisonError::into_inner);
        let site_dir = std::env::var_os("SITE_RESOURCE_PATH").map_or_else(
            || settings.root_path().join("app/application/site"),
            PathBuf::from,
        );
        (site_dir, settings.temp_path())
    };
    info!(
        "站点资源辅助进程：{}（{} {} {}），资源目录 {}",
        python.display(),
        platform.python_tag,
        platform.system,
        platform.machine,
        site_dir.display()
    );
    let bridge = SiteBridgeSettings::new(python, temp_path.join("sitebridge"), site_dir.clone());
    let host = Arc::new(PgHostServices::new(
        Arc::clone(settings),
        pool.clone(),
        mp_api::catalog::app_version().to_owned(),
    ));
    let context = Arc::new(Context {
        pool: pool.clone(),
        settings: Arc::clone(settings),
        state: state.clone(),
    });
    let resources = SiteResources::start(
        SiteResourcesSettings {
            bridge,
            temp_path: temp_path.clone(),
        },
        host,
        context,
    );
    let config = Arc::clone(settings);
    let manager = UpdateManager::new(
        &temp_path,
        site_dir,
        ResourceFetcher::new(Arc::new(MpHttpTransport), real_sleeper()),
        Arc::new(move || {
            ResourceConfig::from_settings(&config.read().unwrap_or_else(PoisonError::into_inner))
        }),
        resources.versions_source(),
        Arc::new(move || {
            let platform = platform.clone();
            Box::pin(async move { Ok(platform) })
        }),
    );
    resources.set_update_manager(manager);
    let _ = cell.set(resources.clone());
    Some(resources)
}

/// 认证服务的认证等级来源：站点资源服务就绪前为 1。
pub fn auth_level(cell: &ResourcesCell) -> mp_auth::service::AuthLevelProvider {
    let cell = Arc::clone(cell);
    Arc::new(move || cell.get().map_or(1, SiteResources::auth_level))
}

/// 站点资源的定时任务：`user_auth`，以及启动时开启了 `AUTO_UPDATE_RESOURCE` 时的 `system_update_check`。
pub fn jobs(resources: Option<&SiteResources>, auto_update: bool) -> Vec<CatalogEntry> {
    let Some(resources) = resources else {
        return Vec::new();
    };
    let mut jobs = vec![user_auth_entry(resources.clone())];
    if auto_update && let Some(manager) = resources.update_manager() {
        jobs.push(update_check_entry(manager));
    }
    jobs
}

/// 启动后一分钟做第一次资源更新检查（Python `next_run_time`）。
pub fn schedule_first_check(
    resources: Option<&SiteResources>,
    auto_update: bool,
    scheduler: &mp_runtime::scheduler::Scheduler,
) {
    if resources.is_none() || !auto_update {
        return;
    }
    let scheduler = scheduler.clone();
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_UPDATE_CHECK_DELAY).await;
        scheduler.start("system_update_check", None).await;
    });
}

/// 定时任务 `user_auth`：用户认证检查。
fn user_auth_entry(resources: SiteResources) -> CatalogEntry {
    let func = JobFn::asynchronous(move |_ctx| {
        let resources = resources.clone();
        async move {
            resources.run_user_auth_job().await;
            Ok(())
        }
    });
    CatalogEntry::scheduled(
        JobSpec::new("user_auth", "用户认证检查", func, "security"),
        JobSchedule::Interval {
            every: jiff::SignedDuration::from_secs(USER_AUTH_INTERVAL_SECONDS),
            run_now: false,
        },
    )
}

/// 定时任务 `system_update_check`：检查站点资源更新（执行时再读实时开关）。只在启动时开启了
/// `AUTO_UPDATE_RESOURCE` 时登记（同 Python）。
fn update_check_entry(manager: UpdateManager) -> CatalogEntry {
    let func = JobFn::asynchronous(move |_ctx| {
        let manager = manager.clone();
        async move {
            manager.check_scheduled().await;
            Ok(())
        }
    });
    CatalogEntry::scheduled(
        JobSpec::new("system_update_check", "检查站点资源更新", func, "system"),
        JobSchedule::Interval {
            every: jiff::SignedDuration::from_secs(UPDATE_CHECK_INTERVAL_SECONDS),
            run_now: false,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::site_link;

    #[test]
    fn site_link_follows_mp_domain() {
        assert_eq!(site_link(""), "");
        assert_eq!(site_link("mp.example.org"), "http://mp.example.org/#/site");
        assert_eq!(
            site_link("https://mp.example.org/"),
            "https://mp.example.org/#/site"
        );
    }
}
