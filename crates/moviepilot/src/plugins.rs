//! 内置插件的装配（工单 #98）：登记表、宿主能力，以及随站点认证等级加载或停下插件。
//!
//! 新增内置插件时在 [`registrations`] 里加一行，步骤见 `mp-plugin` 的说明。

use std::sync::Arc;

use jiff::tz::TimeZone;
use mp_api::AppState;
use mp_api::interaction::Interaction;
use mp_auth::service::AuthService;
use mp_download::DownloaderRuntime;
use mp_downloader::parse_downloader_configs;
use mp_downloader::qbittorrent::Qbittorrent;
use mp_message::system::SystemMessage;
use mp_message::{Message, MessageService, RenderContext};
use mp_plugin::runtime::{PluginRuntime, RuntimeParts};
use mp_plugin::{Host, PluginStore, Registration};
use mp_plugin_downloadtag::host::{ChainMedia, Downloaders, HostSettings, ResourceSites};
use mp_recognize::ChainHandle;
use mp_resource::SiteResources;
use mp_runtime::event::{BoxFuture, EventBus};
use mp_runtime::scheduler::{Scheduler, SchedulerConfig};
use tokio::sync::watch;

/// 编译进程序的插件；次序即 Python 里同一事件的处理次序。
pub fn registrations(
    auth: &Arc<AuthService>,
    downloader: &DownloaderRuntime,
    chain: &ChainHandle,
    resources: Option<&SiteResources>,
) -> Vec<Registration> {
    vec![download_tag(auth, downloader, chain, resources)]
}

/// 下载任务分类与标签（#99）。
fn download_tag(
    auth: &Arc<AuthService>,
    downloader: &DownloaderRuntime,
    chain: &ChainHandle,
    resources: Option<&SiteResources>,
) -> Registration {
    let settings = Arc::clone(auth);
    mp_plugin_downloadtag::registration(mp_plugin_downloadtag::Deps {
        pool: auth.pool().clone(),
        downloaders: Arc::new(Qbittorrents(downloader.clone())),
        sites: Arc::new(ResourceSites(
            resources.map(|resources| Arc::new(resources.clone()) as _),
        )),
        media: Arc::new(ChainMedia(chain.clone())),
        settings: Arc::new(move || {
            let settings = settings.settings();
            HostSettings {
                anime_genres: settings.anime_genreids.clone(),
                torrent_tag: settings.torrent_tag.clone(),
            }
        }),
    })
}

/// 已配置的 qBittorrent 下载器。
struct Qbittorrents(DownloaderRuntime);

impl Downloaders for Qbittorrents {
    fn names(&self) -> Vec<String> {
        parse_downloader_configs(&self.0.downloaders_config())
            .into_iter()
            .filter(|config| config.is_enabled() && config.kind.as_deref() == Some("qbittorrent"))
            .filter_map(|config| config.name)
            .collect()
    }

    fn instances(&self) -> Vec<(String, Arc<Qbittorrent>)> {
        let instances = self.0.qbittorrent().get_instances().into_iter();
        instances
            .filter_map(|(name, client)| Some((name?, client)))
            .collect()
    }
}

/// 插件用到的宿主能力。
struct AppHost {
    auth: Arc<AuthService>,
    messages: MessageService,
    level: Option<watch::Receiver<i64>>,
}

impl Host for AppHost {
    fn auth_level(&self) -> i64 {
        self.level.as_ref().map_or(1, |level| *level.borrow())
    }

    fn timezone(&self) -> TimeZone {
        SchedulerConfig::from_settings(&self.auth.settings()).timezone
    }

    fn notify(&self, message: Message) -> BoxFuture<'_, ()> {
        let context = RenderContext::default();
        Box::pin(self.messages.post_message(message, context))
    }

    fn alert(&self, title: &str, text: &str) {
        self.messages
            .system()
            .put(SystemMessage::plugin(title, text));
    }

    fn plugin_link(&self, instance_id: &str) -> Option<String> {
        let page = format!("#/plugins?tab=installed&id={instance_id}");
        mp_api::download_submit::page_url(&self.auth.settings().app_domain, &page)
    }
}

/// 创建插件运行时并接到定时服务与接口，在定时服务初始化之前调用；插件由 [`start`] 加载。
pub fn assemble(
    state: &AppState,
    auth: &Arc<AuthService>,
    bus: &EventBus,
    messages: &MessageService,
    scheduler: &Scheduler,
    resources: Option<&SiteResources>,
    registrations: Vec<Registration>,
) -> PluginRuntime {
    let runtime = PluginRuntime::new(RuntimeParts {
        registrations,
        store: PluginStore::new(auth.pool().clone()),
        bus: bus.clone(),
        host: Arc::new(AppHost {
            auth: Arc::clone(auth),
            messages: messages.clone(),
            level: resources.map(SiteResources::level_changes),
        }),
        log: mp_log::handle().cloned(),
    });
    runtime.attach(scheduler);
    state.set_plugins(runtime.clone());
    runtime
}

/// 在后台加载启用的插件，不耽误接口就绪；之后认证等级变化时加载够级的、停下不够级的。
///
/// 各项业务与聊天命令都就绪之后调用：插件一加载就可能执行任务、收到事件。
pub fn start(
    runtime: &PluginRuntime,
    interaction: &Interaction,
    messages: &MessageService,
    resources: Option<&SiteResources>,
) {
    let (commands, messages) = (interaction.clone(), messages.clone());
    runtime.on_commands_changed(Arc::new(move || commands.register_menu(&messages)));
    let runtime = runtime.clone();
    // 先订阅再加载，加载期间的变化也不会漏掉；站点资源服务停止后结束。
    let level = resources.map(SiteResources::level_changes);
    tokio::spawn(async move {
        runtime.start().await;
        let Some(mut level) = level else {
            return;
        };
        while level.changed().await.is_ok() {
            runtime.auth_changed().await;
        }
    });
}
