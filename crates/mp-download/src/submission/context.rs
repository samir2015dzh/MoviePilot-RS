//! 下载上下文（Python `app/domain/context.py` 的 `TorrentInfo` 与 `Context`）。
//!
//! [`TorrentInfo`] 与 [`mp_recognize::MediaInfo`] 一样用保持插入顺序的 JSON 对象存全部字段（字段顺序同
//! dataclass 声明），`from_dict` 跳过只读属性、保留未知字段；[`DownloadContext::to_dict`] 对齐
//! `Context.to_dict()`，供 `DownloadAdded` 事件与下载后处理快照使用。

use std::collections::BTreeSet;

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use mp_media::text::{py_str, truthy};
use mp_meta::MetaInfo;
use mp_recognize::MediaInfo;
use serde_json::{Map, Value};

use crate::records::{RecordMedia, RecordMeta, RecordTorrent};

/// `TorrentInfo` 的字段与默认值（dataclass 声明顺序）。
const TORRENT_FIELDS: [(&str, Default); 27] = [
    ("site", Default::Null),
    ("site_name", Default::Null),
    ("site_cookie", Default::Null),
    ("site_ua", Default::Null),
    ("site_proxy", Default::False),
    ("site_order", Default::Zero),
    ("site_downloader", Default::Null),
    ("title", Default::Null),
    ("description", Default::Null),
    ("media_source", Default::Null),
    ("media_id", Default::Null),
    ("enclosure", Default::Null),
    ("page_url", Default::Null),
    ("size", Default::ZeroFloat),
    ("seeders", Default::Zero),
    ("peers", Default::Zero),
    ("grabs", Default::Zero),
    ("pubdate", Default::Null),
    ("date_elapsed", Default::Null),
    ("freedate", Default::Null),
    ("uploadvolumefactor", Default::Null),
    ("downloadvolumefactor", Default::Null),
    ("hit_and_run", Default::False),
    ("labels", Default::List),
    ("pri_order", Default::Zero),
    ("category", Default::Null),
    ("search_resource_id", Default::Null),
];

/// 只读属性（`from_dict` 跳过）。
const TORRENT_PROPERTIES: [&str; 2] = ["freedate_diff", "volume_factor"];

#[derive(Clone, Copy)]
enum Default {
    Null,
    False,
    Zero,
    ZeroFloat,
    List,
}

impl Default {
    fn value(self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::False => Value::Bool(false),
            Self::Zero => Value::from(0),
            Self::ZeroFloat => Value::from(0.0),
            Self::List => Value::Array(Vec::new()),
        }
    }
}

/// 种子搜索结果信息（`TorrentInfo`）。
#[derive(Debug, Clone, PartialEq)]
pub struct TorrentInfo {
    fields: Map<String, Value>,
}

impl std::default::Default for TorrentInfo {
    fn default() -> Self {
        Self::new()
    }
}

