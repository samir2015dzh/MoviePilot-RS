//! API 型专站爬虫（Python `app/modules/indexer/spider/` 中除通用爬虫与 `hdwing.py`、`ttg.py` 外的各文件）。
//!
//! 每个文件实现一个 [`SiteAdapter`](crate::SiteAdapter)，在 [`AdapterRegistry`](crate::AdapterRegistry) 的默认值里登记。
//! 契约为 `contracts/site_api/<名称>.json`，由 `scripts/export_site_api_contract.py` 按
//! `scripts/site_api_cases/<名称>.py` 的用例从 Python 版导出。

pub mod colapt;
pub(crate) mod common;
pub(crate) mod fields;
pub mod fluxtorrent;
pub mod haidan;
pub mod hdarea;
pub mod hddolby;
pub(crate) mod keyed;
pub mod milkie;
pub mod mtorrent;
pub mod piggo;
pub mod rousi;
pub mod sunnypt;
pub mod tnode;
pub mod torrentleech;
pub mod yema;
