//! 种子获取与解析（P5 工单 #53）。
//!
//! 对应 Python 参照：
//! - `app/application/torrent/download.py` 的 `TorrentHelper.download_torrent`：磁力识别、HTTP 下载与重定向、
//!   瞬时失败重试、限流响应识别、首次下载确认页解析与提交、`torrents` 区域文件缓存、无效地址记忆
//!   （[`helper`]、[`cache`]、[`confirmation`]、[`ratelimit`]、[`transport`]）；
//! - `app/chain/download/submission.py` 的 `_DownloadResourceOwner`：同来源站点 Cookie/UA 补齐（只读 `site` 表）、
//!   换票缓存与签名地址刷新（[`resource`]）；
//! - `app/domain/torrent.py` 的纯函数：种子解析与 `download_hashes`（[`parse`]、[`bencode`]）、资源身份
//!   （[`identity`]）、选集与已有任务决策（[`domain`]）。
//!
//! 换票、站点限流与签名地址刷新只留端口（[`resource::IndirectDownloadResolver`]、[`helper::SiteThrottle`]、
//! [`resource::SignedTorrentRefresher`]），默认「不可用」，随 P6 接入。
//!
//! 与 Python 已知差异（契约回放覆盖的路径行为一致）：
//! - HTML 由 html5ever 解析而非 lxml，严重畸形页面（如表单嵌套）的树形可能不同；
//! - bencode 解析限制嵌套深度 512，超过按损坏处理；文件名必须是 UTF-8；
//! - 限流秒数只接受 ASCII 数字，JSON 只按 UTF-8 解码；
//! - 缓存读写失败记日志后按未命中处理（Python 直接抛出）；
//! - 传输层无法区分 TLS 失败，归入「网络连接失败」或「网络请求失败」；
//! - 文件序号使用 `u64`；
//! - 确认页地址非法时作为失败原因返回（Python 抛出 `ValueError`）。

pub mod bencode;
pub mod cache;
pub mod confirmation;
pub mod domain;
pub mod helper;
pub mod identity;
pub mod parse;
pub mod pyurl;
pub mod ratelimit;
pub mod resource;
pub mod transport;

pub use cache::{InvalidTorrentCache, TorrentFileCache};
pub use helper::{DownloadOutcome, DownloadRequest, TorrentContent, TorrentHelper};
pub use parse::{download_hashes, is_magnet_link, torrent_file_info};
pub use resource::{FetchOutcome, ResourceFetcher, TorrentSource};
pub use transport::{HttpTorrentTransport, TorrentTransport};
