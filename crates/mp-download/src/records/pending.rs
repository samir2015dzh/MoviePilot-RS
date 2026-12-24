//! 待确认下载的键、脱敏快照与阻塞判断（Python `app/application/download/pending.py` 的规则函数与
//! `app/chain/download/pending.py` 的键构造、序列化与恢复）。
//!
//! 下载器受理了添加请求、但任务确认超时时，下载链写一条待确认记录（[`build_pending_write`]），在保护
//! 窗口（[`DOWNLOAD_PENDING_CONFIRM_TTL_SECONDS`]）内拦住同一目标的替代版本（`pending_*` 判断），
//! 确认后按快照恢复媒体、标题元数据与种子信息补记下载历史（`restore_*`）。

use std::collections::BTreeSet;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_core::pyjson::truncate_chars;
use mp_history::clock::{add_seconds, local_text_at};
use mp_history::download_pending::{DownloadPendingSnapshot, DownloadPendingWrite};
use mp_history::py::{py_int, py_text};
use mp_meta::identity::MUSIC_TYPE;
use mp_meta::{MediaType, MetaInfo, ParseOptions, parse_metainfo};
use serde_json::{Map, Value, json};

use super::failure::torrent_resource_key;
use super::{
    EpisodeSelection, RecordMedia, RecordMeta, RecordTorrent, build_media_key, download_scope,
    sorted_json_sha256, subscribe_json_id,
};

/// 待确认下载的保护窗口（2 小时）：超期且下载器明确在线查不到任务时才释放。
pub const DOWNLOAD_PENDING_CONFIRM_TTL_SECONDS: i64 = 2 * 60 * 60;

/// 从订阅来源 `Subscribe|{JSON}` 解析订阅主键（Python `_parse_subscription_id`）；非订阅来源、格式
/// 异常或 `id` 为布尔时为 `None`。
#[must_use]
pub fn parse_subscription_id(source: Option<&str>) -> Option<i64> {
    let source = source.filter(|text| text.starts_with("Subscribe|"))?;
    match subscribe_json_id(source) {
        Ok(Some(id)) if !id.is_null() && !id.is_boolean() => py_int(&id),
        _ => None,
    }
}

/// 媒体级目标键（Python `_build_pending_target_key`）：有主身份时为 `{类型}:{媒体键}`，否则为
/// `{类型}:{标题}:{年份}`；无类型或无标题时为空串。
#[must_use]
pub fn build_pending_target_key(media: Option<&RecordMedia>) -> String {
    let Some(media) = media else {
        return String::new();
    };
    let media_type = media.type_text();
    if media_type.is_empty() {
        return String::new();
    }
    let identity = media.identity();
    let media_key = build_media_key(
        identity.as_ref().map(|(source, _)| source.as_str()),
        identity.as_ref().map(|(_, id)| id.as_str()),
    );
    if !media_key.is_empty() {
        return format!("{media_type}:{media_key}");
    }
    let title = mp_history::py::strip(media.title.as_deref().unwrap_or_default());
    if title.is_empty() {
        return String::new();
    }
    let year = mp_history::py::strip(media.year.as_deref().unwrap_or_default());
    format!("{media_type}:{title}:{year}")
}

/// 单条待确认提交的稳定唯一键（Python `_build_pending_key`）：目标键、季、排序后的集与哈希、资源键的
/// 排序键 JSON 的 SHA-256。
#[must_use]
pub fn build_pending_key(
    target_key: &str,
    season: Option<i64>,
    episodes: Option<&[i64]>,
    hashes: &[String],
    resource_key: &str,
) -> String {
    let episodes = episodes
        .filter(|items| !items.is_empty())
        .map_or(Value::Null, |items| json!(sorted_unique(items)));
    let hashes: BTreeSet<&str> = hashes.iter().map(String::as_str).collect();
    let payload = json!({
        "target_key": target_key,
        "season": season,
        "episodes": episodes,
        "hashes": hashes.into_iter().collect::<Vec<_>>(),
        "resource": resource_key,
    });
    sorted_json_sha256(&payload)
}

