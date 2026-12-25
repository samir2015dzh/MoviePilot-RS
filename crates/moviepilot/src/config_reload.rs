//! 配置热重载的登记（工单 #85；Python 各模块的 `ConfigReloadMixin` 与 `ModuleManager.handle_config_changed`）。
//!
//! 保存配置后，接口提交写入再广播 `ConfigChanged`，等全部处理器完成才返回。这里登记没有单独模块的几项：
//!
//! - 下载器：`Downloaders` 变更时重建实例；重新保存相同的配置时只重试登录失败的实例；
//! - 识别与媒体来源：识别词、制作组、占位符、内容变体、媒体扩展名、TMDB、豆瓣、图片、代理与共享识别的设置变更时
//!   重建识别链、图片来源与下载提交链，并更新下载器的识别选项；
//! - 通知：`Notifications`、代理与访问域名变更时重建渠道，`NotificationSendTime` 变更时更新发送时段；重新保存相同的
//!   渠道配置时只重试没有建成的渠道；因网络等原因没有连上的渠道另有后台任务定时重试。通知开关与通知模板每次发送时读取；
//! - 日志：级别、大小、份数与格式；
//! - 订阅里的规则组引用：`UserFilterRuleGroups` 变更时清理已不存在的名称。
//!
//! 其余在各自的模块登记：定时服务（[`crate::cookiecloud`]）、媒体服务器（[`crate::mediaserver`]）、目录监控与
//! 整理扩展名（[`crate::transfer_runtime`]）。站点访问、搜索、令牌签发、`CookieCloud`、浏览器、存储与整理的多数
//! 设置每次使用时读取，保存后直接生效。仍需重启的设置见 `mp-api` 的 `config_write` 模块文档。

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use mp_api::AppState;
use mp_api::config_write::MODULE_CONFIG_HANDLER_ID;
use mp_api::media::ChainCatalog;
use mp_api::messaging::{CLIENT_SETTINGS, Messenger, client_deps};
use mp_auth::service::AuthService;
use mp_classify::enrichment::{EnrichmentProvider, EnrichmentRequest, TmdbEnrichmentProvider};
use mp_download::DownloaderRuntime;
use mp_recognize::ChainHandle;
use mp_runtime::clock::Clock;
use mp_runtime::event::{EventBus, EventHandler, EventType, HandlerError};
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::info;

use crate::mediaserver::MediaServerJob;
use crate::transfer_runtime::changed_keys;

/// 下载器配置。
const DOWNLOADERS_KEY: &str = "Downloaders";
/// 媒体服务器配置。
const MEDIASERVERS_KEY: &str = "MediaServers";
/// 规则组定义。
const RULE_GROUPS_KEY: &str = "UserFilterRuleGroups";

/// 通知渠道。
const NOTIFICATIONS_KEY: &str = mp_message::config::NOTIFICATIONS_KEY;
/// 通知发送时段。
const SEND_TIME_KEY: &str = mp_message::config::SEND_TIME_KEY;

/// 识别链、图片来源与下载提交链在装配时读取的配置。
const RECOGNITION_KEYS: &[&str] = &[
    // 识别选项
    "CustomIdentifiers",
    "CustomReleaseGroups",
    "Customization",
    "ContentVariantRules",
    "RMT_MEDIAEXT",
    "RMT_SUBEXT",
    "RMT_AUDIOEXT",
    // 来源与缓存
    "PROXY_HOST",
    "SITE_USER_AGENT",
    "TMDB_API_DOMAIN",
    "TMDB_API_KEY",
    "TMDB_IMAGE_DOMAIN",
    "TMDB_LOCALE",
    "TMDB_SCRAP_ORIGINAL_IMAGE",
    "RECOGNIZE_SOURCE",
    "SEARCH_SOURCE",
    "SCRAP_SOURCE",
    "FANART_ENABLE",
    "FANART_LANG",
    "FANART_API_KEY",
    "META_CACHE_EXPIRE",
    "BIG_MEMORY_MODE",
    "EMPTY_RESULT_CACHE_TTL",
    // 插件与共享识别
    "RECOGNIZE_PLUGIN_FIRST",
    "MEDIA_RECOGNIZE_SHARE",
    "MEDIA_RECOGNIZE_SHARE_API",
    "MP_SERVER_HOST",
    // 下载提交
    "DOWNLOAD_TMPEXT",
    "APP_DOMAIN",
];

/// 日志设置（Python `SystemHelper.CONFIG_WATCH`）。
const LOG_KEYS: &[&str] = &[
    "DEBUG",
    "LOG_LEVEL",
    "LOG_MAX_FILE_SIZE",
    "LOG_BACKUP_COUNT",
    "LOG_FILE_FORMAT",
    "LOG_CONSOLE_FORMAT",
];

