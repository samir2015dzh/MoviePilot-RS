//! 待确认与失败记录的业务规则、下载历史成功结算的原子写入（工单 #54）。
//!
//! 持久化在 `mp-history` 的 [`mp_history::download_pending`]、[`mp_history::download_failure`] 与
//! [`mp_history::download_history`]；本模块只放 Python 下载链里与这些表相关的纯规则：
//!
//! - [`pending`]：待确认下载的目标键与唯一键、脱敏快照的序列化与恢复、阻塞判断（Python
//!   `app/application/download/pending.py` 与 `app/chain/download/pending.py` 的序列化部分）。
//! - [`failure`]：失败与退避指纹、已有任务拒绝原因、冷却时长与台账写入值（Python
//!   `app/chain/download/failure.py`、`app/schemas/download.py` 的 `ExistingTaskRejection`）。
//! - [`settlement`]：下载历史、文件明细与 `download.added*` 三个 Outbox 主题同事务写入（Python
//!   `TransactionalChainDurableEventWriter.download_added` 与 `app/application/chain/events.py`）。
//!
//! Rust 还没有 Python 的 `Context`/`TorrentInfo`，规则的输入是调用方（#56 提交链、#57 核对）从领域对象
//! 取出的字段：[`RecordMedia`]、[`RecordMeta`]、[`RecordTorrent`]，以及种子规则（#53）给出的
//! [`EpisodeSelection`]。
//!
//! # 与 Python 版的有意差异
//!
//! - Python `getattr(torrent, "torrent_id"/"info_hash")` 读的是 `TorrentInfo` 上不存在的属性（恒为
//!   `None`），Rust 不提供这两个输入，资源键直接从详情页、下载地址或标题大小构造。
//! - Python `urlparse` 遇到方括号不配对的主机名抛 `ValueError` 中断整次记录；Rust 跳过该地址继续下一个
//!   来源。非 ASCII 主机名的 NFKC 校验同样不做。
//! - 限流冷却 [`failure::rate_limit_cooldown`] 是 `app/domain/torrent.py` 同名函数的本地副本；#53 的
//!   `mp-torrent` 合并后改为调用那边的实现。

pub mod failure;
pub mod pending;
pub mod settlement;

mod pyurl;

use mp_core::pyjson::{self, DumpOptions};
use mp_meta::{MediaType, MetaInfo};
use serde_json::Value;

/// 规则读取的媒体字段（Python `MediaInfo` 上的同名属性）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordMedia {
    /// 媒体类型；`None` 表示对象上没有类型。
    pub media_type: Option<MediaType>,
    /// 标准标题。
    pub title: Option<String>,
    /// 发行年份文本。
    pub year: Option<String>,
    /// 媒体来源（规范值或别名）。
    pub media_source: Option<String>,
    /// 来源原生标识。
    pub media_id: Option<String>,
    /// 媒体上的季号（`MediaInfo.season`）。
    pub season: Option<i64>,
}

impl RecordMedia {
    /// 规范化主身份（Python `resolve_media_identity(media=media)`）。
    #[must_use]
    pub fn identity(&self) -> Option<(String, String)> {
        self.media_source.as_ref()?;
        mp_recognize::identity::resolve_explicit(
            self.media_source.as_deref(),
            self.media_id.as_deref(),
        )
    }

    /// 类型文本（Python `getattr(media.type, "value", media.type)`），无类型时为空串。
    #[must_use]
    pub fn type_text(&self) -> &'static str {
        self.media_type.map_or("", MediaType::as_str)
    }

    /// 是否电视剧。
    #[must_use]
    pub fn is_tv(&self) -> bool {
        self.media_type == Some(MediaType::Tv)
    }
}

/// 规则读取的标题元数据（Python `MetaBase` 的 `org_string`、`season`、`episode`、`season_list`、
/// `episode_list`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordMeta {
    /// 原始标题。
    pub org_string: Option<String>,
    /// 季范围文本（`S01`、`S01-S02`，电影为空串）。
    pub season: String,
    /// 集范围文本（`E01`、`E01-E03`）。
    pub episode: String,
    /// 覆盖的季号。
    pub season_list: Vec<i64>,
    /// 覆盖的集号。
    pub episode_list: Vec<i64>,
}

impl RecordMeta {
    /// 从识别结果取出规则用到的字段。
    #[must_use]
    pub fn from_meta(meta: &MetaInfo) -> Self {
        Self {
            org_string: meta.org_string.clone(),
            season: meta.season(),
            episode: meta.episode(),
            season_list: meta.season_list(),
            episode_list: meta.episode_list(),
        }
    }
}

