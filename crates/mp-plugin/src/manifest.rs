//! 插件的编译期登记：标识、展示信息与它用到的触发点。

use std::fmt;
use std::sync::Arc;

use mp_runtime::event::{BoxFuture, EventType};
use serde_json::{Map, Value};

use crate::context::PluginContext;
use crate::plugin::{Plugin, PluginResult};

/// 插件的静态信息，对应 Python 插件类的 `plugin_*` 属性；标识、名称、图标与次序要和原插件相同。
#[derive(Debug, Clone, Copy)]
pub struct Manifest {
    /// 标识（Python 类名），区分大小写；配置、数据、日志与路由都用它。
    pub id: &'static str,
    /// 名称。
    pub name: &'static str,
    /// 描述。
    pub desc: &'static str,
    /// 图标：前端图标库里的文件名，或 `http(s)` 地址。
    pub icon: &'static str,
    /// 版本。
    pub version: &'static str,
    /// 作者。
    pub author: &'static str,
    /// 作者主页。
    pub author_url: &'static str,
    /// 加载与展示次序，小的在前。
    pub order: i64,
    /// 需要的站点认证等级，不够时不加载也不展示。
    pub auth_level: i64,
    /// 是否有数据页（[`Plugin::page`]）。
    pub has_page: bool,
    /// 是否有仪表盘组件（[`Plugin::dashboard`]）。
    pub has_dashboard: bool,
    /// 订阅的广播事件。
    pub events: &'static [Subscription],
    /// 聊天命令。
    pub commands: &'static [Command],
    /// 插件自己的 HTTP 接口。
    pub apis: &'static [Api],
    /// 编译进程序的静态资源，由 `GET /plugin/file/…` 提供。
    pub assets: &'static [Asset],
}

impl Manifest {
    /// 只有标识与名称的登记信息，其余字段用结构体更新语法补上。
    #[must_use]
    pub const fn new(id: &'static str, name: &'static str, version: &'static str) -> Self {
        Self {
            id,
            name,
            desc: "",
            icon: "",
            version,
            author: "",
            author_url: "",
            order: 9999,
            auth_level: 1,
            has_page: false,
            has_dashboard: false,
            events: &[],
            commands: &[],
            apis: &[],
            assets: &[],
        }
    }
}

impl Manifest {
    /// 事件总线与 Outbox 用的处理类标识，同 Python 的模块路径加类名。
    pub(crate) fn class_id(id: &str) -> String {
        format!("app.plugins.{}.{id}", id.to_lowercase())
    }

    /// 处理 `event` 的处理器标识。
    #[must_use]
    pub fn handler_ids(&self, event: EventType) -> Vec<String> {
        let class = Self::class_id(self.id);
        let wanted = self.events.iter().filter(|entry| entry.event == event);
        wanted
            .map(|entry| format!("{class}.{}", entry.method))
            .collect()
    }
}

/// 订阅一种广播事件。
#[derive(Debug, Clone, Copy)]
pub struct Subscription {
    /// 事件类型。
    pub event: EventType,
    /// Python 处理方法名。它是处理器标识的一部分：切换前没投完的 Outbox 子投递按这个标识找处理器。
    pub method: &'static str,
}

/// 聊天命令：执行时发布事件，由插件自己的订阅处理。
#[derive(Debug, Clone, Copy)]
pub struct Command {
    /// 命令，以 `/` 开头。
    pub cmd: &'static str,
    /// 说明。
    pub desc: &'static str,
    /// 菜单分类。
    pub category: &'static str,
    /// 发布的事件。
    pub event: EventType,
    /// 事件数据里的 `action`，用来区分是发给谁的。
    pub action: &'static str,
}

/// 插件自己的 HTTP 接口：`GET /api/v1/plugin/<实例标识><path>`，返回 Python `Response` 形状的 JSON。
#[derive(Debug, Clone, Copy)]
pub struct Api {
    /// 路径，以 `/` 开头。
    pub path: &'static str,
    /// 认证方式。
    pub auth: ApiAuth,
}

/// 插件接口的认证方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiAuth {
    /// API 密钥（Python 缺省）。
    ApiKey,
    /// 登录令牌（Python `"auth": "bear"`）。
    Bearer,
    /// 超级管理员的登录令牌，或等同超级管理员的 API 密钥。Python 没有这一档，会改写数据的接口用它，不让普通用户调用。
    Superuser,
}

/// 编译进程序的静态资源。
#[derive(Clone, Copy)]
pub struct Asset {
    /// 相对路径，用 `/` 分隔。
    pub path: &'static str,
    /// 内容，用 `include_bytes!` 写入。
    pub bytes: &'static [u8],
}

impl fmt::Debug for Asset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Asset({}, {} 字节)", self.path, self.bytes.len())
    }
}

/// 按配置构造插件（Python `init_plugin(config)`）；业务依赖由闭包捕获。
pub type Factory = Arc<
    dyn Fn(PluginContext, Map<String, Value>) -> BoxFuture<'static, PluginResult<Arc<dyn Plugin>>>
        + Send
        + Sync,
>;

/// 登记一个内置插件。
#[derive(Clone)]
pub struct Registration {
    /// 静态信息。
    pub manifest: &'static Manifest,
    pub(crate) factory: Factory,
}

impl fmt::Debug for Registration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Registration({})", self.manifest.id)
    }
}

impl Registration {
    /// 登记 `manifest`，`factory` 在加载与每次保存配置后调用。
    pub fn new<F, Fut>(manifest: &'static Manifest, factory: F) -> Self
    where
        F: Fn(PluginContext, Map<String, Value>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PluginResult<Arc<dyn Plugin>>> + Send + 'static,
    {
        Self {
            manifest,
            factory: Arc::new(move |context, config| Box::pin(factory(context, config))),
        }
    }
}
