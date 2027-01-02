//! 共享识别客户端（Python `app/adapters/external/server.py` 中 `MoviePilotServerHelper` 的共享识别部分）。
//!
//! - 地址：`MEDIA_RECOGNIZE_SHARE_API`（去空白与末尾 `/`），否则 `MP_SERVER_HOST` + `/recognize/share`；都没有时不发请求。
//! - 请求头：地址与 `MP_SERVER_HOST` 的协议和主机相同时带 `X-MoviePilot-User-Uid`（安装实例标识）与
//!   `USER_AGENT`，POST 另带 `Content-Type: application/json`；自定义地址不带这些头（GET 用 HTTP 客户端默认头）。
//! - 查询（GET，超时 5 秒）：`MEDIA_RECOGNIZE_SHARE` 关闭、没有关键字或无法确定类型时不查询；参数依次为
//!   `keyword`、`type`、`year`（有则带）、`season`（仅电视剧）。命中结果的指纹记入上报去重表。
//! - 上报（POST JSON，超时 2 秒）：去重表（4096 条、24 小时）内的指纹直接视为成功；处于退避期时直接失败；
//!   429/503 按 `Retry-After`（限制在 60–600 秒，默认 300 秒）进入退避；成功（200 且 `code == 0`）记入去重表。
//!
//! 去重表与退避状态在客户端实例内共享（Python 为进程级类属性），时钟用 `tokio::time::Instant`。

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use indexmap::IndexMap;
use mp_http::{Body, ClientOptions, HttpClient, RequestOptions};
use mp_media::text::{py_str, py_type_name, truthy};
use mp_meta::{MediaType, MetaInfo};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::error::RecognizeError;
use crate::identity::{self, normalize_agent_type, type_from_agent, type_to_agent};
use crate::media_info::MediaInfo;

/// 中心服务的共享识别路径。
pub const SHARE_PATH: &str = "/recognize/share";
/// 安装实例标识请求头。
pub const USER_UID_HEADER: &str = "X-MoviePilot-User-Uid";
/// 上报去重表容量。
pub const REPORT_CACHE_MAXSIZE: usize = 4096;
/// 上报去重有效期。
pub const REPORT_CACHE_TTL: Duration = Duration::from_hours(24);
/// 默认退避时长（秒）。
pub const DEFAULT_BACKOFF: f64 = 300.0;
/// 退避下限（秒）。
pub const MIN_BACKOFF: f64 = 60.0;
/// 退避上限（秒）。
pub const MAX_BACKOFF: f64 = 600.0;
/// 触发退避的状态码。
pub const BACKOFF_STATUSES: [u16; 2] = [429, 503];
/// 查询超时。
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// 上报超时。
pub const REPORT_TIMEOUT: Duration = Duration::from_secs(2);

/// 共享识别配置。
#[derive(Debug, Clone)]
pub struct ShareConfig {
    /// `MEDIA_RECOGNIZE_SHARE`
    pub enabled: bool,
    /// `MEDIA_RECOGNIZE_SHARE_API`
    pub share_api: Option<String>,
    /// `MP_SERVER_HOST`
    pub server_host: String,
    /// `USER_AGENT`（发往中心服务时使用）
    pub user_agent: String,
    /// `PROXY`
    pub proxy: Option<String>,
    /// 安装实例标识；`None` 时不带标识头
    pub user_uid: Option<String>,
}

impl ShareConfig {
    /// 由部署配置构造；`app_version` 为带 `v` 前缀的版本号（用于 `USER_AGENT`）。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings, app_version: &str) -> Self {
        Self {
            enabled: settings.media_recognize_share,
            share_api: settings.media_recognize_share_api.clone(),
            server_host: settings.mp_server_host.clone(),
            user_agent: settings.user_agent(app_version),
            proxy: mp_http::proxy_from_settings(settings),
            user_uid: user_unique_id(),
        }
    }
}

