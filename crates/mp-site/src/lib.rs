//! 站点子系统（工单 #60；Python `app/db/{models,oper,adapters}/site*.py` 与
//! `app/application/site/{contract,query,mutation,health,throttle}.py`）。
//!
//! - [`repository`]：`site`、`siteuserdata`、`siteicon`、`sitestatistic` 四张表的 sqlx 仓储（查询、增改删、
//!   优先级、Cookie/RSS、用户数据、图标、访问统计）。
//! - [`mutation`]：站点写用例（新增、更新、直接保存 Cookie、优先级、删除、清空），提交后返回要发布的
//!   `SiteUpdated`/`SiteDeleted` 事件。
//! - [`throttle`]：站点请求本地流控，并实现 `mp-torrent` 的 `SiteThrottle` 端口。
//! - [`domain`]：站点地址与站点键规则（含 `u2.dmhy.org` 等多级域名例外）。
//!
//! 新增站点要的认证等级与索引定义来自闭源资源包，经 [`mutation::SiteIndexerCatalog`] 端口取得，
//! 资源包接通（工单 #61、#63）前按“不可用”处理。

pub mod domain;
pub mod error;
pub mod model;
pub mod mutation;
pub mod repository;
pub mod throttle;

pub use error::{SiteError, SiteResult};
pub use model::{SiteIconRecord, SiteRecord, SiteStatisticRecord, SiteUserDataRecord};
pub use mutation::{SiteEvent, SiteIndexerCatalog, SiteMutationOutcome, UnavailableCatalog};
pub use repository::{SiteFilter, SiteMutation};
pub use throttle::{RequestRateLimiter, SiteRateConfig, SiteRequestThrottle};

/// Python 真值判断（JSON 值）。
pub(crate) fn truthy(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}
