//! 种子过滤规则执行引擎。
//!
//! 移植自上游 `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later）`src/filter/engine.rs`，
//! 复用 [`mp_meta::parse_metainfo`] 计算剧集集均大小，使用 `jiff` 计算发布时长，
//! 并严格保留「高优先级命中后不解析低优先级坏层级」的延迟层级解析语义。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use fancy_regex::Regex as FancyRegex;
use jiff::ZonedDateTime;
use jiff::civil::DateTime;
use mp_meta::cache::BoundedCache;
use mp_meta::{ParseOptions, parse_metainfo};

use crate::expression::{FilterError, FilterResult, RuleExpr, parse_filter_rule};
use crate::model::{FilterGroup, MediaSnapshot, RuleMatcher, RuleSpec, TorrentSnapshot};

static REGEX_CACHE: LazyLock<Mutex<BoundedCache<String, FancyRegex>>> =
    LazyLock::new(|| Mutex::new(BoundedCache::new(256)));

/// 大小规则基准单位：1 MiB。
pub(crate) const SIZE_UNIT: f64 = 1024.0 * 1024.0;

/// 单条命中的种子索引及其优先级分值（首层 100，逐层减 1，越大越优先）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FilterMatch {
    /// 命中种子在输入切片中的下标。
    pub index: usize,
    /// 最终保留的优先级分值（多组串联时由最后一个生效规则组写入）。
    pub pri_order: i64,
}

/// 批量过滤引擎的输出结果。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FilterOutput {
    /// 按输入顺序保留的命中种子及对应 `pri_order`。
    pub matches: Vec<FilterMatch>,
    /// 可选规则级追踪调试日志（仅当 [`Collect::traces`] 为真时填充）。
    pub traces: Vec<String>,
    /// 落选种子在淘汰它的规则组里逐档检查的经过（仅当 [`Collect::rejections`] 为真时填充）。
    pub rejections: Vec<FilterRejection>,
}

/// 过滤时额外收集哪些信息；默认都不收集。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Collect {
    /// 规则级追踪日志。
    pub traces: bool,
    /// 落选种子的逐档原因。
    pub rejections: bool,
}

/// 一条种子被哪个规则组淘汰，以及该组每一档没命中的原因。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FilterRejection {
    /// 种子在输入切片中的下标。
    pub index: usize,
    /// 淘汰它的规则组名称。
    pub group_name: String,
    /// 逐档检查的经过，按优先级从高到低。
    pub levels: Vec<RejectedLevel>,
}

/// 规则组中没有命中的一档。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RejectedLevel {
    /// 第几档，从 1 开始。
    pub priority: usize,
    /// 这一档的规则表达式。
    pub expression: String,
    /// 实际检查过的规则与结论；被短路跳过的规则不在其中，同一条规则只留最后一次结论。
    pub checks: Vec<(String, &'static str)>,
}

struct FilterContext<'a> {
    matcher: &'a RuleMatcher,
    media: &'a MediaSnapshot,
    metainfo_options: &'a ParseOptions,
    now: DateTime,
}