fn sorted_unique(items: &[i64]) -> Vec<i64> {
    items
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// 季集对应关系的 JSON 形式（Python `_serialize_episode_selection`）。
#[must_use]
pub fn serialize_episode_selection(selection: Option<&EpisodeSelection>) -> Value {
    selection.map_or(Value::Null, |item| {
        json!({
            "season": item.season,
            "source_season": item.source_season,
            "episode_map": item
                .episode_map
                .iter()
                .map(|(from, to)| json!([from, to]))
                .collect::<Vec<_>>(),
        })
    })
}

fn strict_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        _ => None,
    }
}

/// 从快照还原季集对应关系（Python `_deserialize_episode_selection`）：`season` 必须是整数（不含布尔），
/// 无效的 `source_season` 视为 `None`，只保留两个整数组成的对应项。
#[must_use]
pub fn deserialize_episode_selection(raw: &Value) -> Option<EpisodeSelection> {
    let Value::Object(raw) = raw else {
        return None;
    };
    let season = strict_int(raw.get("season")?)?;
    let source_season = raw.get("source_season").and_then(strict_int);
    let episode_map = match raw.get("episode_map") {
        Some(Value::Array(pairs)) => pairs
            .iter()
            .filter_map(|pair| match pair {
                Value::Array(items) if items.len() == 2 => {
                    Some((strict_int(&items[0])?, strict_int(&items[1])?))
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    Some(EpisodeSelection {
        season,
        source_season,
        episode_map,
    })
}

/// 电影目标的首条活跃待确认记录（Python `pending_blocks_movie`）。
#[must_use]
pub fn pending_blocks_movie<'a>(
    records: &'a [DownloadPendingSnapshot],
    target_key: &str,
) -> Option<&'a DownloadPendingSnapshot> {
    if target_key.is_empty() {
        return None;
    }
    records
        .iter()
        .find(|record| record.target_key == target_key)
}

/// 电视剧指定季被待确认提交占用的范围（Python `pending_blocked_tv_scope`）：`(整季是否被占用,
/// 被占用的集号)`。
#[must_use]
pub fn pending_blocked_tv_scope(
    records: &[DownloadPendingSnapshot],
    target_key: &str,
    season: i64,
) -> (bool, BTreeSet<i64>) {
    if target_key.is_empty() {
        return (false, BTreeSet::new());
    }
    let mut blocked = BTreeSet::new();
    for record in records {
        if record.target_key != target_key {
            continue;
        }
        let covered = record.covered_seasons();
        if !covered.is_empty() && !covered.contains(&season) {
            continue;
        }
        match record.episodes.as_deref() {
            None | Some([]) => return (true, BTreeSet::new()),
            Some(episodes) => blocked.extend(episodes.iter().copied()),
        }
    }
    (false, blocked)
}

/// 整季或多季候选是否与活跃待确认记录有任何季或集重叠（Python `pending_blocks_tv_seasons`）。
#[must_use]
pub fn pending_blocks_tv_seasons(
    records: &[DownloadPendingSnapshot],
    target_key: &str,
    seasons: &[i64],
) -> bool {
    seasons.iter().any(|season| {
        let (whole, episodes) = pending_blocked_tv_scope(records, target_key, *season);
        whole || !episodes.is_empty()
    })
}

/// 电视剧某季的缺失情况（Python `NotExistMediaInfo` 中扫描用到的字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MissingSeason {
    /// 缺失的集号；空表示整季缺失。
    pub episodes: Vec<i64>,
    /// 总集数。
    pub total_episode: i64,
    /// 起始集号。
    pub start_episode: Option<i64>,
}

/// 分页搜索应暂停继续翻页的目标标识（Python `pending_targets_for_scan`，格式与 `SearchScan.targets`
/// 一致：`movie`、`{季}:season`、`{季}:{集}`）。
#[must_use]
pub fn pending_targets_for_scan(
    records: &[DownloadPendingSnapshot],
    target_key: &str,
    media_type: Option<MediaType>,
    missing_seasons: &[(i64, MissingSeason)],
) -> BTreeSet<String> {
    let mut paused = BTreeSet::new();
    if target_key.is_empty() {
        return paused;
    }
    if media_type == Some(MediaType::Movie) {
        if pending_blocks_movie(records, target_key).is_some() {
            paused.insert("movie".to_owned());
        }
        return paused;
    }
    if media_type != Some(MediaType::Tv) || missing_seasons.is_empty() {
        return paused;
    }
    for (season, info) in missing_seasons {
        let (whole, blocked) = pending_blocked_tv_scope(records, target_key, *season);
        if whole {
            paused.insert(format!("{season}:season"));
            if !info.episodes.is_empty() {
                paused.extend(
                    info.episodes
                        .iter()
                        .map(|episode| format!("{season}:{episode}")),
                );
            } else if info.total_episode != 0 {
                let start = info.start_episode.filter(|start| *start != 0).unwrap_or(1);
                paused.extend(
                    (start..=info.total_episode).map(|episode| format!("{season}:{episode}")),
                );
            }
        } else if !blocked.is_empty() {
            paused.extend(blocked.iter().map(|episode| format!("{season}:{episode}")));
            if info.episodes.is_empty() {
                paused.insert(format!("{season}:season"));
            }
        }
    }
    paused
}

/// 脱敏快照的输入（Python `_serialize_pending_payload` 读取的 `prepared`、`context` 与参数）。
///
/// 不含 Cookie、Passkey 与下载地址：调用方不得把它们放进任何字段。
#[derive(Debug, Clone, Default)]
pub struct PendingPayloadInput<'a> {
    /// 媒体。
    pub media: Option<&'a RecordMedia>,
    /// 媒体分类。
    pub category: Option<&'a str>,
    /// 剧集组。
    pub episode_group: Option<&'a str>,
    /// 背景图（`get_backdrop_image()`）。
    pub backdrop_path: Option<&'a str>,
    /// 海报（`get_poster_image()`）。
    pub poster_path: Option<&'a str>,
    /// 标题元数据。
    pub meta: Option<&'a RecordMeta>,
    /// 种子。
    pub torrent: Option<&'a RecordTorrent>,
    /// 下载目录（POSIX 形式）。
    pub download_dir: &'a str,
    /// 种子顶层目录名。
    pub folder_name: Option<&'a str>,
    /// 种子文件列表。
    pub file_list: &'a [String],
    /// 媒体文件扩展名（含点，小写）；空表示不过滤。
    pub media_extensions: &'a [String],
    /// 本次下载的集数范围文本。
    pub download_episodes: Option<&'a str>,
    /// 调用方请求的目标集号。
    pub episodes: Option<&'a [i64]>,
    /// 种子规则推导的季集依据（有目标集时写入）。
    pub selection: Option<&'a EpisodeSelection>,
    /// 识别词。
    pub custom_words: Option<&'a str>,
    /// 用户名。
    pub username: Option<&'a str>,
    /// 用户 ID（字符串或整数）。
    pub userid: Value,
    /// 通知渠道取值。
    pub channel: Option<&'a str>,
    /// 订阅下载快照（`context.subscription_download`）。
    pub subscription_download: Option<&'a Map<String, Value>>,
    /// 原始媒体快照（`context.origin_media`）。
    pub origin_media: Option<&'a Map<String, Value>>,
    /// 调用方指定的下载器。
    pub downloader: Option<&'a str>,
    /// 是否用户手动指定。
    pub user_specified: bool,
    /// 是否已确认完整覆盖。
    pub confirmed_full_coverage: bool,
    /// 已选集号（`context.selected_episodes`）。
    pub selected_episodes: &'a [i64],
}

