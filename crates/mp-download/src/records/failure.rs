//! 下载失败与重复提交退避的指纹、冷却时长和台账写入值（Python `app/chain/download/failure.py` 的
//! `DownloadFailureOwner`，`app/schemas/download.py` 的 `ExistingTaskRejection`）。
//!
//! 台账 `downloadfailure` 同时记录三类事实，指纹互相隔离：
//!
//! - 普通失败：按媒体、季、集、站点与资源键（[`build_download_failure_fingerprint`]）；
//! - 重复提交退避：订阅重复接受同一资源且没有新增文件时，按订阅与下载器范围记 7 天
//!   （[`build_duplicate_backoff`]）；
//! - 已有任务的拒绝：只用于同一原因持续期间不重复通知（[`build_existing_task_fingerprint`]）。
//!
//! 冷却时长见 [`download_failure_ttl`]。查询与写入由 [`mp_history::download_failure`] 完成。

use std::sync::LazyLock;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_core::pyjson::truncate_chars;
use mp_history::clock::{add_seconds, local_text_at};
use mp_history::download_failure::DownloadFailureWrite;
use mp_history::py::{py_float, py_text};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::pyurl::{first_query_value, urlparse};
use super::{
    EpisodeSelection, RecordMedia, RecordMeta, RecordTorrent, build_media_key, format_ranges,
    is_subscribe_source, sorted_json_sha256, subscribe_json_id,
};

/// 资源失效类失败的冷却（24 小时）。
pub const DOWNLOAD_FAILURE_RESOURCE_TTL_SECONDS: i64 = 24 * 60 * 60;
/// 瞬时失败的冷却（1 小时）。
pub const DOWNLOAD_FAILURE_TRANSIENT_TTL_SECONDS: i64 = 60 * 60;
/// 重复提交退避（7 天，长于订阅重新选源的周期）。
pub const DOWNLOAD_FAILURE_DUPLICATE_TTL_SECONDS: i64 = 7 * 24 * 60 * 60;
/// 重复提交退避写入台账的成因说明。
pub const DOWNLOAD_FAILURE_DUPLICATE_MESSAGE: &str = "下载器已存在同一任务且本次无新增文件明细";
/// 判定为资源失效的错误关键字（与小写后的错误文本比较）。
pub const DOWNLOAD_FAILURE_RESOURCE_ERROR_KEYWORDS: &[&str] = &[
    "无法读取种子文件",
    "无法获取下载地址",
    "种子下载失败",
    "种子数据有误",
    "下载失败黑名单",
    "torrent not found",
    "not found",
    "404",
    "deleted",
    "invalid torrent",
    "专辑资源",
];

/// 下载器中已有同一种子、但不能受理本次请求的原因；取值同时是失败说明的固定开头。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExistingTaskRejection {
    /// 读取不到文件列表。
    FilesUnavailable,
    /// 文件列表里找不到能完整覆盖目标集的视频。
    EpisodesNotFound,
    /// 目标主文件被取消选择。
    FilesCancelled,
    /// 任务已暂停且目标尚未下载完成。
    Paused,
    /// 下载器报告任务出错。
    TaskError,
    /// 读取任务状态失败。
    StateUnavailable,
    /// 追加选择、恢复任务等修改后未能确认。
    NotConfirmed,
}

impl ExistingTaskRejection {
    /// 按 Python 枚举定义顺序列出全部原因。
    pub const ALL: [Self; 7] = [
        Self::FilesUnavailable,
        Self::EpisodesNotFound,
        Self::FilesCancelled,
        Self::Paused,
        Self::TaskError,
        Self::StateUnavailable,
        Self::NotConfirmed,
    ];