struct FilterTrace {
    collect: Collect,
    messages: Vec<String>,
    /// 当前档里已经检查过的规则与结论。
    checks: Vec<(String, &'static str)>,
    /// 正在检查的规则的结论。
    verdict: &'static str,
}

/// 规则命中时的结论。
const HIT: &str = "命中";

enum TraceEvent {
    RuleMissing { rule_name: String },
    TmdbMatched { rule_name: String },
    IncludeMissing { includes: Vec<String> },
    ExcludeMatched { exclude: String },
    SizeMismatch { size_range: String },
    SeedersMismatch { rule: String, below: bool },
    DownloadFactorMismatch { download_factor: f64 },
    PublishTimeBelow { min_minutes: f64 },
    PublishTimeRangeMismatch { min_minutes: f64, max_minutes: f64 },
    PriorityMatched { priority: i64 },
    GroupMismatch { group_name: String },
}

/// 以当前系统本地时间执行完整规则组过滤。
pub fn filter_torrents(
    groups: &[FilterGroup],
    torrents: &[TorrentSnapshot],
    matcher: &RuleMatcher,
    media: &MediaSnapshot,
    metainfo_options: &ParseOptions,
    collect: Collect,
) -> FilterResult<FilterOutput> {
    filter_torrents_at(
        groups,
        torrents,
        matcher,
        media,
        metainfo_options,
        ZonedDateTime::now().datetime(),
        collect,
    )
}

/// 以指定本地参考时间 `now` 执行完整规则组过滤（便于确定性测试）。
///
/// 多组按顺序串联：每组仅接收上一组通过的种子，后续组命中会覆盖 `pri_order`；
/// 组内层级采用延迟解析缓存，高优先级命中后不会触碰低优先级层。
pub fn filter_torrents_at(
    groups: &[FilterGroup],
    torrents: &[TorrentSnapshot],
    matcher: &RuleMatcher,
    media: &MediaSnapshot,
    metainfo_options: &ParseOptions,
    now: DateTime,
    collect: Collect,
) -> FilterResult<FilterOutput> {
    if groups.is_empty() {
        return Ok(FilterOutput::default());
    }
    let mut matched_items = Vec::new();
    let mut traces = Vec::new();
    let mut rejections = Vec::new();
    let mut parsed_rule_cache: HashMap<String, RuleExpr> = HashMap::new();
    let mut episode_count_cache: HashMap<String, i64> = HashMap::new();
    let context = FilterContext {
        matcher,
        media,
        metainfo_options,
        now,
    };

    for (index, torrent) in torrents.iter().enumerate() {
        let mut trace = (collect != Collect::default()).then(|| FilterTrace {
            collect,
            messages: Vec::new(),
            checks: Vec::new(),
            verdict: HIT,
        });
        match match_torrent(
            torrent,
            groups,
            &context,
            &mut parsed_rule_cache,
            &mut episode_count_cache,
            trace.as_mut(),
        )? {
            Ok(pri_order) => matched_items.push(FilterMatch { index, pri_order }),
            Err((group_name, levels)) if collect.rejections => rejections.push(FilterRejection {
                index,
                group_name,
                levels,
            }),
            Err(_) => {}
        }
        if let Some(trace) = trace {
            traces.extend(trace.messages);
        }
    }
    Ok(FilterOutput {
        matches: matched_items,
        traces,
        rejections,
    })
}

impl TraceEvent {
    /// 给用户看的结论。
    const fn verdict(&self) -> Option<&'static str> {
        Some(match self {
            Self::RuleMissing { .. } => "规则不存在",
            Self::TmdbMatched { .. } => "命中 TMDB 条件",
            Self::IncludeMissing { .. } => "未命中包含条件",
            Self::ExcludeMatched { .. } => "命中排除条件",
            Self::SizeMismatch { .. } => "单集大小不在允许范围内",
            Self::SeedersMismatch { below: true, .. } => "做种人数不足",
            Self::SeedersMismatch { below: false, .. } => "做种人数超过上限",
            Self::DownloadFactorMismatch { .. } => "下载计费倍率不符",
            Self::PublishTimeBelow { .. } => "发布时长不足",
            Self::PublishTimeRangeMismatch { .. } => "发布时长不在允许范围内",
            Self::PriorityMatched { .. } | Self::GroupMismatch { .. } => return None,
        })
    }
}

impl FilterTrace {
    fn push(&mut self, torrent: &TorrentSnapshot, event: TraceEvent) {
        if let Some(verdict) = event.verdict() {
            self.verdict = verdict;
        }
        if !self.collect.traces {
            return;
        }
        let site = torrent.site_label();
        let title = torrent.title_label();
        let message = match event {
            TraceEvent::RuleMissing { rule_name } => format!("规则 {rule_name} 不存在"),
            TraceEvent::TmdbMatched { rule_name } => {
                format!("种子 {site} - {title} 符合 {rule_name} 的TMDB规则，匹配成功")
            }
            TraceEvent::IncludeMissing { includes } => {
                format!(
                    "种子 {site} - {title} 不包含任何项 {}",
                    format_string_list(&includes)
                )
            }
            TraceEvent::ExcludeMatched { exclude } => {
                format!("种子 {site} - {title} 包含 {exclude}")
            }
            TraceEvent::SizeMismatch { size_range } => format!(
                "种子 {site} - {title} 大小 {} 不在范围 {size_range}MB",
                format_filesize(torrent.size)
            ),
            TraceEvent::SeedersMismatch { rule, below } => {
                let direction = if below { "低于" } else { "高于" };
                format!(
                    "种子 {site} - {title} 做种人数 {} {direction}规则 {rule}",
                    torrent.seeders
                )
            }
            TraceEvent::DownloadFactorMismatch { download_factor } => format!(
                "种子 {site} - {title} FREE值 {} 不是 {}",
                format_optional_f64(torrent.downloadvolumefactor),
                format_f64(download_factor)
            ),
            TraceEvent::PublishTimeBelow { min_minutes } => format!(
                "种子 {site} - {title} 发布时间 {} 小于 {}",
                format_f64(torrent.pub_minutes.unwrap_or(0.0)),
                format_f64(min_minutes)
            ),
            TraceEvent::PublishTimeRangeMismatch {
                min_minutes,
                max_minutes,
            } => format!(
                "种子 {site} - {title} 发布时间 {} 不在 {}-{} 时间区间",
                format_f64(torrent.pub_minutes.unwrap_or(0.0)),
                format_f64(min_minutes),
                format_f64(max_minutes)
            ),
            TraceEvent::PriorityMatched { priority } => {
                format!("种子 {site} - {title} 优先级为 {}", 100 - priority + 1)
            }
            TraceEvent::GroupMismatch { group_name } => format!(
                "种子 {site} - {title} {} 不匹配 {group_name} 过滤规则",
                torrent.description.as_deref().unwrap_or_default()
            ),
        };
        self.messages.push(message);
    }