/// 按当前识别链的 TMDB 客户端补充分类事实；识别链重建后自动换用新的客户端。
pub struct LiveTmdbEnrichment {
    chain: Arc<OnceLock<ChainHandle>>,
    sources: Vec<String>,
}

impl LiveTmdbEnrichment {
    /// `chain` 在识别链装配完成后填入。
    pub fn new(chain: Arc<OnceLock<ChainHandle>>) -> Self {
        Self {
            chain,
            sources: vec!["themoviedb".to_owned()],
        }
    }

    fn provider(&self) -> Option<TmdbEnrichmentProvider> {
        let chain = self.chain.get()?.current();
        let tmdb = chain.tmdb()?;
        Some(TmdbEnrichmentProvider::new(
            tmdb.api().clone(),
            tmdb.projection().clone(),
        ))
    }
}

impl EnrichmentProvider for LiveTmdbEnrichment {
    fn provider_id(&self) -> &'static str {
        "host:TheMovieDbModule"
    }

    fn provider_name(&self) -> &'static str {
        "TheMovieDb"
    }

    fn media_sources(&self) -> &[String] {
        &self.sources
    }

    fn fetch(
        &self,
        request: EnrichmentRequest,
    ) -> mp_classify::enrichment::BoxFuture<'_, Result<Option<Value>, String>> {
        Box::pin(async move {
            match self.provider() {
                Some(provider) => provider.fetch(request).await,
                None => Ok(None),
            }
        })
    }
}

/// 重试通知渠道的间隔：从 `first` 开始，一直没有恢复时逐次加倍，不超过 `max`。
#[derive(Debug, Clone, Copy)]
pub struct RetryIntervals {
    /// 第一次重试前的等待。
    pub first: Duration,
    /// 最长等待。
    pub max: Duration,
}

impl Default for RetryIntervals {
    fn default() -> Self {
        Self {
            first: Duration::from_secs(30),
            max: Duration::from_mins(5),
        }
    }
}

/// 重载要用到的运行时。
#[derive(Clone)]
pub struct ConfigReload {
    /// 接口状态。
    pub state: AppState,
    /// 认证服务（配置与数据库连接池）。
    pub auth: Arc<AuthService>,
    /// 事件总线。
    pub bus: EventBus,
    /// 时钟。
    pub clock: Arc<dyn Clock>,
    /// 可替换的识别链。
    pub chain: ChainHandle,
    /// 下载器。
    pub downloader: DownloaderRuntime,
    /// 媒体服务器同步任务。
    pub mediaserver: MediaServerJob,
}

impl ConfigReload {
    /// 登记全部处理器。同一处理器内的重载逐个执行，后保存的配置不会被先读到的旧值盖掉。
    ///
    /// 返回通知渠道的重连任务，停机时中止。
    pub fn register(self, intervals: RetryIntervals) -> JoinHandle<()> {
        let bus = self.bus.clone();
        let reload = Arc::new(self);
        let lock = Arc::new(Mutex::new(()));

        let (this, guard) = (Arc::clone(&reload), Arc::clone(&lock));
        let modules = EventHandler::asynchronous(MODULE_CONFIG_HANDLER_ID, move |event| {
            let keys = changed_keys(event);
            let recover = event.event_data["change_type"] == "recover";
            let (this, guard) = (Arc::clone(&this), Arc::clone(&guard));
            Box::pin(async move {
                let _guard = guard.lock().await;
                this.reload_modules(&keys, recover)
                    .await
                    .map_err(HandlerError)
            })
        })
        .with_class("app.runtime.extensions.module.manager.ModuleManager");

        let this = Arc::clone(&reload);
        let logging = EventHandler::blocking(
            "app.runtime.state.SystemHelper.handle_config_changed",
            move |event| {
                if watched(&changed_keys(event), LOG_KEYS) {
                    let settings = this.auth.settings().clone();
                    mp_log::apply_settings(&settings);
                    info!("日志设置已更新");
                }
                Ok(())
            },
        )
        .with_class("app.runtime.state.SystemHelper");

        let recovery = Arc::clone(&reload);
        let this = reload;
        let references = EventHandler::asynchronous(
            "app.chain.subscribe.SubscribeChain.reconcile_rule_group_references",
            move |event| {
                let changed = watched(&changed_keys(event), &[RULE_GROUPS_KEY]);
                let value = event.event_data["value"].clone();
                let this = Arc::clone(&this);
                Box::pin(async move {
                    if !changed {
                        return Ok(());
                    }
                    this.state
                        .reconcile_rule_groups(&value)
                        .await
                        .map_err(|error| HandlerError(error.message))
                })
            },
        )
        .with_class("app.chain.subscribe.SubscribeChain");

        for handler in [modules, logging, references] {
            bus.add_listener(EventType::ConfigChanged, handler, None);
        }
        tokio::spawn(async move { recovery.recover_channels(&lock, intervals).await })
    }

