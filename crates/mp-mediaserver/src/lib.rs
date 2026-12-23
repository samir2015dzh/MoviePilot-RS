//! MoviePilot 媒体服务器客户端。目前包含 Emby（工单 #38），见 [`emby`]。
//!
//! 分两层，与 Python 版一一对应：
//!
//! 1. [`emby::Emby`]：`app/modules/emby/emby.py` 的客户端（返回值约定照搬：失败时 `false`/`None`/空集合并
//!    记日志；Python 不在 `try` 内的异常以 [`pyval::PyErr`] 返回）；
//! 2. [`emby::EmbyModule`]：`app/modules/emby/__init__.py` 与媒体服务器基类，按系统配置 `MediaServers` 建实例、
//!    路由默认实例、判断媒体是否存在、辅助用户认证。
//!
//! 行为对照 `contracts/emby/`（由 `scripts/export_emby_contract.py` 驱动 Python 真实代码访问本地模拟 Emby
//! 录制）逐请求回放：方法、路径、查询串、四个关键请求头与请求体逐字节一致，返回值一致。
//!
//! # 与 Python 版的对应
//!
//! | Python | Rust |
//! |---|---|
//! | `Emby(**config, sync_libraries=...)` | [`emby::Emby::new`]（失败为 [`emby::InitError`]） |
//! | `Emby.user`/`folders`/`serverid` 属性 | [`emby::Emby::user`]/[`emby::Emby::folders`]/[`emby::Emby::serverid`] |
//! | `is_inactive`、`reconnect`、`get_user`、`authenticate`、`get_server_id`、`get_user_count`、`get_medias_count` | 同名方法 |
//! | `get_emby_folders`、`get_emby_virtual_folders`、`get_librarys`、`get_user_library_folders`、`get_items_count` | 同名方法 |
//! | `get_movies`、`get_tv_episodes`、`get_season_episode_ids`、`get_iteminfo` | 同名方法（`year` 为 [`StrOrInt`]） |
//! | `get_items`（生成器） | [`emby::Emby::get_items`] 返回惰性游标 [`emby::ItemsCursor`] |
//! | `get_resume`、`get_latest`、`get_remote_image_by_id`、`generate_external_image_link`、`get_backdrop_url` | 同名方法 |
//! | `refresh_root_library`、`refresh_library_by_items` | 同名方法（参数为 [`RefreshMediaItem`]） |
//! | `get_webhook_message` | [`emby::Emby::get_webhook_message`]，结果为 [`WebhookEventInfo`] |
//! | `get_data`、`post_data`（`requests.Response`） | 同名方法（[`mp_http::Response`]） |
//! | （没有对应方法，插件自己拼地址） | [`emby::Emby::raw_items`]、[`emby::Emby::raw_episodes`]、[`emby::Emby::raw_item`]、[`emby::Emby::update_item`]、[`emby::Emby::upload_primary_image`]，见 [`emby::edit`] |
//! | `_get_series_identity`、`__get_emby_series_id_by_name`、`__get_emby_library_id_by_item` 等私有方法 | 客户端内部 |
//! | `format_emby_item`、`emby_query_params`、`emby_episode_numbers`、`emby_latest_watch_state` | [`emby::convert`] |
//! | `read_emby_query_items`、`iter_emby_items`、`_read_emby_item_page` | 客户端内部（[`emby::ItemsCursor`]） |
//! | `MediaServerIdentityHelper`、`resolve_media_identity` | [`identity`] |
//! | `MediaServerConf`、`ServiceConfigHelper.get_configs`、`UrlUtils.standardize_base_url` | [`config`] |
//! | `RequestUtils`（`get_res`/`post_res`） | [`http`] |
//! | `MediaServerItem`、`MediaServerLibrary`、`MediaServerPlayItem`、`MediaServerSeasonInfo`、`Statistic`、`ExistMediaInfo`、`RefreshMediaItem`、`WebhookEventInfo`、`MediaServerQueryOptions`、`MediaServerField`、`MediaSource`、`MediaType` | [`model`] |
//! | `EmbyModule.init_module`/`get_instance`/`test`/`scheduler_job`/`webhook_parser`/`media_statistic`/`mediaserver_*` | [`emby::EmbyModule`] 同名方法 |
//! | `_MediaServerModuleBase.media_exists`/`user_authenticate`、`MediaServerQueryError` | [`emby::EmbyModule::media_exists`]（识别信息为 [`emby::ExistsQuery`]）、[`emby::EmbyModule::user_authenticate`]、[`emby::MediaServerQueryError`] |
//! | `eventmanager.send_event(ChainEventType.AuthIntercept, ...)` | [`emby::ModuleDeps::auth_intercept`] |
//! | `get_runtime_setting('SUPERUSER')` | [`emby::ModuleDeps::superuser`] |
//!
//! # 接入
//!
//! [`emby::ModuleDeps::config_reader`] 返回系统配置 `MediaServers` 的原始 JSON；
//! [`emby::EmbyModule::init_module`] 按 `type == "emby"` 且启用的条目建实例，默认实例为其中第一个。
//! `scheduler_job` 需由调度器每 10 分钟调用一次（与 Python 一致）。装配、条目同步与业务接口见 `mp-library`
//! 与 `mp-api`（#76）。
//!
//! # 「查询失败」与「未找到」
//!
//! 与 Python 完全一致地区分（契约里两类场景都有录制）：
//!
//! - [`emby::Emby::get_tv_episodes`]：`(None, None)` 为查询失败（无响应、非 200、条目结构无效、身份查询失败），
//!   `(None, Some(空))` 为确认未找到或身份冲突，`(Some(id), Some(空))` 为剧集存在但没有分集；
//! - [`emby::Emby::get_movies`]：服务端无候选或查询失败为 `None`，候选全部被过滤为空列表；
//! - [`emby::EmbyModule::media_exists`]：剧集查询失败的服务器不视为缺失，`raise_on_query_failure` 时返回
//!   [`emby::MediaServerQueryError`]；`mediaserver_tv_episodes` 与 Python 一样把失败压平为空列表。
//!
//! # 与 Python 版的有意差异
//!
//! - HTTP 栈：走 `mp-http`（reqwest，rustls/ring）。不发送 `python-urllib3/x.y` User-Agent；Accept、
//!   Accept-Encoding 由 reqwest 决定；`mp-http` 对 GET/HEAD 的失效连接重放一次。重定向由 [`http`] 按
//!   requests 规则手动跟随。契约只比对 `Host`、`Content-Type`、`Content-Length`、`X-Emby-Authorization`。
//!   代理环境变量是否生效由 [`emby::ClientDeps::trust_env`] 决定（默认读取，与 requests 一致）。
//! - JSON：`NaN`/`Infinity` 与超出 `i64`/`u64`/`f64` 的数值无法解析，记为解析错误（Python 能解析）。
//! - 日期：`LastPlayedDate` 按 `datetime.fromisoformat` 的常用子集解析（日期、时间、小数秒、`Z`/偏移），
//!   ISO 周日期等少见格式视为无效（条目转换失败，与 Python 遇到无效日期相同）。
//! - 剧集季号：Python 以原始值作字典键；这里只接受整数（含 `bool` 与整值浮点），文本或非整值浮点的季号
//!   记警告后跳过该分集（Python 会以该值为键保留，随后 `ExistMediaInfo` 校验时再转换或失败）。
//! - 动态类型边界：`apikey` 不是文本时用 `str()` 转文本；用户数量为布尔值时按 1/0 返回（Python 原样返回
//!   `True`/`False`）；`AuthCredentials` 只保留 Emby 用到的字段，不做 pydantic 的认证类型校验。
//! - `MediaSource` 只含内置来源，插件注册的来源不可识别（按无身份处理）。
//! - `get_items` 的游标保留 Python 生成器的惰性：每取完一页才请求下一页，读取失败时产出一次错误后结束。

pub mod config;
pub mod emby;
pub mod http;
pub mod identity;
pub mod model;
pub mod pyval;

pub use config::{MediaServerConf, parse_mediaserver_configs, standardize_base_url};
pub use model::{
    ExistMediaInfo, MediaServerField, MediaServerItem, MediaServerItemUserState,
    MediaServerLibrary, MediaServerPlayItem, MediaServerQueryOptions, MediaServerSeasonInfo,
    MediaSource, MediaType, RefreshMediaItem, SeasonEpisodes, Statistic, StrOrInt, StrOrList,
    WebhookEventInfo,
};
