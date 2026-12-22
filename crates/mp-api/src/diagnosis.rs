//! 系统自检（#93）在服务内的组合：备份服务、重启控制，以及已装配模块的状态。

use std::sync::Arc;

use mp_auth::service::AuthService;
use mp_diagnosis::doctor::{DoctorPorts, ModuleIssue, RuntimeInspector};
use mp_image::dns::BoxFuture;
use mp_message::channel::ChannelKind;
use mp_sitebridge::BridgeState;

use crate::module_test::Scrubber;
use crate::routes::system::{ModuleState, module_states, system_config};
use crate::{AppState, catalog};

impl AppState {
    /// 自检的依赖，取自当前服务。
    #[must_use]
    pub fn doctor_ports(&self, service: &Arc<AuthService>) -> DoctorPorts {
        let database = self.database(service);
        let mut ports = DoctorPorts::new(
            Arc::clone(service.settings_handle()),
            catalog::app_version(),
            Arc::clone(&database.backup),
            Arc::new(database.tools()),
        );
        let operations = self.operations();
        ports.restart_managed = operations.restart.can_restart();
        ports.procfs = operations.procfs;
        ports.runtime = Some(Arc::new(Runtime {
            service: Arc::clone(service),
            downloader: Arc::clone(&self.downloader),
            mediaserver: Arc::clone(&self.mediaserver),
            messenger: Arc::clone(&self.messenger),
            resources: Arc::clone(&self.site_resources),
        }));
        ports
    }
}

/// 只持有需要的几个运行时，不持有整个状态，免得互相引用。
struct Runtime {
    service: Arc<AuthService>,
    downloader: Arc<tokio::sync::OnceCell<mp_download::DownloaderRuntime>>,
    mediaserver: Arc<tokio::sync::OnceCell<mp_library::MediaServerRuntime>>,
    messenger: Arc<std::sync::OnceLock<crate::messaging::Messenger>>,
    resources: Arc<std::sync::OnceLock<mp_resource::SiteResources>>,
}

/// 一类服务的实例：建成的数量与没有建成的名称和原因。
struct Instances {
    config: &'static str,
    ready: usize,
    errors: Vec<(Option<String>, String)>,
}

impl Runtime {
    /// 一个模块的实例；没有实例概念的模块与尚未装配的运行时为 `None`。
    fn instances(&self, id: &str) -> Option<Instances> {
        match id {
            "EmbyModule" => {
                let module = self.mediaserver.get()?.module();
                Some(Instances {
                    config: "MediaServers",
                    ready: module.get_instances().len(),
                    errors: module.get_init_errors(),
                })
            }
            "QbittorrentModule" => {
                let runtime = self.downloader.get()?;
                let module = runtime.qbittorrent();
                Some(Instances {
                    config: "Downloaders",
                    ready: module.get_instances().len(),
                    errors: module.get_init_errors(),
                })
            }
            _ => {
                let kinds = [
                    ChannelKind::Telegram,
                    ChannelKind::Wechat,
                    ChannelKind::WechatClawBot,
                ];
                let kind = kinds.into_iter().find(|kind| kind.module().0 == id)?;
                let messages = self.messenger.get()?.service();
                let channels = messages.channels();
                let failures = messages.init_failures().into_iter();
                Some(Instances {
                    config: "Notifications",
                    ready: channels.iter().filter(|c| c.kind == kind).count(),
                    errors: failures
                        .filter(|failure| failure.kind == kind.as_type())
                        .map(|failure| (failure.name, failure.error))
                        .collect(),
                })
            }
        }
    }

    async fn issue(&self, module: &ModuleState) -> Result<Option<ModuleIssue>, String> {
        let text = |key: &str| module.spec[key].as_str().unwrap_or_default().to_owned();
        let id = text("id");
        let Some(instances) = self.instances(&id) else {
            return Ok(None);
        };
        // 没有失败的实例就是正常，包括一个实例也没有配置。
        if instances.errors.is_empty() {
            return Ok(None);
        }
        let config = system_config(&self.service, instances.config).await;
        let config = config.map_err(|_| "读取系统配置失败".to_owned())?;
        let scrubber = Scrubber::for_config(&config);
        let errors = instances.errors.into_iter();
        Ok(Some(ModuleIssue {
            id,
            name: text("name"),
            kind: text("type"),
            failed: instances.ready == 0,
            errors: errors
                .map(|(name, error)| (name.unwrap_or_default(), scrubber.clean(&error)))
                .collect(),
        }))
    }
}

impl RuntimeInspector for Runtime {
    fn module_issues(&self) -> BoxFuture<'_, Result<Vec<ModuleIssue>, String>> {
        Box::pin(async move {
            let states = module_states(&self.service).await;
            let states = states.map_err(|_| "读取系统配置失败".to_owned())?;
            let mut issues = Vec::new();
            for module in states.iter().filter(|module| module.active) {
                issues.extend(self.issue(module).await?);
            }
            Ok(issues)
        })
    }

    fn resource_problem(&self) -> Option<String> {
        match self.resources.get()?.bridge().state() {
            BridgeState::Failed(reason) => Some(reason),
            BridgeState::Stopped => Some("已停止".to_owned()),
            BridgeState::Starting | BridgeState::Ready(_) => None,
        }
    }
}