    /// 定时重试没有连上的通知渠道。官方版要等重新保存配置或重启才会再连；这里网络恢复后自行接上。
    ///
    /// 建立连接可能要一分多钟，期间不占用重载的锁，保存配置不必等它。
    async fn recover_channels(&self, lock: &Mutex<()>, intervals: RetryIntervals) {
        let mut wait = intervals.first;
        loop {
            tokio::time::sleep(wait).await;
            let Some(messenger) = self.state.messenger() else {
                continue;
            };
            let messages = messenger.service();
            if !messages.init_failures().iter().any(|f| f.retryable) {
                wait = intervals.first;
                continue;
            }
            if messages.retry_failed_channels().await {
                let _guard = lock.lock().await;
                if let Ok(interaction) = self.state.interaction() {
                    interaction.reload(messages).await;
                }
                wait = intervals.first;
            } else {
                wait = (wait * 2).min(intervals.max);
            }
        }
    }

    /// 模块的重载；`recover` 为重新保存了相同的配置，此时只重试初始化失败的模块。
    async fn reload_modules(&self, keys: &[String], recover: bool) -> Result<(), String> {
        if recover {
            if watched(keys, &[DOWNLOADERS_KEY]) && self.downloader.has_init_errors() {
                self.reload_downloader().await?;
            }
            if watched(keys, &[MEDIASERVERS_KEY]) {
                self.mediaserver.recover().await?;
            }
            if watched(keys, &[NOTIFICATIONS_KEY])
                && let Some(messenger) = self.state.messenger()
                && messenger.service().has_init_errors()
            {
                self.reload_notifications(messenger).await?;
            }
            return Ok(());
        }
        if watched(keys, &[DOWNLOADERS_KEY]) {
            self.reload_downloader().await?;
        }
        if watched(keys, RECOGNITION_KEYS) {
            self.reload_recognition().await?;
        }
        let Some(messenger) = self.state.messenger() else {
            return Ok(());
        };
        if watched(keys, &[NOTIFICATIONS_KEY]) || watched(keys, CLIENT_SETTINGS) {
            self.reload_notifications(messenger).await?;
        }
        if watched(keys, &[SEND_TIME_KEY]) {
            info!("配置 {SEND_TIME_KEY} 变更，重载 通知发送时段...");
            let messages = messenger.service();
            messages
                .reload_schedule()
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    async fn reload_downloader(&self) -> Result<(), String> {
        info!("配置 {DOWNLOADERS_KEY} 变更，重载 下载器...");
        let configs = mp_api::store::system_config(self.auth.pool(), DOWNLOADERS_KEY)
            .await
            .map_err(|error| error.to_string())?;
        self.downloader.reload(configs).await;
        Ok(())
    }

    /// 重建通知渠道；正在发送的通知用旧的渠道发完。
    async fn reload_notifications(&self, messenger: &Messenger) -> Result<(), String> {
        info!("通知渠道配置变更，重载 通知渠道...");
        let deps = client_deps(&self.state, &self.auth)
            .await
            .map_err(|error| error.message)?;
        let messages = messenger.service();
        messages
            .reload_channels(Some(deps))
            .await
            .map_err(|error| error.to_string())?;
        // 接收消息的渠道与菜单随之更新（#88）；启动完成前还没有装配。
        if let Ok(interaction) = self.state.interaction() {
            interaction.reload(messages).await;
        }
        Ok(())
    }

    /// 按当前配置重建识别链，并换掉依赖识别选项的部分。进行中的识别与提交按旧配置完成。
    async fn reload_recognition(&self) -> Result<(), String> {
        info!("识别与媒体来源配置变更，重载 识别链...");
        let settings = Arc::new(self.auth.settings().clone());
        let options = mp_api::recognize::load_parse_options(self.auth.pool(), &settings)
            .await
            .map_err(|error| error.to_string())?;
        let chain = {
            let (current, settings) = (self.chain.current(), Arc::clone(&settings));
            let options = Arc::clone(&options);
            tokio::task::spawn_blocking(move || {
                current.rebuilt(&settings, mp_api::catalog::app_version(), options)
            })
            .await
            .map_err(|error| error.to_string())?
        };
        let chain = Arc::new(chain);
        self.chain.replace(Arc::clone(&chain));
        self.state
            .replace_media_catalog(Arc::new(ChainCatalog::from_settings(chain, &settings)));
        self.downloader.qbittorrent().set_meta_options(options);
        crate::assemble_submitter(&self.state, &self.auth, &self.bus, &self.clock)
            .await
            .map_err(|error| error.to_string())
    }
}

/// 变更的键是否涉及 `watch`。
fn watched(keys: &[String], watch: &[&str]) -> bool {
    keys.iter().any(|key| watch.contains(&key.as_str()))
}

#[cfg(test)]
pub(crate) mod tests;