    /// 记下刚检查完的规则；同一条规则在一档里出现多次时只留一条。
    fn checked(&mut self, rule_name: &str) {
        if !self.collect.rejections {
            return;
        }
        let verdict = std::mem::replace(&mut self.verdict, HIT);
        match self.checks.iter_mut().find(|(name, _)| name == rule_name) {
            Some(check) => check.1 = verdict,
            None => self.checks.push((rule_name.to_owned(), verdict)),
        }
    }
}

/// 按规则组依次评估单条种子，返回最后一个规则组命中的优先级；任一组未命中时返回该组的名称与逐档经过。
fn match_torrent(
    torrent: &TorrentSnapshot,
    groups: &[FilterGroup],
    context: &FilterContext<'_>,
    parsed_rule_cache: &mut HashMap<String, RuleExpr>,
    episode_count_cache: &mut HashMap<String, i64>,
    mut trace: Option<&mut FilterTrace>,
) -> FilterResult<Result<i64, (String, Vec<RejectedLevel>)>> {
    let mut last_priority = None;
    for group in groups {
        let mut priority = 100i64;
        let mut matched_priority = None;
        let mut rejected = Vec::new();
        for (at, level) in group.levels().iter().enumerate() {
            let expr = parse_cached_expr(level, parsed_rule_cache)?;
            if match_group(
                torrent,
                expr,
                context,
                episode_count_cache,
                trace.as_deref_mut(),
            )? {
                matched_priority = Some(priority);
                if let Some(trace) = trace.as_deref_mut() {
                    trace.push(torrent, TraceEvent::PriorityMatched { priority });
                    trace.checks.clear();
                }
                break;
            }
            if let Some(trace) = trace
                .as_deref_mut()
                .filter(|trace| trace.collect.rejections)
            {
                rejected.push(RejectedLevel {
                    priority: at + 1,
                    expression: level.trim().to_owned(),
                    checks: std::mem::take(&mut trace.checks),
                });
            }
            priority -= 1;
        }
        if let Some(priority) = matched_priority {
            last_priority = Some(priority);
        } else {
            if let Some(trace) = trace.as_deref_mut() {
                trace.push(
                    torrent,
                    TraceEvent::GroupMismatch {
                        group_name: effective_group_name(group),
                    },
                );
            }
            return Ok(Err((group.name.clone(), rejected)));
        }
    }
    Ok(last_priority.ok_or_else(Default::default))
}

/// 延迟解析并缓存单层规则表达式，保持高优先级命中时不解析低优先级层级的语义。
fn parse_cached_expr<'a>(
    level: &str,
    parsed_rule_cache: &'a mut HashMap<String, RuleExpr>,
) -> FilterResult<&'a RuleExpr> {
    if !parsed_rule_cache.contains_key(level) {
        let expr = parse_filter_rule(level)?;
        parsed_rule_cache.insert(level.to_string(), expr);
    }
    Ok(&parsed_rule_cache[level])
}

/// 递归求值规则布尔表达式（`&` 与 `|` 均采用短路求值）。
fn match_group(
    torrent: &TorrentSnapshot,
    expr: &RuleExpr,
    context: &FilterContext<'_>,
    episode_count_cache: &mut HashMap<String, i64>,
    mut trace: Option<&mut FilterTrace>,
) -> FilterResult<bool> {
    match expr {
        RuleExpr::Name(name) => {
            let matched = match_rule(
                torrent,
                name,
                context,
                episode_count_cache,
                trace.as_deref_mut(),
            )?;
            if let Some(trace) = trace {
                trace.checked(name);
            }
            Ok(matched)
        }
        RuleExpr::Not(inner) => Ok(!match_group(
            torrent,
            inner,
            context,
            episode_count_cache,
            trace,
        )?),
        RuleExpr::And(left, right) => {
            if !match_group(
                torrent,
                left,
                context,
                episode_count_cache,
                trace.as_deref_mut(),
            )? {
                return Ok(false);
            }
            match_group(torrent, right, context, episode_count_cache, trace)
        }
        RuleExpr::Or(left, right) => {
            if match_group(
                torrent,
                left,
                context,
                episode_count_cache,
                trace.as_deref_mut(),
            )? {
                return Ok(true);
            }
            match_group(torrent, right, context, episode_count_cache, trace)
        }
    }
}

