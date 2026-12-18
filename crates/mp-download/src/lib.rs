//! MoviePilot 下载领域。
//!
//! - [`records`]：下载待确认与失败记录的规则（键、指纹、冷却时间、载荷序列化与还原），以及下载成功结算
//!   的原子写入（历史、文件与 `download.added*` 三个 Outbox 主题同事务）。仓储本身在
//!   [`mp_history::download_pending`] 与 [`mp_history::download_failure`]。

pub mod records;