/// `pathlib.PurePosixPath(text).suffix`。
fn path_suffix(text: &str) -> &str {
    let name = text
        .split('/')
        .rfind(|part| !part.is_empty() && *part != ".")
        .unwrap_or_default();
    let Some(dot) = name.rfind('.') else {
        return "";
    };
    if name[..dot].chars().all(|c| c == '.') {
        return "";
    }
    &name[dot..]
}

fn opt_str(value: Option<&str>) -> Value {
    value.map_or(Value::Null, Value::from)
}

/// 确认转正结算所需的脱敏快照（Python `_serialize_pending_payload`），键顺序与 Python 相同。
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "按 Python 字段顺序逐项写出，拆开反而难对照"
)]
pub fn serialize_pending_payload(input: &PendingPayloadInput<'_>) -> Map<String, Value> {
    let media = input.media;
    let identity = media.and_then(RecordMedia::identity);
    let meta = input.meta;
    let torrent = input.torrent;
    let file_list: Vec<Value> = input
        .file_list
        .iter()
        .filter(|item| {
            input.media_extensions.is_empty()
                || input
                    .media_extensions
                    .iter()
                    .any(|ext| *ext == path_suffix(item).to_lowercase())
        })
        .map(|item| Value::from(item.as_str()))
        .collect();
    let seasons = match (media, meta) {
        (Some(media), Some(meta)) if media.is_tv() => json!(sorted_unique(&meta.season_list)),
        (Some(media), None) if media.is_tv() => json!([]),
        _ => json!([]),
    };
    let episodes = input.episodes.filter(|items| !items.is_empty());
    let selection = input.selection.filter(|_| episodes.is_some());
    let mut out = Map::new();
    out.insert(
        "media".into(),
        json!({
            "type": media.and_then(|item| item.media_type).map(MediaType::as_str),
            "title": media.and_then(|item| item.title.as_deref()),
            "year": media.and_then(|item| item.year.as_deref()),
            "media_source": identity.as_ref().map(|(source, _)| source.as_str()),
            "media_id": identity.as_ref().map(|(_, id)| id.as_str()),
            "category": opt_str(input.category),
            "episode_group": opt_str(input.episode_group),
            "backdrop_path": opt_str(input.backdrop_path),
            "poster_path": opt_str(input.poster_path),
        }),
    );
    out.insert(
        "meta".into(),
        json!({
            "org_string": meta.and_then(|item| item.org_string.as_deref()),
            "season": meta.map(|item| item.season.as_str()),
            "episode": meta.map(|item| item.episode.as_str()),
            "season_list": meta.map(|item| item.season_list.clone()).unwrap_or_default(),
            "episode_list": meta.map(|item| item.episode_list.clone()).unwrap_or_default(),
        }),
    );
    out.insert(
        "torrent".into(),
        json!({
            "site": torrent.and_then(|item| item.site),
            "site_name": torrent.and_then(|item| item.site_name.as_deref()),
            "title": torrent.and_then(|item| item.title.as_deref()),
            "description": torrent.and_then(|item| item.description.as_deref()),
            "size": torrent.map_or(Value::Null, |item| item.size.clone()),
            "pri_order": torrent.map_or(Value::from(0), |item| item.pri_order.clone()),
        }),
    );
    out.insert("download_dir".into(), Value::from(input.download_dir));
    out.insert("folder_name".into(), opt_str(input.folder_name));
    out.insert("file_list".into(), Value::Array(file_list));
    out.insert("download_episodes".into(), opt_str(input.download_episodes));
    out.insert(
        "episodes".into(),
        episodes.map_or(Value::Null, |items| json!(sorted_unique(items))),
    );
    out.insert("seasons".into(), seasons);
    out.insert(
        "episode_selection".into(),
        serialize_episode_selection(selection),
    );
    out.insert("custom_words".into(), opt_str(input.custom_words));
    out.insert("username".into(), opt_str(input.username));
    out.insert("userid".into(), input.userid.clone());
    out.insert("channel".into(), opt_str(input.channel));
    out.insert(
        "subscription_download".into(),
        input
            .subscription_download
            .map_or(Value::Null, |map| Value::Object(map.clone())),
    );
    out.insert(
        "origin_media".into(),
        input
            .origin_media
            .map_or(Value::Null, |map| Value::Object(map.clone())),
    );
    out.insert(
        "downloader_scope".into(),
        Value::from(download_scope(input.downloader, torrent)),
    );
    out.insert("user_specified".into(), Value::from(input.user_specified));
    out.insert(
        "confirmed_full_coverage".into(),
        Value::from(input.confirmed_full_coverage),
    );
    out.insert(
        "selected_episodes".into(),
        json!(input.selected_episodes.to_vec()),
    );
    out
}

