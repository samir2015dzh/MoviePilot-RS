//! 媒体资源过滤规则引擎、订阅附加过滤与资源排序纯函数库。
//!
//! 提供：
//! - [`expression`]：规则布尔表达式解析、规整 AST、token 提取、整串拆层校验与配置错误诊断；
//! - [`builtin`]：35 条与 Python `BUILTIN_RULE_SET` 一致的内置过滤规则及自定义覆盖合并；
//! - [`model`]：规则组按媒体/分类选择、规则规范、种子/媒体只读快照与基于 `jiff` 的发布时长计算；
//! - [`engine`]：多规则组串联过滤、延迟层级解析、优先级分值（`pri_order`）与剧集集均大小校验；
//! - [`extra`]：订阅附加过滤（`filter_torrent` / `filter_torrent_reason`）与 Web 端短标签规范化；
//! - [`sort`]：多维度资源稳定降序排序（`sort_torrents`）、按真实名称/季集去重（`sort_group_torrents`）
//!   与季集匹配判定（`match_season_episodes`）。

pub mod builtin;
pub mod engine;
pub mod expression;
pub mod extra;
pub mod model;
pub mod sort;

pub use builtin::{build_rule_matcher, builtin_rule_set};
pub use engine::{
    Collect, FilterMatch, FilterOutput, FilterRejection, RejectedLevel, check_publish_time,
    check_size_range, compile_rule_pattern, filter_torrents, filter_torrents_at, parse_seeders,
};
pub use expression::{
    CanonicalExpr, FilterError, FilterResult, ParsedRuleLevel, ParsedRuleString, RuleExpr,
    RuleStringValidationError, RuleValidationCode, describe_rule_string_error, extract_rule_tokens,
    is_valid_rule_name, parse_filter_rule, parse_rule_string,
};
pub use extra::{
    ExtraFilterParams, filter_torrent, filter_torrent_reason, normalize_filter_pattern,
    normalize_filter_payload, resolve_runtime_filter_pattern,
};
pub use model::{
    FilterGroup, MediaSnapshot, RuleMatcher, RuleSpec, TorrentSnapshot, select_rule_groups_by_media,
};
pub use sort::{
    DEFAULT_TORRENTS_PRIORITY, SortContext, SortMediaInfo, match_season_episodes,
    sort_group_torrents, sort_torrents, torrent_sort_key,
};
