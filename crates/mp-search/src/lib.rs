//! 多站点资源搜索（Python `app/domain/{search,episode}.py` 与 `app/chain/search/`）。
//!
//! - [`collection`]：分页搜索的来源游标与目标收集屏障，纯状态；
//! - [`episode`]：集号的显示写法；
//! - [`matching`]：资源与目标媒体的身份匹配、同名作品的判别；
//! - [`rules`]：优先级规则组的选择与执行；
//! - [`plan`]：搜索计划、关键词与缺集范围；
//! - [`pagination`]：各站并发、站内串行的逐页调度；
//! - [`provider`]：站点选择、预算控制、结果归集与进度事件；
//! - [`result`]：过滤、匹配、消歧、上下文投影、排序与去重；
//! - [`execution`]：准备、换词、过滤匹配与提前停止的状态机；
//! - [`sources`]：手动分页与订阅逐页搜索共用的来源与单页请求；
//! - [`site`]：删除站点后清理搜索范围；
//! - [`ports`]：外部依赖。站点预算由 `mp-subscribe-queue` 实现（#75），活动记录由 #78 实现，媒体识别由 #74 接线。
//!
//! # 取消
//!
//! 丢弃搜索的 future 即取消：在途站点请求随之中止，已认领的预算租约经 [`ports::SiteBudget::abandon`]
//! 归还，进度结束，不发布完成事件。
//!
//! # 与 Python 的差异
//!
//! - 同步与异步两套实现合为一套：带预算时按订阅（同步）路径处理预算，其余按异步路径；
//! - 等待名额的请求按先后排队，某站的续页排在其他站尚未开始的首页之后（Python 订阅路径由续页沿用名额）；
//! - 站点访问层不抛错，单站失败一律是空结果加观察事实；请求内部崩溃也只算该页没有结果；
//! - 媒体年份不是数字时电影按不匹配处理，Python 会抛错结束整次搜索。

pub mod chain;
pub mod collection;
pub mod episode;
pub mod error;
pub mod execution;
pub mod matching;
pub mod pagination;
pub mod plan;
pub mod ports;
pub mod provider;
pub mod result;
pub mod rules;
pub mod site;
pub mod sources;

pub use chain::{SearchChain, SearchDeps, SearchSettings, SettingsSource};
pub use error::SearchError;
pub use execution::SearchResolution;
pub use plan::MediaSearchPlan;
pub use provider::{ProviderEvent, ProviderRequest};
pub use result::{Counts, ResultRequest};
pub use sources::{ScanPage, SearchSources, search_targets};