    /// 枚举值（失败说明的固定开头）。
    #[must_use]
    pub const fn value(self) -> &'static str {
        match self {
            Self::FilesUnavailable => "已有任务的文件列表暂时无法读取",
            Self::EpisodesNotFound => "已有任务中未找到目标集数",
            Self::FilesCancelled => "已有任务的目标文件已被取消选择",
            Self::Paused => "已有任务已暂停",
            Self::TaskError => "已有任务处于错误状态",
            Self::StateUnavailable => "已有任务的状态暂时无法读取",
            Self::NotConfirmed => "已有任务的修改未能确认",
        }
    }

    /// 有人处理之前反复重试都会得到同样结果（通知静默 24 小时）。
    #[must_use]
    pub const fn is_resource_level(self) -> bool {
        matches!(
            self,
            Self::EpisodesNotFound | Self::FilesCancelled | Self::TaskError
        )
    }

    /// 只针对本次请求的目标集，而不是整个任务。
    #[must_use]
    pub const fn is_target_specific(self) -> bool {
        matches!(self, Self::EpisodesNotFound | Self::FilesCancelled)
    }

    /// 从下载器返回的失败说明识别原因（以枚举值开头）。
    #[must_use]
    pub fn from_message(message: Option<&str>) -> Option<Self> {
        let text = message.unwrap_or_default();
        Self::ALL
            .into_iter()
            .find(|item| text.starts_with(item.value()))
    }

    /// 生成 [`Self::from_message`] 能识别的完整说明。
    #[must_use]
    pub fn describe(self, torrent_hash: &str, detail: &str) -> String {
        format!("{}（任务 {torrent_hash}）：{detail}", self.value())
    }
}

/// 规则读取的提交上下文（Python `Context` 的 `media_info`、`meta_info`、`torrent_info`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct FailureContext<'a> {
    /// 媒体。
    pub media: Option<&'a RecordMedia>,
    /// 标题元数据。
    pub meta: Option<&'a RecordMeta>,
    /// 种子。
    pub torrent: Option<&'a RecordTorrent>,
}

static DAILY_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[当當]天|每天|每日|今日|daily").unwrap());
static DAILY_DOWNLOAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"下载|下載|download").unwrap());
static DAILY_LIMIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"最多|上限|限[额額]|次[数數]|limit|quota").unwrap());
static FREQUENCY_LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"request frequency limit,?\s*please try in\s+(\d+)\s+seconds?").unwrap()
});
static WAIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\d+)\s*(秒|分[钟鐘]?|小[时時]|seconds?|minutes?|hours?)").unwrap()
});
static BRACKET_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[(.*?)](.*)").unwrap());

const RATE_LIMIT_KEYWORDS: &[&str] = &[
    "限流",
    "流控",
    "请求太多",
    "请求过多",
    "请求频繁",
    "请求过于频繁",
    "請求太多",
    "請求過多",
    "請求頻繁",
    "請求過於頻繁",
    "too many requests",
    "rate limit",
];

/// Python `int()` 对正则 `\d+` 捕获的十进制数字（含全角数字）；溢出时饱和。
fn digits_value(text: &str) -> i64 {
    text.chars().fold(0_i64, |acc, c| {
        let digit = c.to_digit(10).or_else(|| {
            let code = u32::from(c);
            (0xFF10..=0xFF19).contains(&code).then(|| code - 0xFF10)
        });
        acc.saturating_mul(10)
            .saturating_add(i64::from(digit.unwrap_or(0)))
    })
}

/// 识别种子下载限流并返回冷却秒数，未知错误为 `None`（Python `app/domain/torrent.py` 的
/// `rate_limit_cooldown`；#53 合并后改为调用 `mp-torrent` 的实现）。
#[must_use]
pub fn rate_limit_cooldown(message: Option<&str>) -> Option<i64> {
    let text = message.unwrap_or_default().to_lowercase();
    if DAILY_WORD.is_match(&text) && DAILY_DOWNLOAD.is_match(&text) && DAILY_LIMIT.is_match(&text) {
        return Some(86400);
    }
    if let Some(captures) = FREQUENCY_LIMIT.captures(&text) {
        return Some(digits_value(&captures[1]).max(1));
    }
    if !RATE_LIMIT_KEYWORDS
        .iter()
        .any(|keyword| text.contains(keyword))
    {
        return None;
    }
    let Some(captures) = WAIT.captures(&text) else {
        return Some(3600);
    };
    let unit = &captures[2];
    let multiplier = if unit.starts_with('小') || unit.starts_with("hour") {
        3600
    } else if unit.starts_with('分') || unit.starts_with("minute") {
        60
    } else {
        1
    };
    Some(
        digits_value(&captures[1])
            .saturating_mul(multiplier)
            .max(3600),
    )
}

