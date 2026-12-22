//! Emby 模块与系统配置 `MediaServers` 的运行时：启动时装配，配置变更时重载。
//!
//! 配置取装配或最近一次重载时的快照，查询、同步与定时计划看到的服务器总与模块实例一致（Python 读进程内的系统
//! 配置缓存，模块随配置变更事件重建）。

use std::sync::{Arc, PoisonError, RwLock};

use mp_mediaserver::emby::{ClientDeps, EmbyModule, ModuleDeps, SuperuserReader};
use mp_mediaserver::{MediaServerConf, parse_mediaserver_configs};
use serde_json::Value;
use tokio::sync::Mutex;
use tracing::error;

/// 媒体服务器运行时（克隆共享同一份模块）。
#[derive(Debug, Clone)]
pub struct MediaServerRuntime {
    module: Arc<EmbyModule>,
    configs: Arc<RwLock<Value>>,
    /// 串行化同步（Python 模块级锁）。
    pub(crate) sync_lock: Arc<Mutex<()>>,
}

/// `MediaServerHelper.get_configs`：名称与类型都非空的配置，按名称去重（后者覆盖，保留首次出现的位置）。
#[must_use]
pub fn service_configs(value: &Value, include_disabled: bool) -> Vec<MediaServerConf> {
    let present = |text: &Option<String>| text.as_ref().is_some_and(|t| !t.is_empty());
    let mut configs: Vec<MediaServerConf> = Vec::new();
    for conf in parse_mediaserver_configs(value) {
        if !present(&conf.name) || !present(&conf.kind) || !(include_disabled || conf.is_enabled())
        {
            continue;
        }
        match configs.iter_mut().find(|c| c.name == conf.name) {
            Some(slot) => *slot = conf,
            None => configs.push(conf),
        }
    }
    configs
}

impl MediaServerRuntime {
    /// 按 `MediaServers` 的当前值装配并连接各实例；单个实例失败只记日志。
    pub async fn assemble(configs: Value, superuser: SuperuserReader, client: ClientDeps) -> Self {
        let configs = Arc::new(RwLock::new(configs));
        let reader = Arc::clone(&configs);
        let module = Arc::new(EmbyModule::new(ModuleDeps {
            config_reader: Arc::new(move || {
                reader
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone()
            }),
            superuser,
            // 认证拦截事件随媒体服务器辅助认证接入，这里只做查询。
            auth_intercept: Arc::new(|_| None),
            client,
        }));
        let runtime = Self {
            module,
            configs,
            sync_lock: Arc::default(),
        };
        runtime.init_module().await;
        runtime
    }

    async fn init_module(&self) {
        if let Err(err) = self.module.init_module().await {
            error!("Emby 模块初始化失败：{}", err.message);
        }
    }

    /// 换成新的配置并重建实例；重建完成前仍由旧实例应答。
    pub async fn reload(&self, configs: Value) {
        *self.configs.write().unwrap_or_else(PoisonError::into_inner) = configs;
        self.init_module().await;
    }

    /// Emby 模块。
    #[must_use]
    pub fn module(&self) -> &EmbyModule {
        &self.module
    }

    /// `get_mediaserver_configs(include_disabled)`。
    #[must_use]
    pub fn configs(&self, include_disabled: bool) -> Vec<MediaServerConf> {
        service_configs(
            &self.configs.read().unwrap_or_else(PoisonError::into_inner),
            include_disabled,
        )
    }

    /// 已启用服务器的名称。
    #[must_use]
    pub fn server_names(&self) -> Vec<String> {
        self.configs(false)
            .into_iter()
            .filter_map(|conf| conf.name)
            .collect()
    }

    /// 公共定时服务中的一轮：断开的服务器尝试重连。
    pub async fn scheduler_job(&self) {
        self.module.scheduler_job().await;
    }
}