/// 一次“已受理但未确认”提交的输入（Python `_record_unconfirmed_download` 的写入部分）。
#[derive(Debug, Clone)]
pub struct UnconfirmedDownload<'a> {
    /// 媒体。
    pub media: &'a RecordMedia,
    /// 标题元数据。
    pub meta: &'a RecordMeta,
    /// 种子。
    pub torrent: &'a RecordTorrent,
    /// 调用方请求的目标集号。
    pub episodes: Option<&'a [i64]>,
    /// 种子内容解析出的小写 v1/v2 哈希（磁力链无法解析时为空）。
    pub task_hashes: &'a [String],
    /// 业务来源。
    pub source: Option<&'a str>,
    /// 调用方指定的下载器。
    pub downloader: Option<&'a str>,
    /// 下载器返回的实际下载器。
    pub actual_downloader: Option<&'a str>,
    /// 站点配置的下载器（`prepared.site_downloader`）。
    pub site_downloader: Option<&'a str>,
    /// [`serialize_pending_payload`] 的结果。
    pub payload: Map<String, Value>,
}

fn first_nonempty<'a>(values: &[Option<&'a str>]) -> &'a str {
    values
        .iter()
        .flatten()
        .find(|text| !text.is_empty())
        .copied()
        .unwrap_or_default()
}

