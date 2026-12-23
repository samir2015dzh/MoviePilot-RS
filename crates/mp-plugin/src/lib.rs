//! 内置插件框架（工单 #98）：插件编译进程序，沿用 Python 版的标识、配置与数据，网页不用改。
//!
//! | 模块 | 内容 |
//! | --- | --- |
//! | [`manifest`]、[`plugin`] | 登记信息与插件要实现的 [`Plugin`] |
//! | [`context`] | 插件能用的能力：配置、数据、通知、事件、延迟任务 |
//! | [`runtime`] | 加载、重载、启停、重置、停机；登记定时服务、事件处理器与命令 |
//! | [`view`]、[`data`]、[`loglevel`] | 列表、表单、数据页、仪表盘、插件数据与日志等级的接口内容 |
//! | [`store`]、[`admission`] | 数据表读写；同一时刻只做一个变更 |
//!
//! 接口在 `mp-api` 的 `routes/plugin.rs`，登记表与宿主能力在 `moviepilot` 的 `plugins.rs`。
//!
//! # 哪些插件会运行
//!
//! 编译进来的插件默认停用。本体要同时满足：标识在原来的已安装清单（`UserInstalledPlugins`）里、`plugininstance` 里
//! 这一行启用、站点认证等级足够；分身看自己那一行是否启用，且源插件已安装。没装过的内置插件只出现在“全部”“市场”列表
//! 里，不运行，程序不会替所有者打开。安装接口不移植；所有者用 `POST /plugin/instance/{id}/enabled` 启用没装过的内置插件，
//! 即记入已安装清单。加载之后，插件自己配置里的开关（[`Plugin::enabled`]）再决定定时服务、命令与事件是否生效。
//!
//! # 新增一个内置插件
//!
//! 1. 建 crate（或模块），依赖本 crate。写一个 `static` [`Manifest`]：`id`、名称、描述、图标、版本、作者、`order`、
//!    `auth_level` 照抄原插件的 `plugin_*` 属性；`id` 区分大小写，配置、数据、日志、路由都用它。用到的事件、命令、
//!    接口写进对应字段，没用到的不写。
//! 2. 定义一个结构体，放 [`PluginContext`]、解析好的配置和业务依赖；实现 [`Plugin`] 的 `enabled`、`form`，再实现登记过的
//!    `page`、`dashboard`、`services`、`run_service`、`on_event`、`call_api`。保存配置会构造新对象，配置直接放字段里，不加锁。
//! 3. 写构造函数 `async fn create(依赖, ctx, config) -> PluginResult<Arc<dyn Plugin>>`，对应 `init_plugin`。这里只解析配置、
//!    读数据，不联网。Python 版能接受的旧配置都要能构造：写错的单项（如 cron 表达式）记日志并跳过；返回错误会让插件在启动时
//!    加载失败，连设置页都打不开，只用于确实没法构造的情况。错误文字给用户看，不能带凭据。
//! 4. “立即运行一次”：在构造函数里用 [`PluginContext::later`] 排一个延迟任务，再用 [`PluginContext::save_config`] 把开关写回
//!    `false`。
//! 5. 旧数据不用迁移：[`PluginContext::config`]、[`PluginContext::data`] 读的就是 Python 写下的内容，注意 Python 可能存了字符串
//!    形式的数字与开关。数据要与别的表一起改时用 [`PluginContext::data_in`]、[`PluginContext::save_data_in`]，放在同一个事务里。
//! 6. 在 `crates/moviepilot/src/plugins/` 里加一个文件，由 `plugins.rs` 的 `registrations` 收进登记表（[`Registration::new`]），业务依赖由闭包捕获。登记次序就是同一事件
//!    的处理次序。
//! 7. 日志直接用 `tracing`：框架执行的代码都带插件标识，写进 `logs/plugins/<标识小写>.log`，等级按实例生效。自己
//!    `tokio::spawn` 的任务没有这个标识，也不受停用控制，一律改用 [`PluginContext::later`]。
//! 8. 长任务在步骤之间看 [`PluginContext::is_stopping`]；停用时先发停止信号，5 秒后取消。
//! 9. 测试：参照 `tests/support/host.rs` 的替身宿主，用一次性数据库建 [`PluginRuntime`]，经 `form`、`run_service`、事件与
//!    `call_api` 验证；与 Python 对拍的导出方法见 `scripts/export_plugin_contract.py`。
//!
//! 完整的小例子见 `tests/support/doubles.rs`。
//!
//! # 触发点
//!
//! 按 9 个插件的源码逐个核对，框架只接真正用到的：
//!
//! | 工单 | 插件 | 广播事件 | 定时服务 | 命令 | 延迟任务 | 数据页 | 仪表盘 | 自带接口 | 插件数据 | 通知 |
//! | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
//! | #99 | `DownloadSiteTag` | `DownloadAdded` | 两个，间隔或 cron | | 有 | | | | `MediaTitleCacheV2` | |
//! | #100 | `SubscribeGroup` | `SubscribeAdded`、`DownloadAdded` | | | | 有 | | | `history`、`history_handle` | |
//! | #101 | `RemoteIdentifiers` | | 一个，cron | | 有 | | | | `SyncedIdentifiers`（原插件不存） | |
//! | #101 | `USyncIdentifiers` | `SubscribeAdded`、`SubscribeDeleted`、`SubscribeComplete`、`SubscribeModified` | | | 有 | | | | `FullIdentifiers`、`HandwrittenIdentifiers`（原插件没有后者） | |
//! | #102 | `DownloaderHelper` | `DownloadAdded`、`DownloadFileDeleted`、`DownloadDeleted` | 一个，cron | | 有 | | 多个 | | | 有，另有系统消息 |
//! | #103 | `EpisodeGroupMeta` | `TransferComplete` | | | 有 | 有 | | 两个，超级管理员（原插件是登录令牌） | 按媒体存取、遍历 | 有，另有系统消息 |
//! | #104 | `SiteStatistic` | `SiteRefreshed` | | | 有 | 有 | 一个 | 一个，API 密钥 | `last_notify` | 有 |
//! | #105 | `AutoSignIn` | `PluginAction`、`SiteDeleted` | 间隔、cron 或随机时刻 | `/site_signin` | 有 | 有 | | 一个，API 密钥 | 签到与登录的历史、`random_schedule` | 有 |
//! | #105 | `SiteRefresh` | `PluginAction` | | | | | | | `login_guard`（原插件不存） | 有 |
//!
//! `AutoSignIn` 还发布 `PluginAction`（[`PluginContext::emit`]），并读另一个插件的配置（[`PluginContext::config_of`]），`DownloaderHelper` 读 #99 的配置。广播事件按登记次序交给
//! 启用的插件，一个失败不影响其他插件；经 Outbox 投递的（下载、整理、订阅）失败后重试，插件要能重复处理同一事件。
//! 子投递按登记信息自动派发，不用另外登记，规则见 `moviepilot` 的 `event_delivery`。
//!
//! 没有接的，9 个插件都不用：
//!
//! - 链式事件与模块劫持（`get_module`、`get_actions`）：插件不能拦截或替换主流程，主流程也不必等待插件。
//! - 智能体工具（`get_agent_tools`）、远程组件与侧栏（`get_render_mode` 的 `vue`、`get_sidebar_nav`）：对应接口恒为空列表。
//! - 接管用户消息与按钮回调（`UserMessage`、`MessageAction`）、插件自有数据库与数据目录。
//! - `GET` 以外的自带接口。
//!
//! 后来的插件确实要用时再补，不预留。
//!
//! # 与 Python 有意不同
//!
//! 安全：
//!
//! - 静态资源只能取登记在 [`Manifest::assets`] 里的文件，不读文件系统。Python 会把插件目录里的任何文件（包括源码）交给登录用户，
//!   报错还带服务器上的绝对路径。
//! - 停用立即关闭定时服务、命令与自带接口。Python 要等重载或重启，停用后接口仍能调用；重载清掉之后再启用，也要再重载一次才会登记回来。
//! - 崩溃信息可能带着插件正在处理的内容，不写进日志与应答。
//!
//! 可靠性：
//!
//! - 保存配置时先构造新对象再替换；构造失败时原来的继续运行，接口说明原因。Python 会留下初始化到一半的插件并回 500。
//! - 初始化最多 2 分钟；停用时等在途任务 5 秒，再取消；释放资源最多 10 秒。Python 没有上限。
//! - 启用了却加载失败的插件，保存新配置时再加载一次；Python 要手动重载。
//! - 认证等级变化时只加载或停下受影响的插件，Python 重新加载全部。
//!
//! 其他：
//!
//! - 停用的插件也能查看与修改配置，Python 此时返回空配置、拒绝保存。
//! - 等级不够或停用的插件仍显示名称、图标与版本；内置插件没有安装来源，`source_binding_status` 恒为 `bound`。
//! - 与内置命令重名时以内置命令为准。
//! - 旧版 `systemconfig` 里 `plugin.<标识>` 的配置不再合并：Python 的数据库迁移已经搬进 `plugininstance`。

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
