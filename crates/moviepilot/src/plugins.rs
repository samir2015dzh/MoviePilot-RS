//! 内置插件的装配（工单 #98）：登记表、宿主能力，以及随站点认证等级加载或停下插件。
//!
//! 新增内置插件时在 [`registrations`] 里加一行，步骤见 `mp-plugin` 的说明。

use std::sync::Arc;
use std::time::Duration;

use jiff::tz::TimeZone;
use mp_api::AppState;
use mp_api::interaction::Interaction;
use mp_auth::service::AuthService;
use mp_message::system::SystemMessage;
use mp_message::{Message, MessageService, RenderContext};
use mp_plugin::runtime::{PluginRuntime, RuntimeParts};
use mp_plugin::{Host, PluginError, PluginResult, PluginStore, Registration};
use mp_plugin_identifiers::{Edit, IdentifierHost, Network};
use mp_resource::SiteResources;
use mp_runtime::event::{BoxFuture, EventBus};
use mp_runtime::scheduler::{Scheduler, SchedulerConfig};
use tokio::sync::watch;

/// 编译进程序的插件；次序即 Python 里同一事件的处理次序。
pub fn registrations(state: &AppState) -> Vec<Registration> {
    // 识别词同步两件（#101）。
    let identifiers: Arc<dyn IdentifierHost> = Arc::new(Identifiers(state.clone()));
    mp_plugin_identifiers::registrations(&identifiers)
}

/// 识别词插件的宿主能力：经设置接口同一条写入与刷新通道改写全局识别词。
struct Identifiers(AppState);

impl IdentifierHost for Identifiers {
    fn edit(&self, edit: Edit) -> BoxFuture<'_, PluginResult<()>> {
        Box::pin(async move {
            self.0
                .edit_system_config("CustomIdentifiers", |db, current| {
                    Box::pin(async move { edit(db, current).await.map_err(|error| error.0) })
                })
                .await
                .map_err(PluginError)
        })
    }

    fn network(&self) -> Network {
        let settings = self.0.auth().map(|auth| auth.settings().clone()).ok();
        Network {
            proxy: settings.as_ref().and_then(mp_http::proxy_from_settings),
            github_headers: settings.map_or_else(Vec::new, |settings| settings.github_headers()),
            timeout: Duration::from_secs(15),
            retry_delay: Duration::from_secs(5),
        }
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