/// 待确认记录的写入值（Python `_record_unconfirmed_download` 构造的 `DownloadPendingWrite`）；目标键为空
/// 时为 `None`（Python 不写记录）。时间文本为宿主本地 `%Y-%m-%d %H:%M:%S`。
#[must_use]
pub fn build_pending_write(
    input: UnconfirmedDownload<'_>,
    now: Timestamp,
    tz: &TimeZone,
) -> Option<DownloadPendingWrite> {
    let media = input.media;
    let target_key = build_pending_target_key(Some(media));
    if target_key.is_empty() {
        return None;
    }
    let meta = input.meta;
    let mut season = None;
    if media.is_tv() {
        if let [only] = meta.season_list.as_slice() {
            season = Some(*only);
        } else if media.season.is_some() && meta.season_list.is_empty() {
            season = media.season;
        }
    }
    let effective: Option<Vec<i64>> = match input.episodes.filter(|items| !items.is_empty()) {
        Some(items) => Some(sorted_unique(items)),
        None if media.is_tv() && !meta.episode_list.is_empty() => {
            Some(sorted_unique(&meta.episode_list))
        }
        None => None,
    };
    let hashes: Vec<String> = input
        .task_hashes
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let resource_key = torrent_resource_key(Some(input.torrent));
    let pending_key = build_pending_key(
        &target_key,
        season,
        effective.as_deref(),
        &hashes,
        &resource_key,
    );
    let identity = media.identity();
    Some(DownloadPendingWrite {
        pending_key,
        target_key,
        submitted_at: local_text_at(now, tz),
        expires_at: local_text_at(add_seconds(now, DOWNLOAD_PENDING_CONFIRM_TTL_SECONDS), tz),
        media_type: media.media_type.map(|kind| kind.as_str().to_owned()),
        title: media.title.clone(),
        year: media.year.clone(),
        media_source: identity.as_ref().map(|(source, _)| source.clone()),
        media_id: identity.map(|(_, id)| id),
        season: season.and_then(|value| i32::try_from(value).ok()),
        episodes: effective,
        downloader: Some(
            first_nonempty(&[
                input.actual_downloader,
                input.downloader,
                input.site_downloader,
            ])
            .to_owned(),
        ),
        hashes,
        torrent_name: input.torrent.title.clone(),
        source: input
            .source
            .filter(|text| !text.is_empty())
            .map(|text| truncate_chars(text, 1000).to_owned()),
        subscription_id: parse_subscription_id(input.source)
            .and_then(|value| i32::try_from(value).ok()),
        payload: Some(input.payload),
        last_checked_at: None,
    })
}

fn mapping_field<'a>(
    payload: Option<&'a Map<String, Value>>,
    key: &str,
) -> Option<&'a Map<String, Value>> {
    match payload?.get(key) {
        Some(Value::Object(map)) => Some(map),
        _ => None,
    }
}

fn truthy(value: Option<&Value>) -> bool {
    mp_media::text::truthy(value)
}

/// 由快照重建的最小媒体（Python `_restore_media_from_record` 构造的 `MediaInfo`）。
#[derive(Debug, Clone, PartialEq)]
pub struct RestoredMedia {
    /// 类型（无效时为电影）。
    pub media_type: MediaType,
    /// 标题。
    pub title: String,
    /// 年份文本。
    pub year: Option<String>,
    /// 规范化来源。
    pub media_source: Option<String>,
    /// 原生标识。
    pub media_id: Option<String>,
    /// 分类。
    pub category: String,
    /// 剧集组（原样）。
    pub episode_group: Value,
    /// 海报。
    pub poster_path: Option<String>,
    /// 背景图。
    pub backdrop_path: Option<String>,
}

