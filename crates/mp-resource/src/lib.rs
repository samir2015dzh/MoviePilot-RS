//! 站点资源包更新、用户站点认证与站点目录（工单 #63）。
//!
//! - [`fetch`]：资源包清单检查与下载（Python `app/adapters/system/resource.py`）；
//! - [`update`]：后台检查、下载、待安装状态与安装（`app/adapters/system/update.py`），安装前先用暂存副本试运行
//!   辅助进程自检，失败不替换旧版；
//! - [`auth`]：认证参数规范化（`app/application/site/auth.py`）；
//! - [`service`]：组装辅助进程（`mp-sitebridge`）、认证等级缓存、定时任务 `user_auth` 与 `system_update_check`；
//! - [`host`]：辅助进程替身回调的宿主实现（读配置、站点表、发 HTTP）。

pub mod auth;
pub mod fetch;
pub mod host;
pub mod service;
pub mod transport;
pub mod update;
pub mod version;

pub use fetch::{ResourceConfig, ResourceError, ResourceFetcher, ResourcePlatform};
pub use service::SiteResources;
pub use update::UpdateManager;