fn text(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

impl TorrentInfo {
    /// 空种子信息（`TorrentInfo()`）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            fields: TORRENT_FIELDS
                .iter()
                .map(|(name, default)| ((*name).to_owned(), default.value()))
                .collect(),
        }
    }

    /// `TorrentInfo().from_dict(data)`：跳过只读属性，未知字段保留，再规范化媒体身份。
    #[must_use]
    pub fn from_dict(data: &Map<String, Value>) -> Self {
        let mut torrent = Self::new();
        for (key, value) in data {
            if TORRENT_PROPERTIES.contains(&key.as_str()) {
                continue;
            }
            torrent.fields.insert(key.clone(), value.clone());
        }
        torrent.normalize_identity();
        torrent
    }

    /// `self.media_source, self.media_id = resolve_media_identity(media=self)`。
    fn normalize_identity(&mut self) {
        let identity = mp_recognize::identity::resolve_values(
            self.fields.get("media_source"),
            self.fields.get("media_id"),
        );
        let (source, id) = identity.map_or((Value::Null, Value::Null), |(source, id)| {
            (Value::String(source), Value::String(id))
        });
        self.fields.insert("media_source".into(), source);
        self.fields.insert("media_id".into(), id);
    }

    /// 全部字段。
    #[must_use]
    pub fn fields(&self) -> &Map<String, Value> {
        &self.fields
    }

    /// 字段值。
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.fields.get(name)
    }

    /// 写入字段（动态属性）。
    pub fn set(&mut self, name: &str, value: Value) {
        self.fields.insert(name.to_owned(), value);
    }

    /// 文本字段（非字符串为 `None`）。
    #[must_use]
    pub fn str_field(&self, name: &str) -> Option<String> {
        text(self.fields.get(name))
    }

    /// `site`（整数站点 ID，其他类型为 `None`）。
    #[must_use]
    pub fn site(&self) -> Option<i64> {
        match self.fields.get("site") {
            Some(Value::Number(n)) => n.as_i64(),
            _ => None,
        }
    }

    /// `site_name`。
    #[must_use]
    pub fn site_name(&self) -> Option<String> {
        self.str_field("site_name")
    }

    /// `site_cookie`。
    #[must_use]
    pub fn site_cookie(&self) -> Option<String> {
        self.str_field("site_cookie")
    }

    /// `site_ua`。
    #[must_use]
    pub fn site_ua(&self) -> Option<String> {
        self.str_field("site_ua")
    }

    /// `site_proxy`（Python 真值）。
    #[must_use]
    pub fn site_proxy(&self) -> bool {
        truthy(self.fields.get("site_proxy"))
    }

    /// `site_downloader`。
    #[must_use]
    pub fn site_downloader(&self) -> Option<String> {
        self.str_field("site_downloader")
    }

    /// 设置 `site_downloader`。
    pub fn set_site_downloader(&mut self, downloader: Option<&str>) {
        self.fields.insert(
            "site_downloader".into(),
            downloader.map_or(Value::Null, Value::from),
        );
    }

    /// `title`。
    #[must_use]
    pub fn title(&self) -> Option<String> {
        self.str_field("title")
    }

    /// `description`。
    #[must_use]
    pub fn description(&self) -> Option<String> {
        self.str_field("description")
    }

    /// `enclosure`。
    #[must_use]
    pub fn enclosure(&self) -> Option<String> {
        self.str_field("enclosure")
    }

    /// `page_url`。
    #[must_use]
    pub fn page_url(&self) -> Option<String> {
        self.str_field("page_url")
    }

    /// `category`。
    #[must_use]
    pub fn category(&self) -> Option<String> {
        self.str_field("category")
    }

    /// `get_free_string(upload, download)`：上传、下载倍率对应的促销标签。
    #[must_use]
    pub fn free_string(upload: Option<f64>, download: Option<f64>) -> &'static str {
        let (Some(upload), Some(download)) = (upload, download) else {
            return "未知";
        };
        match format!("{upload:.2} {download:.2}").as_str() {
            "1.00 1.00" => "普通",
            "1.00 0.00" => "免费",
            "2.00 1.00" => "2X",
            "4.00 1.00" => "4X",
            "2.00 0.00" => "2X免费",
            "4.00 0.00" => "4X免费",
            "1.00 0.50" => "50%",
            "2.00 0.50" => "2X 50%",
            "1.00 0.70" => "70%",
            "1.00 0.30" => "30%",
            "1.00 0.75" => "75%",
            "1.00 0.25" => "25%",
            _ => "未知",
        }
    }

    fn float_field(&self, name: &str) -> Option<f64> {
        match self.fields.get(name) {
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        }
    }

    /// `volume_factor`。
    #[must_use]
    pub fn volume_factor(&self) -> &'static str {
        Self::free_string(
            self.float_field("uploadvolumefactor"),
            self.float_field("downloadvolumefactor"),
        )
    }

    /// `freedate_diff`（`format_remaining(freedate)`，按宿主本地时间计算）。
    #[must_use]
    pub fn freedate_diff(&self, now: Timestamp, tz: &TimeZone) -> String {
        let value = self.fields.get("freedate");
        if !truthy(value) {
            return String::new();
        }
        format_remaining(&py_str(value.unwrap_or(&Value::Null)), now, tz)
    }

    /// `to_dict()`：字段（`media_source` 取值、`media_id` 转文本）加 `volume_factor`、`freedate_diff`，
    /// 去掉内部字段 `search_resource_id`。
    #[must_use]
    pub fn to_dict(&self, now: Timestamp, tz: &TimeZone) -> Map<String, Value> {
        let mut out = self.fields.clone();
        if let Some(id) = out.get_mut("media_id")
            && !id.is_null()
        {
            *id = Value::String(py_str(id));
        }
        out.shift_remove("search_resource_id");
        out.insert("volume_factor".into(), Value::from(self.volume_factor()));
        out.insert(
            "freedate_diff".into(),
            Value::from(self.freedate_diff(now, tz)),
        );
        out
    }

    /// 规则读取的种子字段。
    #[must_use]
    pub fn record(&self) -> RecordTorrent {
        RecordTorrent {
            site: self.site(),
            site_name: self.site_name(),
            site_downloader: self.site_downloader(),
            title: self.title(),
            description: self.description(),
            size: self.fields.get("size").cloned().unwrap_or(Value::from(0.0)),
            pri_order: self
                .fields
                .get("pri_order")
                .cloned()
                .unwrap_or(Value::from(0)),
            page_url: self.page_url(),
            enclosure: self.enclosure(),
        }
    }
}

