//! 消息服务（`mp-message`）的装配，以及各业务的通知端口在它上面的实现（工单 #87）。
//!
//! 业务 crate 各自定义通知端口（下载与订阅的 [`DownloadMessenger`]、整理的 [`TransferMessenger`] 与
//! [`CleanupMessenger`]、站点数据的 [`SiteNotifier`]），由 [`Messenger`] 统一实现：补全链接、图片与模板变量后交给
//! [`MessageService`]。没有注入消息服务时各端口只写日志。

use std::sync::{Arc, PoisonError, RwLock};

use jiff::tz::TimeZone;
use mp_auth::service::AuthService;
use mp_config::Settings;
use mp_download::submission::context::message_image;
use mp_download::submission::{
    DownloadMessenger, LogMessenger, NotificationContext, NotificationMessage,
};
use mp_image::notification::build_wechat_image_url;
use mp_message::message::{CTYPE_ORGANIZE_SUCCESS, MTYPE_MANUAL, MTYPE_ORGANIZE, MTYPE_SITE};
use mp_message::service::{MessageDeps, clawbot_store, system_hostname};
use mp_message::system::{Level, SystemMessage};
use mp_message::{Message, MessageService, RenderContext};
use mp_notify::config::ClientDeps;
use mp_notify::image::{ImageFetcher, ProxyImageFetcher};
use mp_notify::runtime::{ImageUrlMapper, NotifyEnv};
use mp_notify::telegram::client::TelegramDeps;
use mp_notify::telegram::format::NoticeMarkdown;
use mp_runtime::clock::Clock;
use mp_runtime::event::{BoxFuture, EventBus};
use mp_site_access::SiteMessage;
use mp_transfer::snapshot::{restore_media, restore_meta};
use mp_transfer_flow::downloader::{CleanupMessenger, CleanupNotice};
use mp_transfer_followup::TransferMessenger;
use mp_transfer_followup::followup::SuccessDelivery;
use mp_transfer_followup::notifications::FailureMessage;
use serde_json::{Map, Value};

use crate::AppState;
use crate::catalog;
use crate::download_submit::page_url;
use crate::response::ApiError;

/// 渠道客户端读取的部署设置，任一变更都要重建渠道。
pub const CLIENT_SETTINGS: &[&str] = &["PROXY_HOST", "APP_DOMAIN", "PROJECT_NAME"];

/// 通知图片的下载方式，三个渠道下载海报、原图与附图都经它。
///
/// 经图片代理（#91）抓取：每一跳只连接检查过的地址，已配置的媒体服务器除外；部署设置与媒体服务器取当前值。
///
/// # Errors
///
/// 读取媒体服务器配置失败。
async fn image_fetcher(
    state: &AppState,
    service: &Arc<AuthService>,
) -> Result<Arc<dyn ImageFetcher>, ApiError> {
    let mediaserver = state.mediaserver(service).await?;
    let settings = Arc::clone(service.settings_handle());
    Ok(Arc::new(ProxyImageFetcher {
        images: state.images(service),
        config: Arc::new(move || {
            let settings = settings.read().unwrap_or_else(PoisonError::into_inner);
            crate::image::internal_config(&settings, &mediaserver)
        }),
    }))
}

/// 企业微信图文消息的图片地址改写：豆瓣图片换成本站的签名地址（`APP_DOMAIN` 有值时），设置在每次改写时读取当前值。
fn wechat_image_urls(settings: &Arc<RwLock<Settings>>) -> ImageUrlMapper {
    let settings = Arc::clone(settings);
    Arc::new(move |url| {
        let settings = settings.read().unwrap_or_else(PoisonError::into_inner);
        build_wechat_image_url(
            url,
            &settings.app_domain,
            &settings.api_v1_str,
            &settings.resource_secret_key,
        )
    })
}

/// 按当前部署设置组合渠道客户端的依赖。
///
/// # Errors
///
/// 读取媒体服务器配置失败。
pub async fn client_deps(
    state: &AppState,
    service: &Arc<AuthService>,
) -> Result<ClientDeps, ApiError> {
    let images = image_fetcher(state, service).await?;
    let settings = service.settings().clone();
    Ok(ClientDeps {
        telegram: TelegramDeps {
            images: Arc::clone(&images),
            markdown: Arc::new(NoticeMarkdown),
            forwarder: None,
        },
        env: NotifyEnv {
            proxy: settings.proxy().map(|proxy| proxy.https),
            user_agent: settings.user_agent(catalog::app_version()),
            app_domain: Some(settings.app_domain.clone()).filter(|domain| !domain.is_empty()),
            image_url_mapper: wechat_image_urls(service.settings_handle()),
            images: Some(images),
            ..NotifyEnv::default()
        },
        clawbot_store: clawbot_store(&settings.temp_path()),
    })
}