/// 是否为官方版提交的音乐下载。
#[must_use]
pub fn is_music(record: &DownloadPendingSnapshot) -> bool {
    let media = mapping_field(record.payload.as_ref(), "media");
    record.media_type.as_deref() == Some(MUSIC_TYPE)
        || media
            .and_then(|media| media.get("type"))
            .and_then(Value::as_str)
            == Some(MUSIC_TYPE)
}

/// 从待确认记录与快照重建最小媒体（Python `_restore_media_from_record`）。
#[must_use]
pub fn restore_media(record: &DownloadPendingSnapshot) -> RestoredMedia {
    let raw = mapping_field(record.payload.as_ref(), "media");
    let get = |key: &str| raw.and_then(|map| map.get(key));
    let raw_type = if truthy(get("type")) {
        Some(py_text(get("type").unwrap_or(&Value::Null)))
    } else {
        record.media_type.clone().filter(|text| !text.is_empty())
    };
    let media_type = raw_type
        .as_deref()
        .and_then(MediaType::from_zh)
        .unwrap_or(MediaType::Movie);
    let media_source = mp_recognize::identity::normalize_source_value(get("media_source"))
        .or_else(|| record.media_source.clone());
    let media_id_text = if truthy(get("media_id")) {
        py_text(get("media_id").unwrap_or(&Value::Null))
    } else {
        record.media_id.clone().unwrap_or_default()
    };
    let media_id =
        Some(mp_history::py::strip(&media_id_text).to_owned()).filter(|id| !id.is_empty());
    let year = match get("year") {
        Some(value) if !value.is_null() => Some(py_text(value)),
        _ => record.year.clone(),
    };
    let title = if truthy(get("title")) {
        py_text(get("title").unwrap_or(&Value::Null))
    } else {
        record.title.clone().unwrap_or_default()
    };
    let category = if truthy(get("category")) {
        py_text(get("category").unwrap_or(&Value::Null))
    } else {
        String::new()
    };
    let image = |key: &str| truthy(get(key)).then(|| py_text(get(key).unwrap_or(&Value::Null)));
    RestoredMedia {
        media_type,
        title,
        year,
        media_source,
        media_id,
        category,
        episode_group: get("episode_group").cloned().unwrap_or(Value::Null),
        poster_path: image("poster_path"),
        backdrop_path: image("backdrop_path"),
    }
}

/// 从快照重建标题元数据（Python `_restore_meta_from_record`）：按原标题解析后改用媒体类型，并恢复
/// 快照里的季集范围（快照没有时退回记录的季与集）。
#[must_use]
pub fn restore_meta(
    record: &DownloadPendingSnapshot,
    media_type: MediaType,
    options: &ParseOptions,
) -> MetaInfo {
    let raw = mapping_field(record.payload.as_ref(), "meta");
    let raw_org = raw.and_then(|map| map.get("org_string"));
    let org_string = if truthy(raw_org) {
        py_text(raw_org.unwrap_or(&Value::Null))
    } else {
        [record.torrent_name.as_deref(), record.title.as_deref()]
            .into_iter()
            .flatten()
            .find(|text| !text.is_empty())
            .unwrap_or_default()
            .to_owned()
    };
    let mut meta = parse_metainfo(&org_string, None, None, options);
    meta.media_type = media_type;
    match raw.and_then(|map| map.get("season_list")) {
        Some(Value::Array(items)) => {
            let seasons: Vec<i64> = items.iter().filter_map(strict_int).collect();
            if let (Some(first), Some(last)) = (seasons.first(), seasons.last()) {
                meta.begin_season = Some(*first);
                meta.end_season = (seasons.len() > 1).then_some(*last);
            }
        }
        _ => {
            if record.season.is_some() && meta.begin_season.is_none() {
                meta.begin_season = record.season;
            }
        }
    }
    match raw.and_then(|map| map.get("episode_list")) {
        Some(Value::Array(items)) => {
            let episodes: Vec<i64> = items.iter().filter_map(strict_int).collect();
            if !episodes.is_empty() {
                meta.set_episode_list(&episodes);
            }
        }
        _ => {
            if let Some(episodes) = record.episodes.as_deref().filter(|items| !items.is_empty()) {
                meta.set_episode_list(episodes);
            }
        }
    }
    meta
}