/// 执行单条规则的 TMDB、正则包含/排除、单集大小、做种数、促销倍率与发布时长校验。
fn match_rule(
    torrent: &TorrentSnapshot,
    rule_name: &str,
    context: &FilterContext<'_>,
    episode_count_cache: &mut HashMap<String, i64>,
    mut trace: Option<&mut FilterTrace>,
) -> FilterResult<bool> {
    let Some(rule) = context.matcher.get(rule_name) else {
        if let Some(trace) = trace.as_mut() {
            trace.push(
                torrent,
                TraceEvent::RuleMissing {
                    rule_name: rule_name.to_string(),
                },
            );
        }
        return Ok(false);
    };
    if match_tmdb_rule(rule, context.media) {
        if let Some(trace) = trace.as_mut() {
            trace.push(
                torrent,
                TraceEvent::TmdbMatched {
                    rule_name: rule_name.to_string(),
                },
            );
        }
        return Ok(true);
    }
    if !match_text_conditions(torrent, rule, trace.as_deref_mut())? {
        return Ok(false);
    }
    match_numeric_conditions(torrent, rule, context, episode_count_cache, trace)
}

/// 校验规则中的文本包含与排除正则。
fn match_text_conditions(
    torrent: &TorrentSnapshot,
    rule: &RuleSpec,
    mut trace: Option<&mut FilterTrace>,
) -> FilterResult<bool> {
    let content = rule_match_content(rule, torrent);
    if !rule.includes.is_empty() {
        let mut included = false;
        for pattern in &rule.includes {
            if regex_search_ignorecase(pattern, &content)? {
                included = true;
                break;
            }
        }
        if !included {
            if let Some(trace) = trace.as_mut() {
                trace.push(
                    torrent,
                    TraceEvent::IncludeMissing {
                        includes: rule.includes.clone(),
                    },
                );
            }
            return Ok(false);
        }
    }
    for pattern in &rule.excludes {
        if regex_search_ignorecase(pattern, &content)? {
            if let Some(trace) = trace.as_mut() {
                trace.push(
                    torrent,
                    TraceEvent::ExcludeMatched {
                        exclude: pattern.clone(),
                    },
                );
            }
            return Ok(false);
        }
    }
    Ok(true)
}

/// 校验规则中的大小范围、做种人数、下载流量倍率与发布时长条件。
fn match_numeric_conditions(
    torrent: &TorrentSnapshot,
    rule: &RuleSpec,
    context: &FilterContext<'_>,
    episode_count_cache: &mut HashMap<String, i64>,
    mut trace: Option<&mut FilterTrace>,
) -> FilterResult<bool> {
    if let Some(size_range) = rule.size_range.as_deref().filter(|value| !value.is_empty())
        && !match_size(
            torrent,
            size_range,
            context.metainfo_options,
            episode_count_cache,
        )?
    {
        if let Some(trace) = trace.as_mut() {
            trace.push(
                torrent,
                TraceEvent::SizeMismatch {
                    size_range: size_range.to_string(),
                },
            );
        }
        return Ok(false);
    }
    if let Some(seeders) = &rule.seeders {
        let (minimum, maximum) = parse_seeders(seeders)?;
        let below = torrent.seeders < minimum;
        if below || maximum.is_some_and(|maximum| torrent.seeders > maximum) {
            if let Some(trace) = trace.as_mut() {
                let rule = seeders.clone();
                trace.push(torrent, TraceEvent::SeedersMismatch { rule, below });
            }
            return Ok(false);
        }
    }
    if let Some(download_factor) = rule.download_factor
        && torrent.downloadvolumefactor != Some(download_factor)
    {
        if let Some(trace) = trace.as_mut() {
            trace.push(
                torrent,
                TraceEvent::DownloadFactorMismatch { download_factor },
            );
        }
        return Ok(false);
    }
    if let Some(publish_time) = rule
        .publish_time
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        let pub_minutes = torrent.pub_minutes_at(context.now);
        if let Some(event) = match_publish_time_event(pub_minutes, publish_time)? {
            if let Some(trace) = trace.as_mut() {
                trace.push(torrent, event);
            }
            return Ok(false);
        }
    }
    Ok(true)
}

