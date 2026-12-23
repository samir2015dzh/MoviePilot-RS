//! 内置插件的装配（工单 #98）：登记表、宿主能力，以及随站点认证等级加载或停下插件。
//!
//! 新增内置插件时在 `plugins/` 里加一个文件，再在 [`registrations`] 里加一行，步骤见 `mp-plugin` 的说明。

mod downloaderhelper;
mod downloadtag;
mod episodegroup;
mod identifiers;
mod sitestatistic;
mod subscribegroup;

use std::sync::Arc;

use jiff::tz::TimeZone;
use mp_api::AppState;
use mp_api::interaction::Interaction;
use mp_auth::service::AuthService;
use mp_download::DownloaderRuntime;
use mp_library::MediaServerRuntime;
use mp_message::system::SystemMessage;
use mp_message::{Message, MessageService, RenderContext};
use mp_outbox::HandlerRegistry;
use mp_plugin::runtime::{PluginRuntime, RuntimeParts};
use mp_plugin::{Host, PluginStore, Registration};
use mp_recognize::ChainHandle;
use mp_resource::SiteResources;
use mp_runtime::event::{BoxFuture, EventBus, EventType};
use mp_runtime::scheduler::{Scheduler, SchedulerConfig};
use tokio::sync::watch;

/// 内置插件要用到的运行时。
pub struct Runtimes<'a> {
    pub state: &'a AppState,
    pub auth: &'a Arc<AuthService>,
    pub downloader: &'a DownloaderRuntime,
    pub mediaserver: &'a MediaServerRuntime,
    pub chain: &'a ChainHandle,
    pub resources: Option<&'a SiteResources>,
}

/// 编译进程序的插件；次序即 Python 里同一事件的处理次序。每个插件怎样接到业务写在各自的文件里。
pub fn registrations(runtimes: &Runtimes<'_>) -> Vec<Registration> {
    [
        vec![downloadtag::registration(runtimes)],
        vec![downloaderhelper::registration(runtimes)],
        vec![episodegroup::registration(runtimes)],
        identifiers::registrations(runtimes),
        vec![sitestatistic::registration(runtimes)],
        vec![subscribegroup::registration(runtimes)],
    ]
    .into_iter()
    .flatten()
    .collect()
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

/// 登记插件的整理完成事件的派发：这种事件只经 Outbox 逐处理器投递，不像添加订阅、添加下载那样提交后直接上总线。
/// 停用的插件跳过，还没加载的稍后重试。
pub fn outbox(registry: HandlerRegistry, bus: &EventBus) -> HandlerRegistry {
    let ids = mp_plugin_episodegroup::MANIFEST.handler_ids(EventType::TransferComplete);
    ids.iter().fold(registry, |registry, id| {
        crate::subscribe_events::transfer_outbox(registry, bus, id)
    })
}

/// 创建插件运行时并接到定时服务与接口，在定时服务初始化之前调用；插件由 [`start`] 加载。`level` 是站点认证等级，
/// 没有站点资源时为空，按 1 级。
pub fn assemble(
    state: &AppState,
    auth: &Arc<AuthService>,
    bus: &EventBus,
    messages: &MessageService,
    scheduler: &Scheduler,
    level: Option<watch::Receiver<i64>>,
    registrations: Vec<Registration>,
) -> PluginRuntime {
    let runtime = PluginRuntime::new(RuntimeParts {
        registrations,
        store: PluginStore::new(auth.pool().clone()),
        bus: bus.clone(),
        host: Arc::new(AppHost {
            auth: Arc::clone(auth),
            messages: messages.clone(),
            level,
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
    level: Option<watch::Receiver<i64>>,
) {
    let (commands, messages) = (interaction.clone(), messages.clone());
    runtime.on_commands_changed(Arc::new(move || commands.register_menu(&messages)));
    let runtime = runtime.clone();
    // `level` 在加载之前就已订阅，加载期间的变化也不会漏掉；站点资源服务停止后结束。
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