/// 由快照重建的非敏感种子信息（Python `_restore_torrent_from_record` 构造的 `TorrentInfo`）。
#[derive(Debug, Clone, PartialEq)]
pub struct RestoredTorrent {
    /// 站点主键（原样）。
    pub site: Value,
    /// 站点名称（原样）。
    pub site_name: Value,
    /// 标题。
    pub title: String,
    /// 副标题（原样）。
    pub description: Value,
    /// 大小（缺失或假值为 0）。
    pub size: Value,
    /// 优先级（缺失或假值为 0）。
    pub pri_order: Value,
}

/// 从快照重建非敏感种子信息（Python `_restore_torrent_from_record`，不含凭据和下载链接）。
#[must_use]
pub fn restore_torrent(record: &DownloadPendingSnapshot) -> RestoredTorrent {
    let raw = mapping_field(record.payload.as_ref(), "torrent");
    let get = |key: &str| raw.and_then(|map| map.get(key));
    let raw_or = |key: &str| get(key).cloned().unwrap_or(Value::Null);
    let truthy_or_zero = |key: &str| {
        if truthy(get(key)) {
            raw_or(key)
        } else {
            Value::from(0)
        }
    };
    let title = if truthy(get("title")) {
        py_text(get("title").unwrap_or(&Value::Null))
    } else {
        record.torrent_name.clone().unwrap_or_default()
    };
    RestoredTorrent {
        site: raw_or("site"),
        site_name: raw_or("site_name"),
        title,
        description: raw_or("description"),
        size: truthy_or_zero("size"),
        pri_order: truthy_or_zero("pri_order"),
    }
}

/// 还原通知渠道（Python `_restore_channel`，`NotificationChannel(str(raw))`）：内置渠道或
/// `platform:` 命名空间扩展值原样返回，假值或无效值为 `None`。
#[must_use]
pub fn restore_channel(raw: Option<&Value>) -> Option<String> {
    if !truthy(raw) {
        return None;
    }
    let text = py_text(raw.unwrap_or(&Value::Null));
    let builtin = matches!(
        text.as_str(),
        "微信" | "微信ClawBot" | "Telegram" | "Web" | "WebAgent"
    );
    (builtin || is_platform_channel(&text)).then_some(text)
}

/// `re.fullmatch(r"platform:[a-z][a-z0-9._-]{0,54}", value)`。
fn is_platform_channel(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("platform:") else {
        return false;
    };
    let mut chars = rest.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && rest.len() <= 55
        && chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

/// 快照里的整数列表（Python `[int(item) for item in raw if isinstance(item, int) and not
/// isinstance(item, bool)]`）；不是列表时为 `None`。
#[must_use]
pub fn strict_int_list(raw: Option<&Value>) -> Option<Vec<i64>> {
    match raw {
        Some(Value::Array(items)) => Some(items.iter().filter_map(strict_int).collect()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_suffix_like_pathlib() {
        assert_eq!(path_suffix("a.MKV"), ".MKV");
        assert_eq!(path_suffix("a."), ".");
        assert_eq!(path_suffix(".mkv"), "");
        assert_eq!(path_suffix("..mkv"), "");
        assert_eq!(path_suffix("dir/x.tar.gz"), ".gz");
        assert_eq!(path_suffix("dir.d/x"), "");
        assert_eq!(path_suffix("x.mkv/"), ".mkv");
        assert_eq!(path_suffix("a/x.mkv/."), ".mkv");
        assert_eq!(path_suffix(""), "");
    }

    #[test]
    fn subscription_id_like_python() {
        assert_eq!(
            parse_subscription_id(Some("Subscribe|{\"id\": 7}")),
            Some(7)
        );
        assert_eq!(
            parse_subscription_id(Some("Subscribe|{\"id\": \" 8 \"}")),
            Some(8)
        );
        assert_eq!(
            parse_subscription_id(Some("Subscribe|{\"id\": true}")),
            None
        );
        assert_eq!(parse_subscription_id(Some("Subscribe|[1]")), None);
        assert_eq!(parse_subscription_id(Some("Manual")), None);
    }
}