/// 判断规则中的全部非空 TMDB 条件是否均匹配媒体上下文。
fn match_tmdb_rule(rule: &RuleSpec, media: &MediaSnapshot) -> bool {
    if rule.tmdb.is_empty() || !media.available {
        return false;
    }
    rule.tmdb
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .all(|(key, value)| media.matches(key, value))
}

/// 组装规则实际用于正则匹配的目标内容。
fn rule_match_content(rule: &RuleSpec, torrent: &TorrentSnapshot) -> String {
    if rule.match_fields.is_empty() {
        return torrent.default_content();
    }
    let mut content = Vec::new();
    for field in &rule.match_fields {
        content.extend(torrent.field_values(field));
    }
    if content.is_empty() {
        torrent.default_content()
    } else {
        content.join(" ")
    }
}

/// 按剧集总集数折算单集平均大小后校验 MiB 范围。
#[allow(clippy::cast_precision_loss)]
fn match_size(
    torrent: &TorrentSnapshot,
    size_range: &str,
    metainfo_options: &ParseOptions,
    episode_count_cache: &mut HashMap<String, i64>,
) -> FilterResult<bool> {
    let title = torrent.title.as_deref().unwrap_or_default();
    let description = torrent.description.as_deref();
    let cache_key = format!("{title}\n{}", description.unwrap_or_default());
    let episode_count = if let Some(&cached) = episode_count_cache.get(&cache_key) {
        cached
    } else {
        let count = parse_metainfo(title, description, None, metainfo_options).total_episode;
        episode_count_cache.insert(cache_key, count);
        count
    }
    .max(1) as f64;
    let torrent_size = torrent.size / episode_count;
    Ok(match parse_size_range(size_range)? {
        SizeRange::Between(min, max) => min <= torrent_size && torrent_size <= max,
        SizeRange::Gte(min) => torrent_size >= min,
        SizeRange::Lte(max) => torrent_size <= max,
        SizeRange::Unknown => false,
    })
}

/// 解析后的字节大小区间（单位：字节）。
pub(crate) enum SizeRange {
    Between(f64, f64),
    Gte(f64),
    Lte(f64),
    Unknown,
}

/// 解析 MiB 大小范围字符串（`a`、`a-b`、`>a`、`<a`）。
pub(crate) fn parse_size_range(size_range: &str) -> FilterResult<SizeRange> {
    let size_range = size_range.trim();
    if let Some((left, right)) = size_range.split_once('-') {
        return Ok(SizeRange::Between(
            parse_f64(left.trim(), "大小范围")? * SIZE_UNIT,
            parse_f64(right.trim(), "大小范围")? * SIZE_UNIT,
        ));
    }
    if let Some(value) = size_range.strip_prefix('>') {
        return Ok(SizeRange::Gte(
            parse_f64(value.trim(), "大小范围")? * SIZE_UNIT,
        ));
    }
    if let Some(value) = size_range.strip_prefix('<') {
        return Ok(SizeRange::Lte(
            parse_f64(value.trim(), "大小范围")? * SIZE_UNIT,
        ));
    }
    if size_range.splitn(2, '.').all(is_digits) {
        return Ok(SizeRange::Gte(
            parse_f64(size_range, "大小范围")? * SIZE_UNIT,
        ));
    }
    Ok(SizeRange::Unknown)
}

fn is_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// 解析做种人数规则：最少人数，或含两端的范围 `a-b`（官方 MoviePilot-Rust 46e8b61）。
///
/// # Errors
///
/// 不是非负整数，或范围的起点大于终点。
pub fn parse_seeders(value: &str) -> FilterResult<(i64, Option<i64>)> {
    let bound = |text: &str| {
        let text = text.trim();
        if !is_digits(text) {
            return Err(FilterError::new("做种人数须为非负整数下限或闭区间"));
        }
        text.parse::<i64>()
            .map_err(|_| FilterError::new("做种人数超出范围"))
    };
    let Some((left, right)) = value.split_once('-') else {
        return Ok((bound(value)?, None));
    };
    let (minimum, maximum) = (bound(left)?, bound(right)?);
    if minimum > maximum {
        return Err(FilterError::new("做种人数范围起点不能大于终点"));
    }
    Ok((minimum, Some(maximum)))
}

fn parse_publish_time(publish_time: &str) -> FilterResult<Vec<f64>> {
    publish_time
        .split('-')
        .map(|item| parse_f64(item, "发布时间规则"))
        .collect()
}