/// 创建消息服务；渠道、发送时段与发送队列在 [`MessageService::start`] 时载入。
///
/// # Errors
///
/// 读取媒体服务器配置失败。
pub async fn compose(
    state: &AppState,
    service: &Arc<AuthService>,
    bus: Option<EventBus>,
    clock: Arc<dyn Clock>,
) -> Result<MessageService, ApiError> {
    let clients = client_deps(state, service).await?;
    let superuser = service.settings().superuser.clone();
    Ok(MessageService::new(MessageDeps {
        pool: service.pool().clone(),
        clock,
        tz: TimeZone::system(),
        superuser,
        bus,
        hostname: system_hostname(),
        clients,
    }))
}

/// 各业务通知端口的统一实现。
#[derive(Clone)]
pub struct Messenger {
    messages: MessageService,
    settings: Arc<RwLock<Settings>>,
}

impl std::fmt::Debug for Messenger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Messenger").finish_non_exhaustive()
    }
}

impl Messenger {
    /// `settings` 为运行中的部署设置，用于生成页面链接。
    #[must_use]
    pub fn new(messages: MessageService, settings: Arc<RwLock<Settings>>) -> Self {
        Self { messages, settings }
    }

    /// 消息服务。
    #[must_use]
    pub fn service(&self) -> &MessageService {
        &self.messages
    }

    /// 前端页面的外部地址；没有配置 `APP_DOMAIN` 时为 `None`。
    #[must_use]
    pub fn page(&self, page: &str) -> Option<String> {
        let settings = self.settings.read().unwrap_or_else(PoisonError::into_inner);
        page_url(&settings.app_domain, page)
    }

    /// 站点通知（`MessageType.SiteMessage`）。
    pub async fn post_site(&self, message: SiteMessage) {
        let message = Message {
            source: message.source,
            mtype: Some(MTYPE_SITE.into()),
            title: Some(message.title),
            text: message.text,
            link: message.link,
            ..Message::default()
        };
        self.messages
            .post_message(message, RenderContext::default())
            .await;
    }

    /// 需要用户处理的通知（`MessageType.Manual`）。
    pub async fn post_manual(&self, title: String, text: String, link: Option<String>) {
        let message = Message {
            mtype: Some(MTYPE_MANUAL.into()),
            title: Some(title),
            text: Some(text),
            link,
            ..Message::default()
        };
        self.messages
            .post_message(message, RenderContext::default())
            .await;
    }

    /// 站点 RSS 地址续期失败。
    pub async fn post_rss_expired(&self, domain: String, reason: String) {
        self.post_site(SiteMessage {
            title: format!("站点 {domain} RSS链接已过期，自动更新失败"),
            text: Some(reason),
            link: self.page("#/site"),
            source: None,
        })
        .await;
    }
}

/// 从快照恢复消息；字段类型不符时说明是哪个字段。
fn restore(snapshot: &Map<String, Value>) -> Result<Message, String> {
    Message::from_map(snapshot).map_err(|error| format!("通知快照无效：{error}"))
}

impl DownloadMessenger for Messenger {
    fn post_message(&self, message: NotificationMessage) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            match restore(&message.model_dump()) {
                Ok(message) => {
                    self.messages
                        .post_message(message, RenderContext::default())
                        .await;
                }
                Err(error) => tracing::error!("{error}"),
            }
        })
    }

    fn snapshot(
        &self,
        message: NotificationMessage,
        context: NotificationContext,
    ) -> BoxFuture<'_, Map<String, Value>> {
        Box::pin(async move {
            let snapshot = message.model_dump();
            let message = match restore(&snapshot) {
                Ok(message) => message,
                Err(error) => {
                    tracing::error!("{error}");
                    return snapshot;
                }
            };
            let context = RenderContext {
                meta: context.meta,
                media: context.media,
                torrent: context.torrent,
                extra: context.extra,
                ..RenderContext::default()
            };
            self.messages.render(message, context).await.model_dump()
        })
    }

    fn post_snapshot<'a>(&'a self, snapshot: &'a Map<String, Value>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match restore(snapshot) {
                Ok(message) => {
                    self.messages
                        .post_message_settled(message, RenderContext::default())
                        .await;
                }
                Err(error) => tracing::error!("{error}"),
            }
        })
    }

    fn deliver<'a>(
        &'a self,
        snapshot: &'a Map<String, Value>,
        event_key: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.messages
                .post_message_strict(restore(snapshot)?, event_key)
                .await
        })
    }

    fn system_message<'a>(&'a self, text: &'a str, title: &'a str) -> BoxFuture<'a, ()> {
        self.messages
            .system()
            .put(SystemMessage::system(title, text, Level::Error));
        Box::pin(async {})
    }
}