/// 安装实例标识（Python `SystemUtils.generate_user_unique_id`）：根目录 `"{st_dev}-{st_ino}"` 的 SHA-256。
///
/// 读取根目录元数据失败时为 `None`（Python 另有按 MAC 地址生成的回退，未移植）。
#[must_use]
pub fn user_unique_id() -> Option<String> {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata("/").ok()?;
    let digest = sha2::Sha256::digest(format!("{}-{}", meta.dev(), meta.ino()).as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    Some(out)
}

/// 共享识别查询结果转成的本地识别参数（`to_recognize_params`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ShareParams {
    /// 媒体类型（`movie`/`tv` 之外为 `None`）
    pub mtype: Option<MediaType>,
    /// 规范来源
    pub media_source: String,
    /// 原生标识
    pub media_id: String,
    /// 季号（原样）
    pub season: Value,
}

/// 上报去重指纹：关键字（折叠空白、小写）、类型、年份、季号、来源、标识。
type Fingerprint = (String, String, String, String, String, String);

#[derive(Debug, Default)]
struct ReportState {
    cache: IndexMap<Fingerprint, Instant>,
    backoff_until: Option<Instant>,
}

/// 共享识别客户端。
#[derive(Debug)]
pub struct ShareClient {
    config: ShareConfig,
    state: Mutex<ReportState>,
}

/// `scheme://netloc` 拆分（Python `urlparse` 的协议与主机部分，协议转小写）。
fn scheme_netloc(url: &str) -> Option<(String, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty()
        || !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let netloc = &rest[..end];
    (!netloc.is_empty()).then(|| (scheme.to_ascii_lowercase(), netloc))
}

fn normalize_keyword(keyword: &str) -> String {
    keyword
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// 指纹中的 `str(value or "")`。
fn text_or_empty(value: Option<&Value>) -> String {
    if truthy(value) {
        py_str(value.unwrap_or(&Value::Null))
    } else {
        String::new()
    }
}

/// `_extract_keyword`：`original_name or name`，去空白后为空时为 `None`。
fn extract_keyword(meta: &MetaInfo) -> Option<String> {
    let keyword = meta
        .original_name
        .clone()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| meta.name());
    let keyword = mp_config::py_strip(&keyword).to_owned();
    (!keyword.is_empty()).then_some(keyword)
}

/// `_extract_media_type`。
fn extract_media_type(
    meta: Option<&MetaInfo>,
    mtype: Option<MediaType>,
    media: Option<&MediaInfo>,
) -> Option<&'static str> {
    if let Some(agent) = mtype.and_then(type_to_agent) {
        return Some(agent);
    }
    if let Some(agent) = media
        .and_then(MediaInfo::media_type)
        .and_then(type_to_agent)
    {
        return Some(agent);
    }
    let meta = meta?;
    if let Some(agent) = type_to_agent(meta.media_type) {
        return Some(agent);
    }
    (meta.begin_season.is_some() || meta.begin_episode.is_some()).then_some("tv")
}

/// Python `int(value)`（整数、截断浮点、布尔、十进制字符串）。
fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| {
            #[allow(clippy::cast_possible_truncation)]
            n.as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.trunc() as i64)
        }),
        Value::Bool(b) => Some(i64::from(*b)),
        Value::String(s) => mp_media::text::parse_py_int(mp_config::py_strip(s)),
        _ => None,
    }
}

/// `_extract_season`：仅电视剧，元数据起始季优先。
fn extract_season(media_type: &str, meta: Option<&MetaInfo>, media: Option<&MediaInfo>) -> Value {
    if media_type != "tv" {
        return Value::Null;
    }
    if let Some(season) = meta.and_then(|m| m.begin_season) {
        return Value::from(season);
    }
    media
        .and_then(MediaInfo::season)
        .and_then(py_int)
        .map_or(Value::Null, Value::from)
}

