//! TMDB 客户端与匹配计划。
//!
//! - [`client`]：tmdbv3api 层（URL 拼接、响应缓存、限流、重试、错误映射与各接口）；
//! - [`plan`]：名称匹配的纯决策规则；
//! - [`api`]：`TmdbApi`（匹配、详情投影、辅助查询）；
//! - [`recognize`]：模块级名称识别计划与按标识消歧。

pub mod api;
pub mod client;
pub mod error;
pub mod plan;
pub mod recognize;

pub use api::{MatchRequest, TmdbApi};
pub use client::{MediaPath, ResponseCache, SearchQuery, TmdbClient, TmdbConfig};
pub use error::TmdbError;
pub use recognize::{
    MatchMeta, ModuleMatchStep, build_module_match_plan, disambiguate_by_meta, prepare_search_names,
};
