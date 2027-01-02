//! 单个下载提交链的组合（工单 #56）：以 `mp-api` 的识别服务、分类目录规则与认证服务的连接池装配
//! [`mp_download::submission::DownloadSubmitter`]。
//!
//! - 媒体补全（`supplement_tmdb_info`）与跨来源投影（`convert_media_identity`）经当前的识别服务；
//! - 下载目录取当前系统配置 `Directories`、`Storages` 与活动分类策略（每次提交读取）；
//! - 种子获取经 `mp-torrent` 的资源获取服务（站点 Cookie/UA 只读 `site` 表，缓存在 `TEMP_PATH`）；
//! - 通知端口由调用方给出（正式服务为 [`AppState::download_messenger`]，缺省写日志），提交前钩子默认放行。

use std::sync::Arc;

use jiff::tz::TimeZone;
use mp_auth::service::AuthService;
use mp_download::submission::chain::SubmitterDeps;
use mp_download::submission::{
    BoxFuture, DirectorySource, DownloadMessenger, DownloadSubmitter, IdentityConverter,
    LogMessenger, NoSubmissionHooks, SubmissionHooks, SubmissionRecognizer, SubmissionSettings,
};
use mp_meta::{MediaType, MetaInfo};
use mp_naming::{CategoryResolver, DirectoryHelper};
use mp_recognize::identity::TMDB;
use mp_recognize::{MediaInfo, MediaMappingPort};
use mp_runtime::clock::{Clock, SystemClock};
use serde_json::{Map, Value};

use crate::AppState;
use crate::recognize::MediaRecognizer;
use crate::routes::transfer::directory_helper;

/// 进程内共享的无效种子地址记忆（Python `TorrentHelper` 的类级缓存）。
static INVALID_TORRENTS: std::sync::LazyLock<mp_torrent::InvalidTorrentCache> =
    std::sync::LazyLock::new(mp_torrent::InvalidTorrentCache::default);

/// 进程内共享的无效种子地址记忆，供种子缓存清理与重新识别使用。
pub(crate) fn invalid_torrents() -> &'static mp_torrent::InvalidTorrentCache {
    &INVALID_TORRENTS
}

/// 以 [`MediaRecognizer`] 实现的提交识别端口。
#[derive(Debug, Clone)]
pub struct ApiSubmissionRecognizer {
    recognizer: Arc<dyn MediaRecognizer>,
    mapping: Option<Arc<dyn MediaMappingPort>>,
}

impl ApiSubmissionRecognizer {
    /// 包装识别服务；`mapping` 为转换身份时先查的共享关系。
    #[must_use]
    pub fn new(
        recognizer: Arc<dyn MediaRecognizer>,
        mapping: Option<Arc<dyn MediaMappingPort>>,
    ) -> Self {
        Self {
            recognizer,
            mapping,
        }
    }
}

impl IdentityConverter for ApiSubmissionRecognizer {
    fn convert_media_identity<'a>(
        &'a self,
        target_source: &'a str,
        media_source: &'a str,
        media_id: &'a str,
        mtype: Option<MediaType>,
        season: Option<i64>,
    ) -> BoxFuture<'a, Result<Option<Map<String, Value>>, String>> {
        Box::pin(async move {
            if target_source != TMDB {
                return Ok(None);
            }
            let mapping = self.mapping.clone();
            let converted = self
                .recognizer
                .convert_to_tmdb(mapping, media_source, media_id, mtype, season)
                .await;
            Ok(converted)
        })
    }

    fn recognize_media<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        self.recognizer.recognize_media_with_meta(
            meta,
            mtype,
            media_source,
            media_id,
            episode_group,
        )
    }
}

impl SubmissionRecognizer for ApiSubmissionRecognizer {
    fn supplement_tmdb_info<'a>(
        &'a self,
        media: MediaInfo,
        _meta: &'a MetaInfo,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        Box::pin(async move { Some(self.recognizer.supplement_tmdb_info(media).await) })
    }
}

/// 每次提交读取当前目录配置与活动分类策略。
#[derive(Debug, Clone)]
pub struct ApiDirectories {
    state: AppState,
    service: Arc<AuthService>,
}

impl DirectorySource for ApiDirectories {
    fn directory_helper(&self) -> BoxFuture<'_, Result<DirectoryHelper, String>> {
        Box::pin(async move {
            let classification = self
                .state
                .classification(&self.service)
                .await
                .map_err(|e| format!("{e:?}"))?;
            let policy =
                mp_classify::execution::PolicySource::active_policy(&*classification.runtime)
                    .map(|policy| policy.to_value());
            directory_helper(&self.service, CategoryResolver::new(policy))
                .await
                .map_err(|e| format!("{e:?}"))
        })
    }
}

/// `MP_DOMAIN("#/downloading")`：`APP_DOMAIN` 为空时为 `None`。
#[must_use]
pub fn downloading_url(app_domain: &str) -> Option<String> {
    page_url(app_domain, "#/downloading")
}

/// `MP_DOMAIN(url)`：前端页面（以 `#/` 开头）的外部地址；`APP_DOMAIN` 为空时为 `None`。
#[must_use]
pub fn page_url(app_domain: &str, page: &str) -> Option<String> {
    if app_domain.is_empty() {
        return None;
    }
    let mut host = app_domain.to_owned();
    if !host.ends_with('/') {
        host.push('/');
    }
    if !host.starts_with("http://") && !host.starts_with("https://") {
        host.insert_str(0, "http://");
    }
    let base = host.split('#').next().unwrap_or_default();
    Some(format!("{base}{page}"))
}