fn match_publish_time_event(
    pub_minutes: f64,
    publish_time: &str,
) -> FilterResult<Option<TraceEvent>> {
    let values = parse_publish_time(publish_time)?;
    match values.as_slice() {
        [] => Ok(None),
        [min_minutes] => {
            if pub_minutes < *min_minutes {
                Ok(Some(TraceEvent::PublishTimeBelow {
                    min_minutes: *min_minutes,
                }))
            } else {
                Ok(None)
            }
        }
        [min_minutes, max_minutes, ..] => {
            if *min_minutes <= pub_minutes && pub_minutes <= *max_minutes {
                Ok(None)
            } else {
                Ok(Some(TraceEvent::PublishTimeRangeMismatch {
                    min_minutes: *min_minutes,
                    max_minutes: *max_minutes,
                }))
            }
        }
    }
}

/// 编译过滤规则与订阅附加条件里的正则（忽略大小写），不经缓存。
///
/// # Errors
///
/// 正则无效。优先级规则里有一条无效时整次过滤失败；订阅附加条件无效时按未命中处理。
pub fn compile_rule_pattern(pattern: &str) -> FilterResult<FancyRegex> {
    FancyRegex::new(&format!("(?i){pattern}")).map_err(|error| FilterError::new(error.to_string()))
}

/// 检查大小范围的写法；返回是否是认识的写法（`a`、`a-b`、`>a`、`<a`），不认识的写法匹配时一律不通过。
///
/// # Errors
///
/// 边界不是数字。
pub fn check_size_range(size_range: &str) -> FilterResult<bool> {
    parse_size_range(size_range).map(|range| !matches!(range, SizeRange::Unknown))
}

/// 检查发布时间条件的写法。
///
/// # Errors
///
/// 某一段不是数字。
pub fn check_publish_time(publish_time: &str) -> FilterResult<()> {
    parse_publish_time(publish_time).map(|_| ())
}