/// 合并后的整理成功通知（`send_transfer_message`）。
fn success_message(
    delivery: SuccessDelivery,
    link: Option<String>,
) -> Result<(Message, RenderContext), String> {
    let meta = restore_meta(Some(&delivery.meta), None).map_err(|error| error.to_string())?;
    let media = restore_media(Some(&delivery.mediainfo)).map_err(|error| error.to_string())?;
    let success = delivery.message;
    let username = Value::from(success.username);
    let message = Message {
        mtype: Some(MTYPE_ORGANIZE.into()),
        ctype: Some(CTYPE_ORGANIZE_SUCCESS.into()),
        image: Some(message_image(&media)),
        username: username.clone(),
        link,
        buttons: success.buttons,
        ..Message::default()
    };
    let episodes = success.episodes_info.unwrap_or(Value::Null);
    let mut extra = Map::new();
    extra.insert("season_episode".into(), Value::from(success.season_episode));
    extra.insert("username".into(), username);
    let context = RenderContext {
        meta: Some(meta),
        media: Some(media),
        transfer: delivery.transferinfo.as_object().cloned(),
        episodes: episodes.as_array().cloned(),
        extra,
        ..RenderContext::default()
    };
    Ok((message, context))
}

impl TransferMessenger for Messenger {
    fn post_failure(&self, message: FailureMessage) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let message = Message {
                mtype: Some(message.mtype.to_owned()),
                title: Some(message.title),
                text: Some(message.text),
                image: message.image,
                username: Value::from(message.username),
                link: message.link,
                buttons: message.buttons,
                ..Message::default()
            };
            self.messages
                .post_message(message, RenderContext::default())
                .await;
        })
    }

    fn post_success(&self, delivery: SuccessDelivery) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            match success_message(delivery, self.page("#/history")) {
                Ok((message, context)) => self.messages.post_message(message, context).await,
                Err(error) => tracing::error!("整理成功通知无法恢复媒体信息：{error}"),
            }
        })
    }
}

impl CleanupMessenger for Messenger {
    fn post(&self, notice: CleanupNotice) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let message = Message {
                mtype: Some(MTYPE_MANUAL.into()),
                title: Some(notice.title),
                text: Some(notice.text),
                username: Value::from(notice.username),
                link: notice.link.or_else(|| self.page("#/history")),
                ..Message::default()
            };
            self.messages
                .post_message(message, RenderContext::default())
                .await;
        })
    }
}

impl AppState {
    /// 注入消息服务（只生效一次），并接上站点 RSS 续期失败的通知。
    pub fn set_messages(&self, service: &AuthService, messages: MessageService) {
        let messenger = Messenger::new(messages, Arc::clone(service.settings_handle()));
        if self.messenger.set(messenger.clone()).is_ok() {
            self.rss.set_expired_notice(Arc::new(move |domain, reason| {
                let messenger = messenger.clone();
                Box::pin(async move { messenger.post_rss_expired(domain, reason).await })
            }));
        }
    }

    /// 通知端口（尚未注入消息服务时为 `None`）。
    #[must_use]
    pub fn messenger(&self) -> Option<&Messenger> {
        self.messenger.get()
    }

    /// 消息服务；尚未注入时为 503。
    pub fn messages(&self) -> Result<&MessageService, ApiError> {
        self.messenger.get().map(Messenger::service).ok_or_else(|| {
            ApiError::new(
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "消息服务尚未启动",
            )
        })
    }

    /// 下载与订阅的通知端口；尚未注入消息服务时只写日志。
    #[must_use]
    pub fn download_messenger(&self) -> Arc<dyn DownloadMessenger> {
        match self.messenger.get() {
            Some(messenger) => Arc::new(messenger.clone()),
            None => Arc::new(LogMessenger),
        }
    }
}