/// 组合时可替换的部件（契约回放注入固定时钟、时区与事实标识）。
pub struct ComposeOptions {
    /// 时钟。
    pub clock: Arc<dyn Clock>,
    /// 宿主本地时区。
    pub tz: TimeZone,
    /// 下载事实标识来源。
    pub occurrence: Arc<dyn mp_download::records::settlement::Occurrence>,
    /// 提交前钩子。
    pub hooks: Arc<dyn SubmissionHooks>,
    /// 消息发送。
    pub messenger: Arc<dyn DownloadMessenger>,
    /// 事件总线（`DownloadAdded` 立即投递）；没有时只写 Outbox，由分发器展开。
    pub bus: Option<mp_runtime::event::EventBus>,
    /// 替换 `DownloadAdded` 的即时投递（契约回放记录投递载荷）；给出时不经事件总线。
    pub publish: Option<PublishFn>,
}

/// `DownloadAdded` 即时投递函数。
pub type PublishFn =
    Arc<dyn Fn(Map<String, Value>) -> BoxFuture<'static, mp_outbox::EffectResult> + Send + Sync>;

impl Default for ComposeOptions {
    fn default() -> Self {
        Self {
            clock: Arc::new(SystemClock),
            tz: TimeZone::system(),
            occurrence: Arc::new(mp_download::records::settlement::RandomOccurrence),
            hooks: Arc::new(NoSubmissionHooks),
            messenger: Arc::new(LogMessenger),
            bus: None,
            publish: None,
        }
    }
}

/// 按当前配置组合提交服务。
///
/// # Errors
///
/// 下载器运行时装配失败（读取 `Downloaders` 出错）。
pub async fn compose(
    state: &AppState,
    service: &Arc<AuthService>,
    options: ComposeOptions,
) -> Result<DownloadSubmitter, crate::response::ApiError> {
    let runtime = state.downloader(service).await?;
    let recognizer = state.recognizer(service);
    let settings = service.settings();
    let temp = settings.temp_path();
    let cache = mp_torrent::TorrentFileCache::new(&temp);
    let helper = mp_torrent::TorrentHelper::new(
        Arc::new(mp_torrent::HttpTorrentTransport),
        cache.clone(),
        INVALID_TORRENTS.clone(),
    )
    .with_proxy(settings.proxy().map(|proxy| proxy.https))
    .with_throttle(Arc::new(mp_site::SiteRequestThrottle::new(
        service.pool().clone(),
    )))
    .with_protocol(Arc::new(mp_site_access::protocol::IndexerProtocol));
    let access = state.site_access(service);
    let fetcher = mp_torrent::ResourceFetcher::new(
        helper,
        Arc::new(mp_torrent::resource::PgSiteCredentials::new(
            service.pool().clone(),
        )),
        mp_torrent::resource::UserAgentConfig {
            site_user_agent: settings.site_user_agent.clone(),
            user_agent: settings.user_agent(crate::catalog::app_version()),
        },
    )
    .with_identity(Arc::new(mp_site_access::protocol::IndexerProtocol))
    .with_resolver(access.clone())
    .with_refresher(access);
    let mut media_extensions = settings.rmt_mediaext.clone();
    media_extensions.extend(settings.download_tmpext.iter().cloned());
    media_extensions.extend(settings.rmt_subext.iter().cloned());
    media_extensions.extend(settings.rmt_audioext.iter().cloned());
    let publish: PublishFn = match (options.publish, options.bus) {
        (Some(publish), _) => publish,
        (None, Some(bus)) => Arc::new(move |payload: Map<String, Value>| {
            let kind = mp_runtime::event::EventType::DownloadAdded;
            let accepted = bus.try_post(kind, Some(Value::Object(payload)), None);
            Box::pin(async move {
                if accepted {
                    Ok(true)
                } else {
                    Err("事件总线已经停下".to_owned())
                }
            })
        }),
        (None, None) => Arc::new(|_payload: Map<String, Value>| Box::pin(async { Ok(true) })),
    };
    Ok(DownloadSubmitter::new(SubmitterDeps {
        runtime,
        fetcher,
        pool: service.pool().clone(),
        outbox: Arc::new(mp_outbox::OutboxStore::new(service.pool().clone())),
        clock: options.clock,
        tz: options.tz,
        occurrence: options.occurrence,
        recognizer: Arc::new(ApiSubmissionRecognizer::new(
            Arc::clone(&recognizer),
            state.media_mapping(),
        )),
        hooks: options.hooks,
        messenger: options.messenger,
        directories: Arc::new(ApiDirectories {
            state: state.clone(),
            service: Arc::clone(service),
        }),
        publish,
        settings: SubmissionSettings {
            media_extensions,
            video_extensions: settings.rmt_mediaext.clone(),
            parse_options: recognizer.parse_options(),
            downloading_url: downloading_url(&settings.app_domain),
            torrent_cache: Some(Arc::new(cache)),
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloading_url_follows_mp_domain() {
        assert_eq!(downloading_url(""), None);
        assert_eq!(
            downloading_url("mp.example.com").as_deref(),
            Some("http://mp.example.com/#/downloading")
        );
        assert_eq!(
            downloading_url("https://mp.example.com/sub/").as_deref(),
            Some("https://mp.example.com/sub/#/downloading")
        );
    }
}
