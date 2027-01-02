//! 站点 RSS 与种子缓存（Python `app/application/rss.py`、`app/modules/indexer/rss.py` 与 `app/chain/torrents.py`）。
//!
//! - [`feed`]：订阅解析。先走快速解析，失败再按 libxml2 的容错规则重建文档，与 Python 生产环境的路径相同；
//! - [`link`]：各站 RSS 链接的生成配方、过期响应识别、地址规范化与续期；
//! - [`helper`]：抓取订阅与生成链接；
//! - [`recovery`]：站点 RSS 地址的补全与续期（`ensure_site_rss`），含同站准入与失败退避；
//! - [`torrents`]：站点刷新、预识别与种子缓存。
//!
//! # 与 Python 的差异
//!
//! - 种子缓存存 JSON，与 Python 的 pickle 互不读取（读不出来时记日志并当作空缓存）；
//! - 忽略报文 XML 声明里的编码（正文已经解码），不展开内部子集声明的实体，发布时间只接受常见写法；
//! - 续期失败的通知经 [`RssRuntime::set_expired_notice`] 发送，没有接入时只写日志；
//! - 站点开着「用 `FlareSolverr` 打开」或只能这样打开的页面经 [`mp_site_access::SiteBrowser`] 端口；没有配置时给出说明。

mod date;
pub mod feed;
pub mod helper;
pub mod link;
pub mod recovery;
mod scan;
mod subtitle;
pub mod torrents;
mod xml;

pub use helper::{FetchOptions, Fetched};
pub use recovery::{LinkRecovery, LinkResult};
pub use torrents::{CacheKind, CacheSettings, CandidateRecognizer, RssRuntime, TorrentsChain};