/// 不保存敏感下载链接的种子资源键（Python `_torrent_resource_key`）：详情页或下载地址的
/// `id`/`torrentid`/`torrent_id`/`tid`/`hash` 参数，否则主机加路径，都没有时用标题与大小。
#[must_use]
pub fn torrent_resource_key(torrent: Option<&RecordTorrent>) -> String {
    let Some(torrent) = torrent else {
        return String::new();
    };
    for url in [torrent.page_url.as_deref(), torrent.enclosure.as_deref()] {
        let Some(url) = url.filter(|text| !text.is_empty()) else {
            continue;
        };
        let url = BRACKET_PREFIX
            .captures(url)
            .and_then(|captures| captures.get(2))
            .map_or(url, |rest| rest.as_str());
        let Some(parsed) = urlparse(url) else {
            continue;
        };
        for name in ["id", "torrentid", "torrent_id", "tid", "hash"] {
            if let Some(value) = first_query_value(&parsed.query, name) {
                return format!("{}:{name}={value}", parsed.netloc);
            }
        }
        if !parsed.netloc.is_empty() && !parsed.path.is_empty() {
            return format!("{}{}", parsed.netloc, parsed.path);
        }
    }
    let title = torrent.title.as_deref().unwrap_or_default();
    let size = if mp_media::text::truthy(Some(&torrent.size)) {
        py_text(&torrent.size)
    } else {
        String::new()
    };
    format!("title={title}|size={size}")
}

/// 订阅来源的退避范围（Python `_subscription_scope`）：`subscribe:{id}`，`id` 取不到时为完整来源；
/// 非订阅来源为空串。
#[must_use]
pub fn subscription_scope(source: Option<&str>) -> String {
    let Some(source) = source.filter(|text| text.starts_with("Subscribe|")) else {
        return String::new();
    };
    match subscribe_json_id(source) {
        Ok(Some(id)) if !id.is_null() => format!("subscribe:{}", py_text(&id)),
        _ => source.to_owned(),
    }
}

/// 失败记录使用的集数文本（Python `_format_failure_episodes`）。
#[must_use]
pub fn format_failure_episodes(meta: Option<&RecordMeta>) -> Option<String> {
    let meta = meta?;
    if !meta.episode.is_empty() {
        return Some(meta.episode.clone());
    }
    if !meta.episode_list.is_empty() {
        return Some(format_ranges(&meta.episode_list));
    }
    None
}

fn site_text(torrent: &RecordTorrent) -> String {
    match torrent.site {
        Some(site) if site != 0 => site.to_string(),
        _ => torrent.site_name.clone().unwrap_or_default(),
    }
}

/// 普通失败或重复提交退避的资源指纹（Python `_build_download_failure_fingerprint`）；缺少媒体、
/// 种子、类型或资源键时为 `None`。
///
/// 退避指纹不含集数，额外包含订阅范围与下载器范围。
#[must_use]
pub fn build_download_failure_fingerprint(
    context: FailureContext<'_>,
    resource_backoff: bool,
    source: Option<&str>,
    downloader_scope: &str,
) -> Option<String> {
    let media = context.media?;
    let torrent = context.torrent?;
    let identity = media.identity();
    let mut media_key = build_media_key(
        identity.as_ref().map(|(source, _)| source.as_str()),
        identity.as_ref().map(|(_, id)| id.as_str()),
    );
    if media_key.is_empty() {
        media_key = format!(
            "{}:{}",
            media.title.as_deref().unwrap_or("None"),
            media.year.as_deref().unwrap_or("None")
        );
    }
    let season = match context.meta {
        Some(meta) => meta.season.clone(),
        None => media
            .season
            .map(|season| season.to_string())
            .unwrap_or_default(),
    };
    let episodes = if resource_backoff {
        Value::Null
    } else {
        Value::from(format_failure_episodes(context.meta).unwrap_or_default())
    };
    let resource = torrent_resource_key(Some(torrent));
    let media_type = media.type_text();
    if media_type.is_empty() || resource.is_empty() {
        return None;
    }
    let mut payload = Map::new();
    payload.insert("media_type".into(), Value::from(media_type));
    payload.insert("media_key".into(), Value::from(media_key));
    payload.insert("season".into(), Value::from(season));
    payload.insert("episodes".into(), episodes);
    payload.insert("site".into(), Value::from(site_text(torrent)));
    payload.insert("resource".into(), Value::from(resource));
    if resource_backoff {
        payload.insert(
            "subscription".into(),
            Value::from(subscription_scope(source)),
        );
        payload.insert("downloader".into(), Value::from(downloader_scope));
    }
    Some(sorted_json_sha256(&Value::Object(payload)))
}