/// 执行带缓存的忽略大小写正则搜索（支持前后行断言）。
pub(crate) fn regex_search_ignorecase(pattern: &str, content: &str) -> FilterResult<bool> {
    let cache_key = format!("(?i){pattern}");
    let cache = || {
        REGEX_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    // 只在取放缓存时持锁，匹配本身不占锁，多路筛选可以并行。
    let cached = cache().get_cloned(&cache_key);
    let regex = if let Some(regex) = cached {
        regex
    } else {
        let regex = compile_rule_pattern(pattern)?;
        cache().insert(cache_key, regex.clone());
        regex
    };
    regex
        .is_match(content)
        .map_err(|error| FilterError::new(error.to_string()))
}

fn effective_group_name(group: &FilterGroup) -> String {
    if group.name.is_empty() {
        group.rule_string.clone()
    } else {
        group.name.clone()
    }
}

fn format_filesize(size: f64) -> String {
    let units = [
        (1024.0 - 1.0, "K"),
        (1024.0_f64.powi(2) - 1.0, "M"),
        (1024.0_f64.powi(3) - 1.0, "G"),
        (1024.0_f64.powi(4) - 1.0, "T"),
    ];
    let index = units
        .iter()
        .position(|(threshold, _)| size <= *threshold)
        .map_or(units.len() - 1, |pos| pos.wrapping_sub(1));
    if index == usize::MAX {
        format!("{}B", format_f64(size))
    } else {
        let (base, unit) = units[index];
        format!("{}{unit}", format_f64(round_to(size / (base + 1.0), 2)))
    }
}

fn format_optional_f64(value: Option<f64>) -> String {
    value.map_or_else(|| "None".to_string(), format_f64)
}

fn format_string_list(values: &[String]) -> String {
    let items = values
        .iter()
        .map(|value| format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect::<Vec<_>>();
    format!("[{}]", items.join(", "))
}

#[allow(clippy::cast_possible_truncation)]
fn format_f64(value: f64) -> String {
    let rounded = round_to(value, 6);
    if rounded.fract().abs() < f64::EPSILON {
        format!("{}", rounded as i64)
    } else {
        let text = format!("{rounded:.6}");
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn round_to(value: f64, digits: i32) -> f64 {
    let factor = 10_f64.powi(digits);
    (value * factor).round() / factor
}

fn parse_f64(value: &str, context: &str) -> FilterResult<f64> {
    value
        .trim()
        .parse::<f64>()
        .map_err(|error| FilterError::new(format!("{context}解析失败: {error}")))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use mp_meta::ParseOptions;

    use super::{Collect, FilterMatch, RejectedLevel, filter_torrents};
    use crate::model::{FilterGroup, MediaSnapshot, RuleMatcher, RuleSpec, TorrentSnapshot};

    #[test]
    fn filters_finished_subrange_by_actual_episode_count() {
        let groups = vec![FilterGroup::new("review", "SIZE").unwrap()];
        let rules = HashMap::from([(
            "SIZE".to_string(),
            RuleSpec {
                size_range: Some(">800".to_string()),
                ..RuleSpec::default()
            },
        )]);
        let torrent = TorrentSnapshot {
            site_name: Some("Review".to_string()),
            title: Some("Review Show S01 2024 1080p WEB-DL".to_string()),
            description: Some("[11-26Fin]".to_string()),
            size: f64::from(16_u32) * 1024.0 * 1024.0 * 1024.0,
            seeders: 1,
            ..TorrentSnapshot::default()
        };
        let output = filter_torrents(
            &groups,
            &[torrent],
            &RuleMatcher::new(rules),
            &MediaSnapshot::none(),
            &ParseOptions::empty(),
            Collect::default(),
        )
        .unwrap();
        assert_eq!(
            output.matches,
            vec![FilterMatch {
                index: 0,
                pri_order: 100
            }]
        );
    }

    #[test]
    fn preserves_lazy_level_parsing_and_reports_first_level_syntax_error() {
        let rules = HashMap::from([(
            "KEEP".to_string(),
            RuleSpec {
                includes: vec!["Movie".to_string()],
                ..RuleSpec::default()
            },
        )]);
        let matcher = RuleMatcher::new(rules);
        let torrent = TorrentSnapshot {
            title: Some("Movie 2026".to_string()),
            ..TorrentSnapshot::default()
        };

        let lazy_group = vec![FilterGroup::new("lazy", "KEEP > (").unwrap()];
        let ok = filter_torrents(
            &lazy_group,
            std::slice::from_ref(&torrent),
            &matcher,
            &MediaSnapshot::none(),
            &ParseOptions::empty(),
            Collect::default(),
        )
        .expect("high priority hit should not parse bad lower level");
        assert_eq!(ok.matches.len(), 1);
        assert_eq!(ok.matches[0].pri_order, 100);

        let bad_first = vec![FilterGroup::new("bad", "( > KEEP").unwrap()];
        assert!(
            filter_torrents(
                &bad_first,
                &[torrent],
                &matcher,
                &MediaSnapshot::none(),
                &ParseOptions::empty(),
                Collect::default(),
            )
            .is_err()
        );
    }

    fn kept(spec: RuleSpec, torrents: &[TorrentSnapshot]) -> crate::FilterResult<Vec<usize>> {
        let matcher = RuleMatcher::new(HashMap::from([("RULE".to_string(), spec)]));
        let groups = [FilterGroup::new("g", "RULE").unwrap()];
        let output = filter_torrents(
            &groups,
            torrents,
            &matcher,
            &MediaSnapshot::none(),
            &ParseOptions::empty(),
            Collect::default(),
        )?;
        Ok(output
            .matches
            .into_iter()
            .map(|found| found.index)
            .collect())
    }

    #[test]
    fn seeders_accept_a_minimum_or_a_closed_range() {
        let counted = |seeders: i64| TorrentSnapshot {
            title: Some("Movie".to_owned()),
            seeders,
            ..TorrentSnapshot::default()
        };
        let torrents = [0, 1, 5, 10, 11].map(counted);
        let kept = |rule: &str| {
            let spec = RuleSpec {
                seeders: Some(rule.to_owned()),
                ..RuleSpec::default()
            };
            kept(spec, &torrents)
        };
        assert_eq!(kept("5").unwrap(), [2, 3, 4]);
        assert_eq!(kept(" 1 - 10 ").unwrap(), [1, 2, 3]);
        assert_eq!(kept("0-0").unwrap(), [0]);
        for wrong in ["10-1", "-5", "5-", "a", "1-2-3", "1.5"] {
            assert!(kept(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_single_size_is_the_lower_bound() {
        let sized = |mib: f64| TorrentSnapshot {
            title: Some("Movie".to_owned()),
            size: mib * 1024.0 * 1024.0,
            ..TorrentSnapshot::default()
        };
        let torrents = [499.0, 500.0, 501.0].map(sized);
        for (rule, expected) in [("500", vec![1, 2]), (" 500.5 ", vec![2]), ("5e2", vec![])] {
            let spec = RuleSpec {
                size_range: Some(rule.to_owned()),
                ..RuleSpec::default()
            };
            assert_eq!(kept(spec, &torrents).unwrap(), expected, "{rule}");
        }
    }

    #[test]
    fn builtin_rules_tell_resolution_and_dynamic_range_apart() {
        let cases = [
            ("4K", "Movie.2026.2160p.BluRay", true),
            ("4K", "Movie 2026 4K WEB-DL", true),
            ("4K", "Movie.2026.3840x2160.HEVC", true),
            ("4K", "Movie.2026.1080p.4K.Remaster.BluRay", false),
            ("4K", "Movie.2026.1080p.14K", false),
            ("4K", "Movie.2026.UHD.BluRay.2160p.1080p.Extras", true),
            ("UHD", "Movie.2026.UHD.BluRay.2160p", true),
            ("UHD", "Movie.2026.1080p.UHD.BluRay.x265", false),
            ("UHD", "Movie.2026.Ultra HD", true),
            ("DOLBY", "Movie.2026.2160p.DV.HDR10", true),
            ("DOLBY", "Movie.2026[DV]", true),
            ("DOLBY", "Movie.2026.DVD", false),
            ("HDR", "Movie.2026.2160p.HLG", true),
            ("HDR", "Movie.2026-HDR-GRP", true),
            ("HDR", "Movie.2026.HDRip", false),
            ("3D", "Movie.2026.3D.1080p", true),
            ("3D", "Movie.2026.1080p.Half-SBS", true),
            ("3D", "某某 3D动画 2026", false),
            ("3D", "Movie.2026.S3D2", false),
        ];
        let matcher = RuleMatcher::new(crate::builtin_rule_set().clone());
        for (rule, title, expected) in cases {
            let torrent = TorrentSnapshot {
                title: Some(title.to_owned()),
                extra_fields: HashMap::from([("title".to_owned(), vec![title.to_owned()])]),
                ..TorrentSnapshot::default()
            };
            let groups = [FilterGroup::new("g", rule).unwrap()];
            let output = filter_torrents(
                &groups,
                &[torrent],
                &matcher,
                &MediaSnapshot::none(),
                &ParseOptions::empty(),
                Collect::default(),
            );
            assert_eq!(
                !output.unwrap().matches.is_empty(),
                expected,
                "{rule} {title}"
            );
        }
    }

    /// 落选的种子说得出是哪个规则组、哪几档、因为哪条规则；被短路的规则和已经通过的规则组不出现。
    #[test]
    fn rejected_torrents_explain_every_level_of_the_failing_group() {
        let rule = |include: &str, exclude: &str| RuleSpec {
            includes: include.split_whitespace().map(str::to_owned).collect(),
            excludes: exclude.split_whitespace().map(str::to_owned).collect(),
            ..RuleSpec::default()
        };
        let matcher = RuleMatcher::new(HashMap::from([
            ("UHD".to_owned(), rule("2160p", "")),
            ("HD".to_owned(), rule("1080p", "")),
            ("CLEAN".to_owned(), rule("", "CAM")),
        ]));
        let groups = [
            FilterGroup::new("画面", "UHD > HD").unwrap(),
            FilterGroup::new("来源", "UHD & CLEAN > HD & CLEAN & !UNKNOWN & !HD").unwrap(),
        ];
        let torrents =
            ["Movie 1080p CAM", "Movie 720p", "Movie 2160p"].map(|title| TorrentSnapshot {
                title: Some(title.to_owned()),
                ..TorrentSnapshot::default()
            });
        let output = filter_torrents(
            &groups,
            &torrents,
            &matcher,
            &MediaSnapshot::none(),
            &ParseOptions::empty(),
            Collect {
                rejections: true,
                ..Collect::default()
            },
        )
        .unwrap();
        assert_eq!(output.matches.len(), 1);
        assert!(output.traces.is_empty());
        let level = |priority, expression: &str, checks: &[(&str, &'static str)]| RejectedLevel {
            priority,
            expression: expression.to_owned(),
            checks: checks
                .iter()
                .map(|(name, verdict)| ((*name).to_owned(), *verdict))
                .collect(),
        };
        let found: Vec<_> = output
            .rejections
            .into_iter()
            .map(|rejection| (rejection.index, rejection.group_name, rejection.levels))
            .collect();
        assert_eq!(
            found,
            [
                (
                    0,
                    "来源".to_owned(),
                    vec![
                        level(1, "UHD & CLEAN", &[("UHD", "未命中包含条件")]),
                        level(
                            2,
                            "HD & CLEAN & !UNKNOWN & !HD",
                            &[("HD", "命中"), ("CLEAN", "命中排除条件")],
                        ),
                    ]
                ),
                (
                    1,
                    "画面".to_owned(),
                    vec![
                        level(1, "UHD", &[("UHD", "未命中包含条件")]),
                        level(2, "HD", &[("HD", "未命中包含条件")]),
                    ]
                ),
            ]
        );
    }
}
