//! 站点资源辅助进程（计划 D1，工单 #61）：常驻 Python 辅助进程只加载上游闭源站点资源扩展
//! （`sites.cpython-314-<arch>-linux-gnu.so`），扩展导入的 `app.*` 模块由随仓发布的替身包提供，
//! 读配置、站点表与发 HTTP 经 Unix socket 回调本进程（[`HostServices`]）。
//!
//! # 组成
//!
//! - `helper/`：辅助进程入口 `sitebridge_helper.py`、协议 `_sitebridge_rpc.py`、替身包
//!   `app.runtime.config`、`app.runtime.log`、`app.db.site_oper`、`app.db.models.site`、
//!   `app.adapters.network.http`、`app.domain.string`；编译时嵌入二进制（[`HELPER_FILES`]），启动时写到
//!   [`SiteBridgeSettings::helper_dir`]。
//! - [`SiteBridge`]：拉起辅助进程（`python -I`），连接后自检（加载扩展、建 `SitesHelper` 单例、读版本与
//!   索引数），定时心跳；进程退出、连接断开或心跳超时即强杀并按退避重启。对外提供 `SitesHelper` 的
//!   9 个接口：[`SiteBridge::get_indexers`]、[`SiteBridge::get_indexer`]、[`SiteBridge::get_indexsites`]、
//!   [`SiteBridge::get_authsites`]、[`SiteBridge::check_user`]、[`SiteBridge::auth_level`]、
//!   [`SiteBridge::auth_version`]、[`SiteBridge::indexer_version`]、[`SiteBridge::check`]。
//! - [`HostServices`]：替身回调的宿主能力；[`settings_value`] 与 [`send_with_mp_http`] 是配置与 HTTP 的
//!   现成实现，站点仓储（`SiteOper`）在 #60 合并后由组装方接入。
//!
//! # 扩展对替身的调用（2026-12-21 用真资源包 auth 3.0.11、sites 3.0.42 在一次性环境确认）
//!
//! 见 `docs/sitebridge-calls.md`。要点：导入时探测 `settings._runtime_defaults`（缺失即可）；
//! `SitesHelper()` 读 `SiteOper().list_active()` 的流控三项与域名、`settings.VERSION_FLAG`/
//! `RESOURCE_VERSION_FLAG`，对每个站点调 `StringUtils.get_url_domain`；`check_user` 读
//! `settings.AUTH_SITE`、`SITE_USER_AGENT`、`USER_AGENT`，`SiteOper().get_by_domain`，用
//! `RequestUtils(...).post_res(..., raise_exception=True)` 请求认证接口；`AUTH_SITE` 模式的认证参数直接读
//! 进程环境变量（`站点_字段`），所以辅助进程继承本进程的环境。
//!
//! # 与 Python 版的差异
//!
//! - 扩展跑在独立进程里，Python 版在主进程内加载；调用多一次本地 socket 往返。
//! - 辅助进程只装扩展需要的库：`pycryptodome`、`cryptography`、`requests`、`ruamel.yaml`。
//! - HTTP 由本进程的 `mp-http` 发送：`Accept-Encoding`、连接复用、代理 TLS 1.2 回退等按 `mp-http` 的规则；
//!   未传代理时不读环境变量代理。
//! - 辅助进程只加载资源包，不产生子进程，停止时只清理它自己；浏览器仿真（[`browser`]，工单 #70）另起工作进程，
//!   由任务池清理整棵进程树。

mod adapters;
mod bridge;
pub mod browser;
mod conn;
mod error;
mod helper_files;
mod host;
mod proctree;

pub use adapters::{send_with_mp_http, settings_value};
pub use bridge::{BridgeState, PROTOCOL_VERSION, SelfCheck, SiteBridge, SiteBridgeSettings};
pub use error::BridgeError;
pub use helper_files::{BROWSER_ENTRY, HELPER_ENTRY, HELPER_FILES, install_helper};
pub use host::{
    BoxFuture, HelperLogLevel, HostError, HostErrorKind, HostServices, HttpRequest, HttpResponse,
    SiteOperReply,
};
