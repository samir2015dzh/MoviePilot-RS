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
//! - [`service`]：接口使用的按标题、按媒体身份搜索；
//! - [`manual`]：接口使用的逐页手动搜索与诊断；
//! - [`state`]：上次搜索的参数、结果与用户快照缓存；
//! - [`site`]：删除站点后清理搜索范围；
//! - [`ports`]：外部依赖。站点预算由 `mp-subscribe-queue` 实现（#75），活动记录由 #78 实现。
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
//! - 上次搜索的缓存用 JSON 而不是 pickle，两版互不可读；读不出时记录日志并按没有缓存处理；
//! - 手动分页时丢弃搜索立即中止在途请求，Python 等工作线程自行返回；
//! - 手动分页的来源标识解码后不是三个字符串的数组即无效，Python 还接受恰有三个字符的字符串与三个键的对象。

pub mod chain;
pub mod collection;
pub mod episode;
pub mod error;
pub mod execution;
pub mod manual;
pub mod matching;
pub mod pagination;
pub mod plan;
pub mod ports;
pub mod provider;
pub mod result;
pub mod rules;
pub mod service;
pub mod site;
pub mod sources;
pub mod state;

pub use chain::{SearchChain, SearchDeps, SearchSettings, SettingsSource};
pub use error::SearchError;
pub use execution::SearchResolution;
pub use plan::MediaSearchPlan;
pub use provider::{ProviderEvent, ProviderRequest};
pub use result::{Counts, ResultRequest, sort_contexts};
pub use service::{MediaQuery, SearchService, TitleQuery};
pub use sources::{ScanPage, SearchSources, search_targets};
pub use state::{SearchParams, SearchState};