/// `_extract_year`：元数据年份优先，其次媒体年份，去空白后为空时为 `None`。
fn extract_year(meta: Option<&MetaInfo>, media: Option<&MediaInfo>) -> Option<String> {
    let year = meta
        .and_then(|m| m.year.clone())
        .filter(|year| !year.is_empty())
        .or_else(|| {
            media
                .and_then(MediaInfo::year)
                .filter(|y| truthy(Some(y)))
                .map(py_str)
        })?;
    let year = mp_config::py_strip(&year).to_owned();
    (!year.is_empty()).then_some(year)
}

/// 识别结果的年份是否与资源标的年份一致，电视剧也可以与所在季的年份一致；有一边没有年份时算一致（官方 1ddc9d38e）。
///
/// 按年份找不到时会放宽到同名的其他年份，这种结果不能写进按关键字与年份索引的共享识别。
fn same_year(meta: &MetaInfo, media: &MediaInfo) -> bool {
    let year = |text: &str| {
        mp_config::py_strip(text)
            .chars()
            .take(4)
            .collect::<String>()
    };
    let expected = year(meta.year.as_deref().unwrap_or_default());
    let text = |value: Option<&Value>| value.filter(|v| truthy(Some(v))).map(py_str);
    let actual = year(&text(media.year()).unwrap_or_default());
    if expected.is_empty() || actual.is_empty() || expected == actual {
        return true;
    }
    let season = meta
        .begin_season
        .or_else(|| media.get("season").and_then(Value::as_i64));
    let season = season.filter(|_| media.media_type() == Some(mp_meta::MediaType::Tv));
    season.is_some_and(|season| {
        let years = media.get("season_years");
        let found = years.and_then(|years| years.get(season.to_string()));
        text(found).is_some_and(|text| year(&text) == expected)
    })
}

/// `AttributeError: 'list' object has no attribute 'get'`。
fn attribute_error(value: &Value) -> RecognizeError {
    RecognizeError {
        class: "AttributeError",
        message: format!("'{}' object has no attribute 'get'", py_type_name(value)),
    }
}

impl ShareClient {
    /// 创建。
    #[must_use]
    pub fn new(config: ShareConfig) -> Self {
        Self {
            config,
            state: Mutex::new(ReportState::default()),
        }
    }