/// 规则读取的种子字段（Python `TorrentInfo` 的非敏感属性；地址只用于构造资源键，不写入快照）。
#[derive(Debug, Clone, PartialEq)]
pub struct RecordTorrent {
    /// 站点主键。
    pub site: Option<i64>,
    /// 站点名称。
    pub site_name: Option<String>,
    /// 站点配置的下载器。
    pub site_downloader: Option<String>,
    /// 种子标题。
    pub title: Option<String>,
    /// 副标题。
    pub description: Option<String>,
    /// 大小（字节，原样保留整数或浮点）。
    pub size: Value,
    /// 优先级。
    pub pri_order: Value,
    /// 详情页地址。
    pub page_url: Option<String>,
    /// 下载地址或间接配方。
    pub enclosure: Option<String>,
}

impl Default for RecordTorrent {
    fn default() -> Self {
        Self {
            site: None,
            site_name: None,
            site_downloader: None,
            title: None,
            description: None,
            size: Value::from(0.0),
            pri_order: Value::from(0),
            page_url: None,
            enclosure: None,
        }
    }
}

/// 下载目标季与识别阶段确认的季集对应关系（Python `app/domain/torrent.py` 的 `EpisodeSelection`；
/// 由 #53 的种子规则推导，这里只序列化与比较）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EpisodeSelection {
    /// 目标季号。
    pub season: i64,
    /// 种子标题识别修正前的季号。
    pub source_season: Option<i64>,
    /// 标题原集号与目标集号的对应项。
    pub episode_map: Vec<(i64, i64)>,
}

/// 带来源前缀的媒体键（Python `app/schemas/media.py` 的 `build_media_key`）：TMDB 用 `tmdb`，其余用来源值；
/// 来源或标识无效时为空串。
#[must_use]
pub fn build_media_key(media_source: Option<&str>, media_id: Option<&str>) -> String {
    let Some(source) = media_source.and_then(mp_recognize::identity::normalize_source) else {
        return String::new();
    };
    let id = media_id.map_or("", mp_recognize::identity::py_strip);
    if id.is_empty() || id == "0" {
        return String::new();
    }
    let prefix = if source == mp_recognize::identity::TMDB {
        "tmdb"
    } else {
        source.as_str()
    };
    format!("{prefix}:{id}")
}

/// 本次请求指向的下载器范围（Python `_download_scope`）：调用方指定的下载器，否则站点配置的下载器。
#[must_use]
pub fn download_scope(downloader: Option<&str>, torrent: Option<&RecordTorrent>) -> String {
    downloader
        .filter(|name| !name.is_empty())
        .or_else(|| {
            torrent
                .and_then(|item| item.site_downloader.as_deref())
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_default()
        .to_owned()
}

/// 集号格式化为 `E01-E03、E05`（Python `app/domain/episode.py` 的 `format_ranges`）。
#[must_use]
pub fn format_ranges(numbers: &[i64]) -> String {
    match numbers {
        [] => String::new(),
        [single] => format!("E{single:02}"),
        _ => {
            let mut sorted = numbers.to_vec();
            sorted.sort_unstable();
            let mut ranges = Vec::new();
            let mut start = sorted[0];
            let mut end = sorted[0];
            let push = |ranges: &mut Vec<String>, start: i64, end: i64| {
                ranges.push(if start == end {
                    format!("E{start:02}")
                } else {
                    format!("E{start:02}-E{end:02}")
                });
            };
            for &number in &sorted[1..] {
                if end.checked_add(1) == Some(number) {
                    end = number;
                    continue;
                }
                push(&mut ranges, start, end);
                start = number;
                end = number;
            }
            push(&mut ranges, start, end);
            ranges.join("、")
        }
    }
}

/// `hashlib.sha256(json.dumps(value, ensure_ascii=False, sort_keys=True).encode()).hexdigest()`。
#[must_use]
pub(crate) fn sorted_json_sha256(value: &Value) -> String {
    let options = DumpOptions {
        ensure_ascii: false,
        sort_keys: true,
        ..DumpOptions::default()
    };
    let text = pyjson::dumps(value, &options);
    mp_outbox::sha256_hex(text.as_bytes())
}

/// 订阅来源（Python `str(source).startswith("Subscribe|")`）。
#[must_use]
pub fn is_subscribe_source(source: Option<&str>) -> bool {
    source.is_some_and(|text| text.starts_with("Subscribe|"))
}

/// 订阅来源 `Subscribe|{JSON}` 中 JSON 解析后的 `id` 字段；JSON 无效或不是对象时为 `Err`（Python 抛
/// `ValueError`/`AttributeError`）。
pub(crate) fn subscribe_json_id(source: &str) -> Result<Option<Value>, ()> {
    let raw = source.split_once('|').map_or("", |(_, rest)| rest);
    let parsed: Value = serde_json::from_str(raw).map_err(|_| ())?;
    match parsed {
        Value::Object(map) => Ok(map.get("id").cloned()),
        _ => Err(()),
    }
}
