//! 媒体服务器接入（工单 #76；Python `app/chain/mediaserver.py`、`app/application/mediaserver.py` 与本地媒体库检查）。
//!
//! | 模块 | Python |
//! |---|---|
//! | [`runtime`] | `MediaServers` 配置（`MediaServerHelper.get_configs`）与 Emby 模块的装配、重载、巡检 |
//! | [`chain`] | `MediaServerChain` 的查询（图片地址带代理签名） |
//! | [`sync`] | `MediaServerChain.sync` 与按服务器登记的周期任务参数（`_build_mediaserver_sync_schedules`） |
//! | [`store`] | `mediaserveritem` 表的写端（`TransactionalMediaServerRepository`） |
//! | [`existence`] | [`mp_download::existence::ExistenceSource`] 的生产实现：先查 Emby，再查本地媒体库 |
//! | [`sign`] | `SecurityUtils.sign_url` |
//!
//! `/mediaserver` 接口在 `mp-api`，定时任务与配置热重载在 `moviepilot`。行为对照 `contracts/mediaserver/`。
//!
//! # 与 Python 的差异
//!
//! - 媒体服务器只有 Emby；其他类型的配置仍算作已启用（保留其缓存条目），但没有模块应答，查询一律没有结果。
//! - 本地媒体库只查本地存储，网盘存储尚未移植，按不存在处理。
//! - 列举目录按“目录在前、同类按路径字节序”排序（Python 取决于文件系统的枚举顺序）。
//! - 插件提供的媒体服务器与查询拦截尚未移植。

pub mod chain;
pub mod existence;
pub mod runtime;
pub mod sign;
pub mod store;
pub mod sync;

pub use chain::MediaServerChain;
pub use existence::{IdentityRecognizer, LibraryExistence, LocalLibrary};
pub use runtime::{MediaServerRuntime, service_configs};
pub use store::MediaServerItemStore;
pub use sync::{LibrarySync, SyncError, SyncHost, sync_schedules};
