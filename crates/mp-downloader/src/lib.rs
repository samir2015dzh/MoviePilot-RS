//! MoviePilot 下载器客户端。目前包含 qBittorrent（工单 #37），见 [`qbittorrent`]。
//!
//! 分三层，与 Python 版一一对应：
//!
//! 1. [`qbittorrent::QbApi`]：`qbittorrent-api` 2026.6.0（requests 2.34.2）中 MoviePilot 用到的 Web API；
//! 2. [`qbittorrent::Qbittorrent`]：`app/modules/qbittorrent/qbittorrent.py` 的封装（返回值约定照搬：失败时
//!    `false`/`None`/空列表并记日志）；
//! 3. [`qbittorrent::QbittorrentModule`]：`app/modules/qbittorrent/__init__.py` 与下载器基类，按系统配置
//!    `Downloaders` 建实例、路由默认下载器、把任务投影为 [`DownloaderTorrent`] 等统一模型。
//!
//! 行为对照 `contracts/qbittorrent/`（由 `scripts/export_qbittorrent_contract.py` 驱动 Python 真实代码访问本地
//! 模拟 `WebUI` 录制）逐请求回放：方法、路径、五个关键请求头与请求体逐字节一致，结果与等待秒数一致。
//!
//! # 与 Python 版的对应
//!
//! | Python | Rust |
//! |---|---|
//! | `qbittorrentapi.Client(host, port, username, password, EXTRA_HEADERS, REQUESTS_ARGS.timeout=(3, 60))` | [`qbittorrent::ApiOptions`] + [`qbittorrent::QbApi::new`] |
//! | `Client._request_manager`/`_auth_request`/`_initialize_context`/`QbittorrentURL.build_base_url` | `QbApi` 内部（见 [`qbittorrent::api`] 文档） |
//! | `auth_log_in`、`app_version`、`app_web_api_version`、`app_preferences`、`app_set_preferences`、`app_cookies`、`app_set_cookies` | 同名方法 |
//! | `torrents_info`/`torrents_add`/`torrents_start`(`resume`)/`torrents_stop`(`pause`)/`torrents_delete`/`torrents_recheck`/`torrents_files`/`torrents_file_priority`/`torrents_trackers`/`torrents_add_trackers`/`torrents_set_location`/`torrents_rename_folder`/`torrents_set_category`/`torrents_create_category`/`torrents_tags`/`torrents_add_tags`/`torrents_remove_tags`/`torrents_delete_tags`/`torrents_set_force_start`/`torrents_set_upload_limit`/`torrents_set_download_limit`/`torrents_set_share_limits`、`sync_maindata` | 同名方法；参数见 [`qbittorrent::TorrentsAddParams`]、[`qbittorrent::TorrentsInfoQuery`] |
//! | `transfer_info`/`transfer_download_limit`/`transfer_upload_limit`/`transfer_set_download_limit`/`transfer_set_upload_limit` | 同名方法 |
//! | `APIError` 及子类（`LoginFailed`、`Forbidden403Error`、`APIConnectionError` 等）、`InvalidVersion` | [`qbittorrent::ApiError`]（`class_name()` 给出 Python 类名）、[`qbittorrent::InvalidVersion`] |
//! | `packaging.version.Version` | [`qbittorrent::ApiVersion`] |
//! | `Qbittorrent(**config)` | [`qbittorrent::Qbittorrent::new`]（失败为 [`qbittorrent::InitError`]） |
//! | `Qbittorrent.add_torrent(content, is_paused, download_dir, tag, category, cookie, **kwargs)` | [`qbittorrent::Qbittorrent::add_torrent`] + [`qbittorrent::AddTorrent`] |
//! | 其余 `Qbittorrent` 方法（`get_torrents`、`get_completed_torrents`、`delete_torrents_tag`、`get_torrent_id_by_tag`、`get_files`、`set_files`、`change_torrent` …） | 同名方法；`ids`/`tags` 的 `str | list[str]` 为 [`qbittorrent::TextOrList`] |
//! | `Qbittorrent.__build_site_cookies`、`__normalize_cookie`、`__cookie_key`、`http.cookies.SimpleCookie` | [`qbittorrent::cookie`] |
//! | `Qbittorrent.__parse_add_torrent_response` | [`qbittorrent::parse_add_torrent_response`] |
//! | `QbittorrentModule.init_module`/`get_instance`/`get_config`/`test`/`scheduler_job` | [`qbittorrent::QbittorrentModule`] 同名方法 |
//! | `QbittorrentModule.list_torrents`/`transfer_completed`/`remove_torrents`/`set_torrents_tag`/`update_torrent`/`get_torrent_trackers`/`start_torrents`/`stop_torrents`/`torrent_files`/`downloader_info` | 同名方法；`update_torrent` 参数为 [`qbittorrent::UpdateTorrent`] |
//! | `_DownloaderBase.normalize_path`/`normalize_return_path`/`__replace_path_prefix` | [`config::normalize_path`]/[`config::normalize_return_path`]、[`pypath::replace_path_prefix`] |
//! | `_DownloaderModuleBase._existing_task_files`/`_admit_transfer_torrent`/`_content_relative_paths`/`_normalize_query_status` | [`qbittorrent::QbittorrentModule::existing_task_files`]、模块内部、[`qbittorrent::module::content_relative_paths`]、[`TorrentQueryStatus::normalize`] |
//! | `QbittorrentModule.download`、`_finish_added_task`、`_select_download_files`、`confirm_pending_download`、`_accept_existing_task` 等提交编排 | [`qbittorrent::QbittorrentModule::download`]（参数 [`qbittorrent::SubmitRequest`]）、[`qbittorrent::QbittorrentModule::confirm_pending_download`]（参数 [`qbittorrent::PendingCheckRequest`]）；结果 [`DownloadResult`]、[`PendingDownloadCheckResult`] |
//! | `schemas.DownloaderConf`、`DownloaderTorrent`、`DownloaderFile`、`DownloaderInfo`、`TorrentQueryStatus`、`DownloadTaskState` | [`DownloaderConf`]、[`DownloaderTorrent`]、[`DownloaderFile`]、[`DownloaderInfo`]、[`TorrentQueryStatus`]、[`DownloadTaskState`] |
//! | `foundation.url.parse_address` | [`config::parse_address`] |
//! | `StringUtils.format_compact_size`/`format_duration` | [`pyfmt::format_compact_size`]/[`pyfmt::format_duration`] |
//! | `time.sleep`（库内重试与封装内轮询） | [`Sleeper`]（默认 [`TokioSleeper`]，测试可记录） |
//!
//! # 接入
//!
//! [`qbittorrent::ModuleDeps::config_reader`] 返回系统配置 `Downloaders` 的原始 JSON（Python 从
//! `SystemConfigOper` 缓存读取；Rust 侧可用 `mp_api::store::system_config` 读库后放入缓存）。
//! [`qbittorrent::QbittorrentModule::init_module`] 按 `type == "qbittorrent"` 且启用的条目建实例，默认下载器
//! 每次从读取器实时解析（所有类型的已启用配置中第一个标记默认的，否则第一个已启用的）。
//! `scheduler_job` 需由调度器每 10 分钟调用一次（与 Python 一致）。
//!
//! # 与 Python 版的有意差异
//!
//! - HTTP 栈：走 `mp-http`（reqwest，rustls/ring）。不发送 `python-requests/x.y` User-Agent；Accept、
//!   Accept-Encoding 由 reqwest 决定；带关联 ID 时附加 `X-Request-ID`；`mp-http` 对 GET/HEAD 的失效连接
//!   重放一次。契约只比对 `Host`、`Authorization`、`Cookie`、`Content-Type`、`Content-Length`。
//! - 会话重建（`_initialize_context`）丢弃 Cookie 罐与客户端，但连接池按 `mp-http` 规则在进程内共享。
//!   为此 `mp-http` 新增 `ClientOptions::connect_timeout`，对应 requests 的 `timeout=(3, 60)`。
//! - `QBITTORRENTAPI_*` 环境变量（如 `QBITTORRENTAPI_DO_NOT_VERIFY_WEBUI_CERTIFICATE`）不读取；证书用系统信任库校验（requests 用 certifi 证书包）。
//!   代理环境变量是否生效由 [`qbittorrent::ClientDeps::trust_env`] 决定（默认读取，与 requests 一致）。
//! - 未写协议时的 HTTPS 探测：requests 以 `SSLError` 判断，这里以错误文本含 `tls`/`ssl`/`certificate` 判断。
//! - 响应文本：没有声明字符集时按 UTF-8 解码（requests 对 `text/*` 默认 ISO-8859-1，其余用编码探测）；
//!   qBittorrent 的文本应答都是 ASCII 或带 `charset=UTF-8`。
//! - JSON：`NaN`/`Infinity` 与超出 `i64`/`u64`/`f64` 的数值无法解析，记为解析错误（Python 能解析）；
//!   顶层既不是对象也不是数组时按库的转换规则处理到能表达的程度。
//! - 版本号只支持纪元与点分数字段（qBittorrent 只返回这种），预发布/后发布/本地段视为无效版本（Python 接受）。
//! - Python 的整数转换接受全角等 Unicode 数字，这里只接受 ASCII 数字；`.lower()`/`.strip()` 按 Rust 的
//!   Unicode 规则，个别特殊字符的大小写映射可能不同。
//! - 动态类型边界：`hash`、`tags`、链接等非文本值用 `str()` 规则转文本；任务进度或剩余量不是数值时按
//!   「未完成」处理（Python 抛 `TypeError` 并被外层吞掉，结果相同）；`DownloaderFile` 字段无法转换时为
//!   `None`（Python 抛 `ValidationError`）；Cookie 去重的键比较只近似 Python 的数值相等（`1 == 1.0 == True`）。
//! - 模块 `remove_torrents` 的 `delete_file` 为必填 `bool`（Python 默认 `True`，可传 `None`）。
//! - 下载编排（工单 #55，[`qbittorrent::download`]）的差异：
//!   - 种子名不是文本或整数（畸形种子）时，失败提示里的种子名记为 `None`（Python 为该值的 `str()`）；
//!   - 按哈希查询任务时哈希按字典序传给下载器（Python 由 `frozenset` 转列表，顺序随进程变化）；
//!   - 文件索引不是非负整数的文件不参与选集与受理（qBittorrent 的索引都是非负整数）；
//!   - 读取内容布局失败、种子结构异常无法读取名称时返回 `None`（Python 抛出，由模块调度器记录后同样得到 `None`）；
//!   - 本地种子路径不存在且调用方没有提供种子缓存时按未命中处理。

pub mod config;
pub mod model;
pub mod pyfmt;
pub mod pypath;
pub mod pyurl;
pub mod qbittorrent;
pub mod sleep;

pub use config::{DownloaderConf, normalize_path, normalize_return_path, parse_downloader_configs};
pub use model::{
    DownloadResult, DownloadTaskState, DownloaderFile, DownloaderInfo, DownloaderTorrent,
    PendingDownloadCheckResult, PendingDownloadCheckStatus, TorrentQueryStatus,
};
pub use sleep::{Sleeper, TokioSleeper};