/// `format_remaining(value)`：本地日期时间文本距当前时间的剩余时长；无法解析时原样返回。
#[must_use]
pub fn format_remaining(value: &str, now: Timestamp, tz: &TimeZone) -> String {
    let Ok(target) = DateTime::strptime("%Y-%m-%d %H:%M:%S", value) else {
        return value.to_owned();
    };
    let Ok(target) = tz.to_timestamp(target) else {
        return value.to_owned();
    };
    // Python timedelta：days 向下取整，seconds 为非负余数（微秒舍去）。
    let micros = (target.as_microsecond() - now.as_microsecond()).div_euclid(1_000_000);
    let days = micros.div_euclid(86_400);
    let seconds = micros.rem_euclid(86_400);
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    if days > 0 {
        format!("{days}天{hours}小时{minutes}分钟")
    } else if hours > 0 {
        format!("{hours}小时{minutes}分钟")
    } else if minutes > 0 {
        format!("{minutes}分钟")
    } else {
        String::new()
    }
}

/// 下载上下文（`Context`）：识别信息、媒体信息、种子信息与下载选择结果。
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadContext {
    /// 识别信息。
    pub meta: Option<MetaInfo>,
    /// 媒体信息。
    pub media: Option<MediaInfo>,
    /// 种子信息。
    pub torrent: Option<TorrentInfo>,
    /// 媒体识别失败次数。
    pub media_recognize_fail_count: i64,
    /// 候选资源来源。
    pub resource_source: String,
    /// 候选匹配来源。
    pub match_source: String,
    /// 候选自身是否已识别出有效媒体 ID。
    pub candidate_recognized: bool,
    /// 当前媒体是否为目标媒体回填。
    pub media_info_is_target: bool,
    /// 资源匹配等级。
    pub match_status: Option<String>,
    /// 资源匹配依据。
    pub match_reason: Option<String>,
    /// 允许下载的剧集集合（`None` 不限制）。
    pub allowed_episodes: Option<BTreeSet<i64>>,
    /// 实际提交的剧集集合（`None` 尚未执行下载选择）。
    pub selected_episodes: Option<Vec<i64>>,
    /// 是否确认覆盖完整目标范围。
    pub confirmed_full_coverage: bool,
    /// 订阅提交快照。
    pub subscription_download: Option<Map<String, Value>>,
    /// 主身份转换前的原来源追溯。
    pub origin_media: Option<Map<String, Value>>,
}

impl std::default::Default for DownloadContext {
    fn default() -> Self {
        Self {
            meta: None,
            media: None,
            torrent: None,
            media_recognize_fail_count: 0,
            resource_source: "unknown".into(),
            match_source: "unknown".into(),
            candidate_recognized: false,
            media_info_is_target: false,
            match_status: None,
            match_reason: None,
            allowed_episodes: None,
            selected_episodes: None,
            confirmed_full_coverage: false,
            subscription_download: None,
            origin_media: None,
        }
    }
}

fn opt_text(value: Option<&String>) -> Value {
    value.map_or(Value::Null, |s| Value::String(s.clone()))
}

fn opt_map(value: Option<&Map<String, Value>>) -> Value {
    value.map_or(Value::Null, |m| Value::Object(m.clone()))
}

impl DownloadContext {
    /// 由识别信息、媒体与种子构造（其余取默认值）。
    #[must_use]
    pub fn new(meta: MetaInfo, media: MediaInfo, torrent: TorrentInfo) -> Self {
        Self {
            meta: Some(meta),
            media: Some(media),
            torrent: Some(torrent),
            ..Self::default()
        }
    }