/// 已有任务拒绝的通知去重指纹（Python `_build_existing_task_fingerprint`）；缺少资源键时为 `None`。
///
/// `selection` 是种子规则对本次上下文推导的季集依据（Python `episode_selection_for_context`），只在
/// 只针对目标的原因、有目标集且有标题元数据和种子时使用。
#[must_use]
pub fn build_existing_task_fingerprint(
    context: FailureContext<'_>,
    downloader_scope: &str,
    episodes: Option<&[i64]>,
    target_specific: bool,
    selection: Option<&EpisodeSelection>,
) -> Option<String> {
    let resource = torrent_resource_key(context.torrent);
    if resource.is_empty() {
        return None;
    }
    let site = context.torrent.map(site_text).unwrap_or_default();
    let mut payload = Map::new();
    payload.insert("kind".into(), Value::from("existing_task"));
    payload.insert("downloader".into(), Value::from(downloader_scope));
    payload.insert("site".into(), Value::from(site));
    payload.insert("resource".into(), Value::from(resource));
    if target_specific {
        let episodes = episodes.filter(|items| !items.is_empty());
        let selection = selection
            .filter(|_| episodes.is_some() && context.meta.is_some() && context.torrent.is_some());
        payload.insert(
            "episodes".into(),
            episodes.map_or_else(|| Value::from("whole"), |items| json!(sorted(items))),
        );
        payload.insert(
            "season".into(),
            selection.map_or_else(
                || {
                    Value::from(
                        context
                            .meta
                            .map(|meta| meta.season.clone())
                            .unwrap_or_default(),
                    )
                },
                |item| Value::from(item.season),
            ),
        );
        payload.insert(
            "episode_map".into(),
            selection.map_or_else(
                || Value::Array(Vec::new()),
                |item| {
                    Value::Array(
                        item.episode_map
                            .iter()
                            .map(|(from, to)| json!([from, to]))
                            .collect(),
                    )
                },
            ),
        );
    }
    Some(sorted_json_sha256(&Value::Object(payload)))
}

fn sorted(items: &[i64]) -> Vec<i64> {
    let mut items = items.to_vec();
    items.sort_unstable();
    items
}

/// 失败冷却时长（Python `_download_failure_ttl`）：限流按站点窗口；已有任务的拒绝按原因分资源级与
/// 瞬时；换票、临时地址失败与核对集数时的空内容按瞬时；资源失效关键字按 24 小时；其余 1 小时。
#[must_use]
pub fn download_failure_ttl(error_msg: Option<&str>, episode_probe: bool) -> i64 {
    if let Some(ttl) = rate_limit_cooldown(error_msg) {
        return ttl;
    }
    if let Some(rejection) = ExistingTaskRejection::from_message(error_msg) {
        return if rejection.is_resource_level() {
            DOWNLOAD_FAILURE_RESOURCE_TTL_SECONDS
        } else {
            DOWNLOAD_FAILURE_TRANSIENT_TTL_SECONDS
        };
    }
    let text = error_msg.unwrap_or_default().to_lowercase();
    if text.starts_with("换票失败：")
        || text.starts_with("临时下载地址失效：")
        || (episode_probe && text.starts_with("种子数据有误"))
    {
        return DOWNLOAD_FAILURE_TRANSIENT_TTL_SECONDS;
    }
    if DOWNLOAD_FAILURE_RESOURCE_ERROR_KEYWORDS
        .iter()
        .any(|keyword| text.contains(keyword))
    {
        return DOWNLOAD_FAILURE_RESOURCE_TTL_SECONDS;
    }
    DOWNLOAD_FAILURE_TRANSIENT_TTL_SECONDS
}

/// 一次失败记录的输入（Python `_record_download_failure` 的参数）。
#[derive(Debug, Clone, Copy, Default)]
pub struct FailureRecordInput<'a> {
    /// 本次提交的上下文。
    pub context: FailureContext<'a>,
    /// 跳过原因说明。
    pub error_msg: Option<&'a str>,
    /// 本次使用的下载器（写入台账展示）。
    pub downloader: Option<&'a str>,
    /// 下载来源。
    pub source: Option<&'a str>,
    /// 目标集号；缺省按标题元数据。
    pub episodes: Option<&'a [i64]>,
    /// 显式冷却秒数；缺省按原因推断。
    pub ttl_seconds: Option<i64>,
    /// 是否为重复提交退避（整包指纹）。
    pub resource_backoff: bool,
    /// 指纹使用的下载器范围；缺省取 `downloader`。
    pub downloader_scope: Option<&'a str>,
    /// 种子规则推导的季集依据（只有已有任务的拒绝使用）。
    pub selection: Option<&'a EpisodeSelection>,
}

