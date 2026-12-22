//! 内置插件框架（工单 #98）：插件编译进程序，沿用 Python 版的标识、配置与数据，网页不用改。

pub mod admission;
pub mod context;
pub mod data;
pub mod loglevel;
pub mod manifest;
pub mod plugin;
pub mod runtime;
mod scope;
pub mod store;
pub mod view;

pub use context::{Host, PluginContext};
pub use manifest::{Api, ApiAuth, Asset, Command, Manifest, Registration, Subscription};
pub use plugin::{
    ApiReply, ApiRequest, Dashboard, DashboardMeta, Form, Plugin, PluginError, PluginResult,
    Service, ServiceTrigger,
};
pub use runtime::{ActiveCommand, ChangeError, PluginRuntime, RuntimeParts, Status};
pub use store::PluginStore;