    /// `Context.to_dict()`（元数据与媒体为 `to_dict()` 的 JSON 快照形式）。
    #[must_use]
    pub fn to_dict(&self, now: Timestamp, tz: &TimeZone) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert(
            "meta_info".into(),
            self.meta.as_ref().map_or(Value::Null, |meta| {
                Value::Object(mp_transfer::snapshot::meta_to_dict(meta))
            }),
        );
        out.insert(
            "torrent_info".into(),
            self.torrent
                .as_ref()
                .map_or(Value::Null, |t| Value::Object(t.to_dict(now, tz))),
        );
        out.insert(
            "media_info".into(),
            self.media.as_ref().map_or(Value::Null, |media| {
                Value::Object(mp_transfer::snapshot::media_to_dict(media))
            }),
        );
        out.insert(
            "media_recognize_fail_count".into(),
            Value::from(self.media_recognize_fail_count),
        );
        out.insert(
            "resource_source".into(),
            Value::from(self.resource_source.as_str()),
        );
        out.insert(
            "match_source".into(),
            Value::from(self.match_source.as_str()),
        );
        out.insert(
            "candidate_recognized".into(),
            Value::Bool(self.candidate_recognized),
        );
        out.insert(
            "media_info_is_target".into(),
            Value::Bool(self.media_info_is_target),
        );
        out.insert("match_status".into(), opt_text(self.match_status.as_ref()));
        out.insert("match_reason".into(), opt_text(self.match_reason.as_ref()));
        out.insert(
            "allowed_episodes".into(),
            self.allowed_episodes.as_ref().map_or(Value::Null, |set| {
                Value::from(set.iter().copied().collect::<Vec<_>>())
            }),
        );
        out.insert(
            "selected_episodes".into(),
            self.selected_episodes
                .as_ref()
                .map_or(Value::Null, |items| Value::from(items.clone())),
        );
        out.insert(
            "confirmed_full_coverage".into(),
            Value::Bool(self.confirmed_full_coverage),
        );
        out.insert(
            "subscription_download".into(),
            opt_map(self.subscription_download.as_ref()),
        );
        out.insert("origin_media".into(), opt_map(self.origin_media.as_ref()));
        out
    }
}

/// 媒体年份文本（`str(media.year)`；无年份为 `None`）。
#[must_use]
pub fn media_year(media: &MediaInfo) -> Option<String> {
    match media.year() {
        None | Some(Value::Null) => None,
        Some(value) => Some(py_str(value)),
    }
}

/// 媒体标题（非字符串为 `None`）。
#[must_use]
pub fn media_title(media: &MediaInfo) -> Option<String> {
    text(media.title())
}

/// 媒体文本字段。
#[must_use]
pub fn media_text(media: &MediaInfo, name: &str) -> Option<String> {
    text(media.get(name))
}

/// `title_year` 文本。
#[must_use]
pub fn media_title_year(media: &MediaInfo) -> String {
    match media.title_year() {
        Value::String(s) => s,
        Value::Null => String::new(),
        other => py_str(&other),
    }
}

/// `get_backdrop_image()`：背景图（`original` 换成 `w500`），没有时为空串。
#[must_use]
pub fn backdrop_image(media: &MediaInfo) -> String {
    match media.get("backdrop_path") {
        Some(value) if truthy(Some(value)) => py_str(value).replace("original", "w500"),
        _ => String::new(),
    }
}

/// `get_poster_image()`：海报（`original` 换成 `w500`），没有时为空串。
#[must_use]
pub fn poster_image(media: &MediaInfo) -> String {
    match media.get("poster_path") {
        Some(value) if truthy(Some(value)) => py_str(value).replace("original", "w500"),
        _ => String::new(),
    }
}

/// `get_message_image()`：优先背景图，再回退海报。
#[must_use]
pub fn message_image(media: &MediaInfo) -> String {
    let backdrop = backdrop_image(media);
    if backdrop.is_empty() {
        poster_image(media)
    } else {
        backdrop
    }
}

/// 媒体季号（整数，非整数为 `None`）。
#[must_use]
pub fn media_season(media: &MediaInfo) -> Option<i64> {
    match media.season() {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    }
}

/// 规则读取的媒体字段。
#[must_use]
pub fn record_media(media: &MediaInfo) -> RecordMedia {
    RecordMedia {
        media_type: media.media_type(),
        title: media_title(media),
        year: media_year(media),
        media_source: media.media_source().map(str::to_owned),
        media_id: media.media_id().map(str::to_owned),
        season: media_season(media),
    }
}

/// 规则读取的标题元数据。
#[must_use]
pub fn record_meta(meta: &MetaInfo) -> RecordMeta {
    RecordMeta::from_meta(meta)
}