/// 台账写入值与本次资源指纹。
#[derive(Debug, Clone, PartialEq)]
pub struct FailureRecord {
    /// 本次记录的资源指纹。
    pub fingerprint: String,
    /// 交给 [`mp_history::download_failure::record_failure`] 的写入值。
    pub write: DownloadFailureWrite,
}

/// 构造一次失败或退避的台账写入值（Python `_record_download_failure` 的写入部分）；缺少身份时为
/// `None`（Python 返回 `None` 且不写台账）。时间文本为宿主本地 `%Y-%m-%d %H:%M:%S`。
#[must_use]
pub fn build_failure_record(
    input: &FailureRecordInput<'_>,
    now: Timestamp,
    tz: &TimeZone,
) -> Option<FailureRecord> {
    let scope = input.downloader_scope.map_or_else(
        || input.downloader.unwrap_or_default().to_owned(),
        str::to_owned,
    );
    let rejection = if input.resource_backoff {
        None
    } else {
        ExistingTaskRejection::from_message(input.error_msg)
    };
    let fingerprint = match rejection {
        Some(rejection) => build_existing_task_fingerprint(
            input.context,
            &scope,
            input.episodes,
            rejection.is_target_specific(),
            input.selection,
        ),
        None => build_download_failure_fingerprint(
            input.context,
            input.resource_backoff,
            input.source,
            &scope,
        ),
    }?;
    let ttl = input
        .ttl_seconds
        .unwrap_or_else(|| download_failure_ttl(input.error_msg, false));
    let media = input.context.media;
    let identity = media.and_then(RecordMedia::identity);
    let meta = input.context.meta;
    let torrent = input.context.torrent;
    let episodes = match input.episodes.filter(|items| !items.is_empty()) {
        Some(items) => Some(format_ranges(items)),
        None => format_failure_episodes(meta),
    };
    let write = DownloadFailureWrite {
        fingerprint: fingerprint.clone(),
        failed_at: local_text_at(now, tz),
        next_retry_at: local_text_at(add_seconds(now, ttl), tz),
        media_type: media
            .and_then(|item| item.media_type)
            .map(|kind| kind.as_str().to_owned()),
        title: media.and_then(|item| item.title.clone()),
        year: media.and_then(|item| item.year.clone()),
        media_source: identity.as_ref().map(|(source, _)| source.clone()),
        media_id: identity.map(|(_, id)| id),
        seasons: meta.map(|item| item.season.clone()),
        episodes,
        site: torrent
            .and_then(|item| item.site)
            .and_then(|site| i32::try_from(site).ok()),
        site_name: torrent.and_then(|item| item.site_name.clone()),
        torrent_id: Some(torrent_resource_key(torrent)),
        torrent_name: torrent.and_then(|item| item.title.clone()),
        torrent_size: torrent.and_then(|item| py_float(&item.size)),
        downloader: input.downloader.map(str::to_owned),
        source: input
            .source
            .filter(|text| !text.is_empty())
            .map(|text| truncate_chars(text, 1000).to_owned()),
        error_message: Some(truncate_chars(input.error_msg.unwrap_or_default(), 1000).to_owned()),
    };
    Some(FailureRecord { fingerprint, write })
}

/// 订阅重复接受且无新增文件时的退避记录（Python `_record_duplicate_download_backoff`）：只对订阅
/// 来源记录，冷却 7 天，原因固定为 [`DOWNLOAD_FAILURE_DUPLICATE_MESSAGE`]。
#[must_use]
pub fn build_duplicate_backoff(
    context: FailureContext<'_>,
    downloader: Option<&str>,
    source: Option<&str>,
    episodes: Option<&[i64]>,
    downloader_scope: &str,
    now: Timestamp,
    tz: &TimeZone,
) -> Option<FailureRecord> {
    if !is_subscribe_source(source) {
        return None;
    }
    build_failure_record(
        &FailureRecordInput {
            context,
            error_msg: Some(DOWNLOAD_FAILURE_DUPLICATE_MESSAGE),
            downloader,
            source,
            episodes,
            ttl_seconds: Some(DOWNLOAD_FAILURE_DUPLICATE_TTL_SECONDS),
            resource_backoff: true,
            downloader_scope: Some(downloader_scope),
            selection: None,
        },
        now,
        tz,
    )
}