    /// 配置。
    #[must_use]
    pub fn config(&self) -> &ShareConfig {
        &self.config
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ReportState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 清空上报去重表与退避状态（`clear_recognize_share_state`）。
    pub fn clear_state(&self) {
        let mut state = self.state();
        state.cache.clear();
        state.backoff_until = None;
    }

    /// 共享识别地址（`recognize_share_url`）。
    #[must_use]
    pub fn share_url(&self) -> Option<String> {
        let custom = self
            .config
            .share_api
            .as_deref()
            .map(mp_config::py_strip)
            .unwrap_or_default();
        if !custom.is_empty() {
            return Some(custom.trim_end_matches('/').to_owned());
        }
        let host = mp_config::py_strip(&self.config.server_host).trim_end_matches('/');
        (!host.is_empty()).then(|| format!("{host}{SHARE_PATH}"))
    }

    /// `is_server_url`：协议与主机都与 `MP_SERVER_HOST` 相同。
    #[must_use]
    pub fn is_server_url(&self, url: &str) -> bool {
        let host = mp_config::py_strip(&self.config.server_host).trim_end_matches('/');
        match (scheme_netloc(mp_config::py_strip(url)), scheme_netloc(host)) {
            (Some(target), Some(server)) => target == server,
            _ => false,
        }
    }

    /// `build_headers`。
    fn headers(&self, url: &str, content_type: Option<&str>) -> Vec<(String, Option<String>)> {
        let mut headers = Vec::new();
        if let Some(content_type) = content_type {
            headers.push(("Content-Type".to_owned(), Some(content_type.to_owned())));
        }
        if self.is_server_url(url) {
            if let Some(uid) = self.config.user_uid.as_deref().filter(|u| !u.is_empty()) {
                headers.push((USER_UID_HEADER.to_owned(), Some(uid.to_owned())));
            }
            headers.push((
                "User-Agent".to_owned(),
                Some(self.config.user_agent.clone()),
            ));
        }
        headers
    }

    fn client(&self, url: &str, content_type: Option<&str>, timeout: Duration) -> HttpClient {
        HttpClient::new(ClientOptions {
            headers: Some(self.headers(url, content_type)),
            proxy: self.config.proxy.clone(),
            timeout: Some(timeout),
            http2: false,
            ..ClientOptions::default()
        })
    }

    /// `_build_recognize_query_params`。
    #[must_use]
    pub fn query_params(
        meta: Option<&MetaInfo>,
        mtype: Option<MediaType>,
        keyword_meta: Option<&MetaInfo>,
    ) -> Option<Vec<(String, Value)>> {
        let keyword = extract_keyword(keyword_meta.or(meta)?)?;
        let media_type = extract_media_type(meta, mtype, None)?;
        let mut params = vec![
            ("keyword".to_owned(), Value::String(keyword)),
            ("type".to_owned(), Value::String(media_type.to_owned())),
        ];
        if let Some(year) = extract_year(meta, None) {
            params.push(("year".to_owned(), Value::String(year)));
        }
        let season = extract_season(media_type, meta, None);
        if !season.is_null() {
            params.push(("season".to_owned(), season));
        }
        Some(params)
    }

    /// `_build_recognize_report_payload`：电影、电视剧共用；缺少关键字、类型或标识时为 `None`。
    #[must_use]
    pub fn report_payload(
        meta: &MetaInfo,
        media: &MediaInfo,
        keyword_meta: Option<&MetaInfo>,
    ) -> Option<Map<String, Value>> {
        let keyword = extract_keyword(keyword_meta.unwrap_or(meta))?;
        let media_type = extract_media_type(Some(meta), None, Some(media))?;
        let identity = media.identity();
        let (source, media_id) = match identity {
            Some((source, id)) => (Value::String(source), id),
            None => return None,
        };
        if !same_year(meta, media) {
            tracing::warn!("识别结果的年份与资源不符，不上报到共享识别：{keyword}");
            return None;
        }
        let title = media
            .title()
            .filter(|t| truthy(Some(t)))
            .cloned()
            .unwrap_or_else(|| Value::String(keyword.clone()));
        let mut payload = Map::new();
        payload.insert("keyword".into(), Value::String(keyword));
        payload.insert("type".into(), Value::String(media_type.to_owned()));
        payload.insert("title".into(), title);
        payload.insert(
            "year".into(),
            extract_year(Some(meta), Some(media)).map_or(Value::Null, Value::String),
        );
        payload.insert(
            "season".into(),
            extract_season(media_type, Some(meta), Some(media)),
        );
        payload.insert("media_source".into(), source);
        payload.insert("media_id".into(), Value::String(media_id));
        Some(payload)
    }

    fn fingerprint(payload: &Map<String, Value>) -> Option<Fingerprint> {
        let keyword = if truthy(payload.get("keyword")) {
            normalize_keyword(&text_or_empty(payload.get("keyword")))
        } else {
            String::new()
        };
        let source =
            mp_config::py_strip(&text_or_empty(payload.get("media_source"))).to_lowercase();
        let media_id = mp_config::py_strip(&text_or_empty(payload.get("media_id"))).to_owned();
        if keyword.is_empty() || source.is_empty() || media_id.is_empty() {
            return None;
        }
        Some((
            keyword,
            mp_config::py_strip(&text_or_empty(payload.get("type"))).to_lowercase(),
            mp_config::py_strip(&text_or_empty(payload.get("year"))).to_owned(),
            payload
                .get("season")
                .cloned()
                .unwrap_or(Value::Null)
                .to_string(),
            source,
            media_id,
        ))
    }

    fn remember(&self, fingerprint: Option<Fingerprint>) {
        let Some(fingerprint) = fingerprint else {
            return;
        };
        let mut state = self.state();
        state.cache.shift_remove(&fingerprint);
        state
            .cache
            .insert(fingerprint, Instant::now() + REPORT_CACHE_TTL);
        while state.cache.len() > REPORT_CACHE_MAXSIZE {
            state.cache.shift_remove_index(0);
        }
    }

    /// 去重命中为 `Some(true)`，退避期内为 `Some(false)`，否则 `None`。
    fn should_skip(&self, fingerprint: Option<&Fingerprint>) -> Option<bool> {
        let now = Instant::now();
        let mut state = self.state();
        if let Some(fingerprint) = fingerprint
            && let Some(index) = state.cache.get_index_of(fingerprint)
        {
            if state.cache[index] > now {
                let last = state.cache.len() - 1;
                state.cache.move_index(index, last);
                return Some(true);
            }
            state.cache.shift_remove_index(index);
        }
        if state.backoff_until.is_some_and(|until| now < until) {
            return Some(false);
        }
        None
    }

    fn apply_backoff(&self, retry_after: Option<&str>) -> f64 {
        let delay = retry_after
            .and_then(|value| mp_config::py_strip(value).parse::<f64>().ok())
            .filter(|value| value.is_finite())
            .map_or(DEFAULT_BACKOFF, |value| {
                value.clamp(MIN_BACKOFF, MAX_BACKOFF)
            });
        let until = Instant::now() + Duration::from_secs_f64(delay);
        let mut state = self.state();
        if state.backoff_until.is_none_or(|current| until > current) {
            state.backoff_until = Some(until);
        }
        delay
    }

    /// `async_query_recognize_share`：返回共享服务的条目（对象），没有有效结果时为 `None`。
    ///
    /// 响应 JSON 顶层或 `data` 字段不是对象时返回错误（Python 抛 `AttributeError`）。
    pub async fn query(
        &self,
        meta: Option<&MetaInfo>,
        mtype: Option<MediaType>,
        keyword_meta: Option<&MetaInfo>,
    ) -> Result<Option<Map<String, Value>>, RecognizeError> {
        if !self.config.enabled {
            return Ok(None);
        }
        let Some(params) = Self::query_params(meta, mtype, keyword_meta) else {
            return Ok(None);
        };
        let Some(url) = self.share_url() else {
            return Ok(None);
        };
        let keyword = params[0].1.clone();
        let options = RequestOptions {
            params: params.iter().map(|(k, v)| (k.clone(), py_str(v))).collect(),
            ..RequestOptions::default()
        };
        let response = self
            .client(&url, None, QUERY_TIMEOUT)
            .request(mp_http::Method::GET, &url, options)
            .await;
        let item = Self::parse_query_response(response.ok(), &keyword)?;
        if let Some(item) = &item {
            self.record_query_hit(&params, item);
        }
        Ok(item)
    }

    fn parse_query_response(
        response: Option<mp_http::Response>,
        keyword: &Value,
    ) -> Result<Option<Map<String, Value>>, RecognizeError> {
        let Some(response) = response else {
            return Ok(None);
        };
        let status = response.status().as_u16();
        if status != 200 {
            tracing::warn!(
                "查询共享媒体识别失败：status={status} message={}",
                response_message(&response)
            );
            return Ok(None);
        }
        let Ok(payload) = response.json::<Value>() else {
            tracing::warn!("解析共享媒体识别响应失败");
            return Ok(None);
        };
        let Value::Object(payload) = payload else {
            return Err(attribute_error(&payload));
        };
        if payload.get("code") != Some(&json!(0)) {
            return Ok(None);
        }
        let data = payload.get("data").filter(|v| truthy(Some(v)));
        let item = match data {
            None => None,
            Some(Value::Object(data)) => data.get("item"),
            Some(other) => return Err(attribute_error(other)),
        };
        let item = item.and_then(Value::as_object).cloned();
        if let Some(item) = &item {
            tracing::info!(
                "共享媒体识别命中：{} - {}",
                py_str(keyword),
                serde_json::Value::Object(item.clone())
            );
        }
        Ok(item)
    }

    /// `_record_recognize_query_hit`。
    fn record_query_hit(&self, params: &[(String, Value)], item: &Map<String, Value>) {
        let Some((source, media_id)) =
            identity::resolve_values(item.get("media_source"), item.get("media_id"))
        else {
            return;
        };
        let param = |key: &str| params.iter().find(|(k, _)| k == key).map(|(_, v)| v);
        let pick = |key: &str| {
            param(key)
                .filter(|v| truthy(Some(v)))
                .or_else(|| item.get(key))
                .cloned()
                .unwrap_or(Value::Null)
        };
        let season = param("season")
            .or_else(|| item.get("season"))
            .cloned()
            .unwrap_or(Value::Null);
        let mut payload = Map::new();
        payload.insert("keyword".into(), pick("keyword"));
        payload.insert("type".into(), pick("type"));
        payload.insert("year".into(), pick("year"));
        payload.insert("season".into(), season);
        payload.insert("media_source".into(), Value::String(source));
        payload.insert("media_id".into(), Value::String(media_id));
        self.remember(Self::fingerprint(&payload));
    }

    /// `async_report_recognize_share`：返回上报是否被确认（去重命中也算成功）。
    pub async fn report(
        &self,
        meta: Option<&MetaInfo>,
        media: Option<&MediaInfo>,
        keyword_meta: Option<&MetaInfo>,
    ) -> bool {
        if !self.config.enabled {
            return false;
        }
        let (Some(meta), Some(media)) = (meta, media) else {
            return false;
        };
        let Some(payload) = Self::report_payload(meta, media, keyword_meta) else {
            return false;
        };
        let fingerprint = Self::fingerprint(&payload);
        if let Some(skipped) = self.should_skip(fingerprint.as_ref()) {
            return skipped;
        }
        let Some(url) = self.share_url() else {
            return false;
        };
        let response = self
            .client(&url, Some("application/json"), REPORT_TIMEOUT)
            .post(&url, Body::Json(Value::Object(payload)))
            .await
            .ok();
        let Some(response) = response else {
            return false;
        };
        let status = response.status().as_u16();
        if BACKOFF_STATUSES.contains(&status) {
            let retry_after = response
                .headers()
                .get("Retry-After")
                .and_then(|value| value.to_str().ok());
            let delay = self.apply_backoff(retry_after);
            #[allow(clippy::cast_possible_truncation)]
            let seconds = delay as i64;
            tracing::warn!(
                "中心共享识别上报触发限流或过载（status={status}），暂停上报 {seconds} 秒"
            );
            return false;
        }
        if status != 200 {
            tracing::warn!(
                "上报共享媒体识别失败：status={status} message={}",
                response_message(&response)
            );
            return false;
        }
        let succeeded = matches!(
            response.json::<Value>(),
            Ok(Value::Object(result)) if result.get("code") == Some(&json!(0))
        );
        if succeeded {
            self.remember(fingerprint);
        }
        succeeded
    }

    /// `to_recognize_params`：条目缺少有效来源或标识时为 `None`。
    #[must_use]
    pub fn to_recognize_params(item: Option<&Map<String, Value>>) -> Option<ShareParams> {
        let item = item?;
        let mtype = normalize_agent_type(item.get("type")).and_then(type_from_agent);
        let (media_source, media_id) =
            identity::resolve_values(item.get("media_source"), item.get("media_id"))?;
        Some(ShareParams {
            mtype,
            media_source,
            media_id,
            season: item.get("season").cloned().unwrap_or(Value::Null),
        })
    }
}

/// `_response_message`：JSON 对象的 `message`，其余为空串。
fn response_message(response: &mp_http::Response) -> String {
    match response.json::<Value>() {
        Ok(Value::Object(payload)) => text_or_empty(payload.get("message")),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(share_api: Option<&str>) -> ShareConfig {
        ShareConfig {
            enabled: true,
            share_api: share_api.map(str::to_owned),
            server_host: "https://mp-server.example/".into(),
            user_agent: "ua".into(),
            proxy: None,
            user_uid: Some("uid".into()),
        }
    }

    #[test]
    fn urls_and_headers() {
        let client = ShareClient::new(config(None));
        assert_eq!(
            client.share_url().as_deref(),
            Some("https://mp-server.example/recognize/share")
        );
        assert!(client.is_server_url("https://mp-server.example/recognize/share"));
        assert!(!client.is_server_url("http://mp-server.example/recognize/share"));
        assert_eq!(client.headers("https://mp-server.example/x", None).len(), 2);
        let custom = ShareClient::new(config(Some(" https://share.example/api/ ")));
        assert_eq!(
            custom.share_url().as_deref(),
            Some("https://share.example/api")
        );
        assert_eq!(
            custom.headers("https://share.example/api", Some("application/json")),
            vec![(
                "Content-Type".to_owned(),
                Some("application/json".to_owned())
            )]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dedupe_and_backoff() {
        let client = ShareClient::new(config(None));
        let payload = json!({"keyword": " Fight  Club ", "type": "movie", "year": 1999, "season": null,
                             "media_source": "themoviedb", "media_id": "550"});
        let fingerprint = ShareClient::fingerprint(payload.as_object().unwrap());
        assert_eq!(
            fingerprint.as_ref().map(|f| (f.0.as_str(), f.2.as_str())),
            Some(("fight club", "1999"))
        );
        assert_eq!(client.should_skip(fingerprint.as_ref()), None);
        client.remember(fingerprint.clone());
        assert_eq!(client.should_skip(fingerprint.as_ref()), Some(true));
        tokio::time::advance(REPORT_CACHE_TTL).await;
        assert_eq!(client.should_skip(fingerprint.as_ref()), None);
        assert!((client.apply_backoff(Some("5")) - MIN_BACKOFF).abs() < f64::EPSILON);
        assert!((client.apply_backoff(Some("x")) - DEFAULT_BACKOFF).abs() < f64::EPSILON);
        assert!((client.apply_backoff(Some("9999")) - MAX_BACKOFF).abs() < f64::EPSILON);
        assert_eq!(client.should_skip(None), Some(false));
        tokio::time::advance(Duration::from_secs(601)).await;
        assert_eq!(client.should_skip(None), None);
        client.clear_state();
    }

    #[test]
    fn params() {
        let item = json!({"type": "电视剧", "media_source": "tmdb", "media_id": 1396, "season": 2});
        let params = ShareClient::to_recognize_params(item.as_object()).unwrap();
        assert_eq!(params.mtype, Some(MediaType::Tv));
        assert_eq!(params.media_source, "themoviedb");
        assert_eq!(params.media_id, "1396");
        assert_eq!(
            ShareClient::to_recognize_params(json!({"media_id": 1}).as_object()),
            None
        );
    }

    #[test]
    fn results_of_another_year_are_not_shared() {
        let media = |kind: &str| {
            let data = json!({
                "type": kind, "title": "片名", "year": "2020", "media_source": "tmdb",
                "media_id": "1", "tmdb_id": 1, "season_years": {"2": "2022"},
            });
            MediaInfo::from_dict(data.as_object().unwrap()).unwrap()
        };
        let options = mp_meta::ParseOptions::empty();
        for (title, kind, shared) in [
            ("Show.2020.1080p.WEB-DL", "电影", true),
            ("Show.1080p.WEB-DL", "电影", true),
            ("Show.2019.1080p.WEB-DL", "电影", false),
            ("Show.S02.2022.1080p.WEB-DL", "电视剧", true),
            ("Show.S01.2022.1080p.WEB-DL", "电视剧", false),
        ] {
            let meta = mp_meta::parse_metainfo(title, None, None, &options);
            let payload = ShareClient::report_payload(&meta, &media(kind), None);
            assert_eq!(payload.is_some(), shared, "{title}");
        }
    }
}
