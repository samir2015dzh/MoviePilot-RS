//! 索引器模块与站点访问（工单 #67；Python `app/modules/indexer/__init__.py`、`download.py`、`spider/ttg.py`，
//! `app/startup/composition/site.py`，`app/chain/site.py` 的连接测试与 `app/chain/download/submission.py` 的换票、
//! 签名地址刷新）。
//!
//! - [`module`]：[`SiteAccess`]，单站搜索与浏览（准入检查、站点限流、请求、失败分类、站点统计、结果补全）、
//!   单页容量、检查点恢复、专站连接检测。
//! - [`adapter`]：专站爬虫接口与注册表，`HDWing`（通用页面加促销补全）；名称已知但没有登记的站点搜索明确失败，
//!   不会误走通用页面解析。
//! - [`spider`]：API 型专站爬虫（工单 #64、#65；Python `app/modules/indexer/spider/`）。
//! - [`connection`]：站点连接测试（专站检测优先，其余检查网页与登录状态），以及用 `FlareSolverr` 打开页面的端口。
//! - [`flaresolverr`]、[`ocr`]：用 `FlareSolverr` 打开页面，以及验证码识别（工单 #70）。内置浏览器与用账号密码登录取
//!   Cookie 已去掉（#118）。
//! - [`protocol`]：下载协议规则（路径种子 ID、资源身份、短时签名、换票响应、站点加密载荷），并实现
//!   `mp-torrent` 的 `SiteProtocol`、`ResourceIdentity`。
//! - [`indirect`]、[`refresh`]：`mp-torrent` 的换票端口与签名地址刷新端口。
//! - [`http`]：站点 HTTP 端口与基于 `mp-http` 的实现；逐跳重定向，跨来源时清除凭据。
//! - [`userdata`]：站点用户数据解析（工单 #68；Python `app/modules/indexer/parser/`）。
//! - [`site_data`]：刷新用户数据并入库、通知未读消息与低分享率、缓存站点图标（工单 #68）。
//! - [`page`]：登录状态、挑战页与地址规则。

pub mod adapter;
pub mod connection;
pub mod flaresolverr;
pub mod http;
pub mod indirect;
pub mod module;
pub mod ocr;
pub mod page;
pub mod protocol;
pub mod refresh;
pub mod site_data;
pub mod spider;
mod time;
pub mod userdata;
mod value;

pub use adapter::{AdapterRegistry, AdapterSearch, SearchArguments, SearchFailure, SiteAdapter};
pub use connection::{SiteBrowser, UnavailableBrowser};
pub use flaresolverr::{FlareSolverr, SolverSettings};
pub use http::{HttpError, HttpSite, SiteBody, SiteHttp, SiteRequest, SiteResponse};
pub use module::{AccessDeps, AccessSettings, SearchOutcome, SearchReport, SiteAccess};
pub use site_data::{RefreshHost, SiteData, SiteMessage, SiteNotifier};
pub use time::ParsedTime;
