//! Fanart 图片客户端（Python `app/modules/fanart/__init__.py` 的异步路径）。
//!
//! 电影用 TMDB 标识查询 `movies` 端点；剧集优先 TVDB 标识，缺失时用 TMDB 标识并附带
//! `source=tmdb`。响应按（类型, 标识, 来源, API Key 指纹）缓存元数据缓存期，空图集同样缓存。
//! 普通图片按语言偏好与点赞数挑选：页面展示先看界面语言再看 `FANART_LANG`，刮削反过来，都没有时用 `zh`、`en`。
//! 季图片按季号取服务端首次给出的同名资源，特别篇为 `season-specials-*`。

use std::fmt::Write as _;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};
use std::time::Duration;

use indexmap::IndexMap;
use mp_http::{ClientOptions, HttpClient};
use mp_meta::MediaType;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::artwork::CandidateFilter;
use crate::cache::{TlruCache, seconds};
use crate::text::{Record, parse_py_int, py_str, py_strip, truthy};

/// 请求超时（Python `AsyncRequestUtils(timeout=10)`）。
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 默认服务地址。
pub const DEFAULT_BASE_URL: &str = "https://webservice.fanart.tv/v3";
/// 界面语言（Python `LocaleHelper.get_current_locale()`）。
const CURRENT_LOCALE: &str = "zh-CN";

/// Fanart 图片类型到刮削文件名的映射（`_FANART_NAME_MAP`）。
const NAME_MAP: [(&str, &str); 22] = [
    ("showbackground", "fanart"),
    ("moviebackground", "fanart"),
    ("show4kbackground", "background"),
    ("movie4kbackground", "background"),
    ("hdtvlogo", "logo"),
    ("hdmovielogo", "logo"),
    ("movielogo", "logo"),
    ("clearlogo", "logo"),
    ("tvposter", "poster"),
    ("movieposter", "poster"),
    ("tvthumb", "thumb"),
    ("moviethumb", "thumb"),
    ("tvbanner", "banner"),
    ("moviebanner", "banner"),
    ("hdclearart", "clearart"),
    ("movieart", "clearart"),
    ("hdmovieclearart", "clearart"),
    ("cdart", "cdart"),
    ("moviedisc", "disc"),
    ("seasonposter", "seasonposter"),
    ("seasonthumb", "seasonthumb"),
    ("seasonbanner", "seasonbanner"),
];

/// Fanart 运行配置（Python 每次调用时读取）。
#[derive(Debug, Clone)]
pub struct FanartConfig {
    /// `FANART_ENABLE`
    pub enable: bool,
    /// `FANART_LANG`（逗号分隔）
    pub lang: String,
    /// `FANART_API_KEY`
    pub api_key: String,
    /// `SCRAP_4K_BACKGROUND`
    pub scrap_4k_background: bool,
    /// 系统代理
    pub proxy: Option<String>,
    /// 服务地址（默认 [`DEFAULT_BASE_URL`]）
    pub base_url: String,
    /// 请求超时
    pub timeout: Duration,
}

impl FanartConfig {
    /// 由运行配置构造。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            enable: settings.fanart_enable,
            lang: settings.fanart_lang.clone(),
            api_key: settings.fanart_api_key.clone(),
            scrap_4k_background: settings.scrap_4k_background,
            proxy: mp_http::proxy_from_settings(settings),
            base_url: DEFAULT_BASE_URL.to_owned(),
            timeout: REQUEST_TIMEOUT,
        }
    }
}

/// Fanart 查询用到的媒体字段（Python `MediaInfo` 的子集），图片字段在回填时原地更新。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FanartMedia {
    /// 媒体类型
    pub media_type: Option<MediaType>,
    /// 标题（日志用）
    pub title: Option<String>,
    /// 年份（日志用）
    pub year: Option<String>,
    /// TMDB 标识
    pub tmdb_id: Option<i64>,
    /// TVDB 标识
    pub tvdb_id: Option<i64>,
    /// 海报
    pub poster_path: Option<String>,
    /// 背景图
    pub backdrop_path: Option<String>,
    /// 标志
    pub logo_path: Option<String>,
    /// 标志语言
    pub logo_language: Option<String>,
}

/// 图片清单：刮削文件名 → 下载地址，以及已选图片的语言。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FanartImages {
    /// 文件名 → URL（保持服务端顺序）
    pub images: IndexMap<String, String>,
    /// 文件名 → 语言代码（只记录非季图片且语言非空的条目）
    pub languages: IndexMap<String, String>,
}

/// 图片拿去做什么，决定怎么挑。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// 页面展示
    Display,
    /// 刮削成文件
    Scrape(CandidateFilter),
}

/// 查询参数（Python `__fanart_query` 的三元组）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Query {
    media_type: MediaType,
    id: i64,
    source: &'static str,
}

/// Fanart 客户端。
#[derive(Debug)]
pub struct FanartClient {
    config: RwLock<FanartConfig>,
    cache: Arc<TlruCache<Record>>,
    ttl: Duration,
}

impl FanartClient {
    /// 由配置与缓存创建；`ttl` 为缓存存活期（Python `CONF.meta`）。
    #[must_use]
    pub fn new(config: FanartConfig, cache: Arc<TlruCache<Record>>, ttl: Duration) -> Self {
        Self {
            config: RwLock::new(config),
            cache,
            ttl,
        }
    }

    /// 按运行配置创建，使用全进程共享的缓存（容量 `CONF.fanart`，存活期 `CONF.meta`）。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        static SHARED: OnceLock<Arc<TlruCache<Record>>> = OnceLock::new();
        let conf = settings.conf();
        let cache = SHARED
            .get_or_init(|| Arc::new(TlruCache::new(usize::try_from(conf.fanart).unwrap_or(0))))
            .clone();
        Self::new(
            FanartConfig::from_settings(settings),
            cache,
            seconds(conf.meta),
        )
    }

    /// 替换运行配置（对应 Python 运行时修改配置后的下一次调用）。
    pub fn set_config(&self, config: FanartConfig) {
        *self.config.write().unwrap_or_else(PoisonError::into_inner) = config;
    }

    /// 当前配置副本。
    #[must_use]
    pub fn config(&self) -> FanartConfig {
        self.config
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 清理缓存。
    pub fn clear_cache(&self) {
        self.cache.clear();
    }

    /// `async_obtain_images`：查询图片并回填缺失的海报、背景图与标志；没有图片时返回 `false`
    /// （Python 返回 `None`），已有字段不覆盖。
    pub async fn obtain_images(&self, media: &mut FanartMedia) -> bool {
        let Some(images) = self.fanart_images(media, None, Purpose::Display).await else {
            return false;
        };
        for (name, url) in &images.images {
            let slot = match file_stem(name) {
                "poster" => &mut media.poster_path,
                "background" | "fanart" | "backdrop" => &mut media.backdrop_path,
                "logo" => &mut media.logo_path,
                _ => continue,
            };
            if slot.as_deref().is_some_and(|value| !value.is_empty()) {
                continue;
            }
            *slot = Some(url.clone());
            if file_stem(name) == "logo"
                && let Some(lang) = images.languages.get(name)
            {
                media.logo_language = Some(lang.clone());
            }
        }
        true
    }

    /// `metadata_img`：媒体级或指定季的图片清单，媒体级的海报与背景图先按 `filter` 筛选；分集图片不支持，`episode` 非空时返回 `None`。
    pub async fn metadata_img(
        &self,
        media: &FanartMedia,
        season: Option<i64>,
        episode: Option<i64>,
        filter: CandidateFilter,
    ) -> Option<IndexMap<String, String>> {
        if episode.is_some() {
            return None;
        }
        self.fanart_images(media, season, Purpose::Scrape(filter))
            .await
            .map(|images| images.images)
    }

    /// `__async_obtain_fanart_images`：查询并转换图片清单；关闭、缺少标识或没有图片时为 `None`。
    pub async fn fanart_images(
        &self,
        media: &FanartMedia,
        season: Option<i64>,
        purpose: Purpose,
    ) -> Option<FanartImages> {
        let config = self.config();
        let query = fanart_query(&config, media)?;
        let result = self.request(&config, &query).await;
        let images = extract_images(&config, &result, season, purpose);
        if images.is_none() {
            tracing::warn!(
                "没有获取到 {} 的fanart图片数据",
                media.title.as_deref().unwrap_or("")
            );
        }
        images
    }

    /// `__async_request_fanart`（带缓存）：对象响应原样返回，其余（含连接失败）为空对象。
    async fn request(&self, config: &FanartConfig, query: &Query) -> Record {
        let key = format!(
            "{}\n{}\n{}\n{}",
            crate::tmdb::plan::media_type_value(query.media_type),
            query.id,
            query.source,
            key_token(&config.api_key)
        );
        if !crate::cache::is_fresh()
            && let Some(cached) = self.cache.get(&key)
        {
            return cached;
        }
        let url = fanart_url(config, query);
        let http = HttpClient::new(ClientOptions {
            proxy: config.proxy.clone(),
            timeout: Some(config.timeout),
            ..ClientOptions::default()
        });
        let mut ttl = self.ttl;
        let result = match http.get_json::<Value>(&url).await {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                tracing::debug!("未能获取到 {} 的Fanart图片", query.id);
                Record::new()
            }
            Err(err) => {
                tracing::debug!("未能获取到 {} 的Fanart图片：{err}", query.id);
                ttl = ttl.min(FAILURE_TTL);
                Record::new()
            }
        };
        self.cache.set(&key, result.clone(), ttl);
        result
    }
}

/// 请求失败的结果保留多久：对方恢复后要能很快取到图片。
const FAILURE_TTL: Duration = Duration::from_mins(5);

/// API Key 指纹（SHA-256 前 16 位十六进制），只用于缓存键。
#[must_use]
pub fn key_token(api_key: &str) -> String {
    let digest = Sha256::digest(api_key.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn fanart_query(config: &FanartConfig, media: &FanartMedia) -> Option<Query> {
    if !config.enable {
        return None;
    }
    let by_tmdb = media.tmdb_id.filter(|id| *id != 0);
    let fallback_tvdb = media.tvdb_id.filter(|id| *id != 0);
    if by_tmdb.is_none() && fallback_tvdb.is_none() {
        return None;
    }
    if media.media_type == Some(MediaType::Movie)
        && let Some(id) = media.tmdb_id
    {
        return Some(Query {
            media_type: MediaType::Movie,
            id,
            source: "tmdb",
        });
    }
    if let Some(id) = fallback_tvdb {
        return Some(Query {
            media_type: MediaType::Tv,
            id,
            source: "tvdb",
        });
    }
    if media.media_type == Some(MediaType::Tv)
        && let Some(id) = by_tmdb
    {
        return Some(Query {
            media_type: MediaType::Tv,
            id,
            source: "tmdb",
        });
    }
    tracing::info!(
        "{} 没有tvdbid，无法获取fanart图片",
        media.title.as_deref().unwrap_or("")
    );
    None
}

fn fanart_url(config: &FanartConfig, query: &Query) -> String {
    let base = config.base_url.trim_end_matches('/');
    if query.media_type == MediaType::Movie {
        return format!("{base}/movies/{}?api_key={}", query.id, config.api_key);
    }
    let url = format!("{base}/tv/{}?api_key={}", query.id, config.api_key);
    if query.source == "tmdb" {
        format!("{url}&source=tmdb")
    } else {
        url
    }
}

fn map_name(name: &str) -> String {
    let lower = name.to_lowercase();
    NAME_MAP
        .iter()
        .find(|(key, _)| *key == lower)
        .map_or_else(|| name.to_owned(), |(_, value)| (*value).to_owned())
}

/// `Path(name).stem`。
fn file_stem(name: &str) -> &str {
    match name.rfind('.') {
        Some(index) if index > 0 => &name[..index],
        _ => name,
    }
}

/// `__image_suffix`：URL 路径后缀转小写，`.jpeg` 归一为 `.jpg`，无法识别时用 `.jpg`。
#[must_use]
pub fn image_suffix(url: &str) -> &'static str {
    let without_fragment = url.split('#').next().unwrap_or("");
    let without_query = without_fragment.split('?').next().unwrap_or("");
    let path = match without_query.find("://") {
        Some(index) => {
            let rest = &without_query[index + 3..];
            rest.find('/').map_or("", |slash| &rest[slash..])
        }
        None => without_query,
    };
    let name = path.rsplit('/').next().unwrap_or("");
    let suffix = match name.rfind('.') {
        Some(index) if index > 0 && index + 1 < name.len() => name[index..].to_lowercase(),
        _ => String::new(),
    };
    match suffix.as_str() {
        ".png" => ".png",
        ".webp" => ".webp",
        _ => ".jpg",
    }
}

/// 点赞数（Python `int(x.get("likes", 0))`）；无法解析时按 0 处理（Python 抛 `ValueError`）。
fn likes(image: &Record) -> i64 {
    match image.get("likes") {
        Some(Value::String(text)) => parse_py_int(text).unwrap_or(0),
        Some(Value::Number(number)) => number.as_i64().unwrap_or_else(|| {
            #[allow(clippy::cast_possible_truncation)]
            number.as_f64().map_or(0, |value| value.trunc() as i64)
        }),
        Some(Value::Bool(value)) => i64::from(*value),
        None | Some(_) => 0,
    }
}

/// `__pick_best_image`：按语言偏好取第一个有图片的语言，再按点赞数从高到低；都没有时在全部图片中选。
fn pick_best_image<'a>(
    config: &FanartConfig,
    images: &[&'a Record],
    purpose: Purpose,
) -> Option<&'a Record> {
    let current = py_strip(CURRENT_LOCALE.split('-').next().unwrap_or("")).to_lowercase();
    let configured = config
        .lang
        .split(',')
        .map(py_strip)
        .filter(|lang| !lang.is_empty())
        .map(str::to_owned);
    let mut preferred: Vec<String> = configured.collect();
    // 刮削听用户配置的语言顺序（官方 1eab25af3），页面展示以界面语言为先。
    let place = match purpose {
        Purpose::Display => 0,
        Purpose::Scrape(_) => preferred.len(),
    };
    preferred.insert(place, current);
    preferred.extend(["zh".to_owned(), "en".to_owned()]);
    let best = |candidates: Vec<&'a Record>| {
        let mut candidates = candidates;
        candidates.sort_by_key(|image| std::cmp::Reverse(likes(image)));
        candidates.first().copied()
    };
    for lang in &preferred {
        let matched: Vec<&Record> = images
            .iter()
            .copied()
            .filter(|image| image.get("lang").and_then(Value::as_str) == Some(lang.as_str()))
            .collect();
        if !matched.is_empty() {
            return best(matched);
        }
    }
    best(images.to_vec())
}

/// `__extract_images`：转换为刮削文件名并按季过滤；没有可用数据时为 `None`。
fn extract_images(
    config: &FanartConfig,
    result: &Record,
    season: Option<i64>,
    purpose: Purpose,
) -> Option<FanartImages> {
    if result.is_empty() || result.get("status").and_then(Value::as_str) == Some("error") {
        return None;
    }
    let mut out = FanartImages::default();
    for (name, images) in result {
        let Value::Array(images) = images else {
            continue;
        };
        if images.is_empty() {
            continue;
        }
        let lower = name.to_lowercase();
        if (lower == "show4kbackground" || lower == "movie4kbackground")
            && !config.scrap_4k_background
        {
            continue;
        }
        let image_name = map_name(name);
        let objects: Vec<&Record> = images.iter().filter_map(Value::as_object).collect();
        if let Some(image_type) = image_name.strip_prefix("season") {
            for image in &objects {
                let Some(image_season) = image.get("season").filter(|value| !value.is_null())
                else {
                    continue;
                };
                let season_text = py_str(image_season);
                if let Some(season) = season
                    && season_text != season.to_string()
                {
                    continue;
                }
                let season_image = if image_season.as_str() == Some("0") {
                    format!("season-specials-{image_type}")
                } else {
                    let padding = 2usize.saturating_sub(season_text.chars().count());
                    format!("season{}{season_text}-{image_type}", "0".repeat(padding))
                };
                if let Some(url) = image_url(image) {
                    out.images
                        .entry(format!("{season_image}{}", image_suffix(url)))
                        .or_insert_with(|| url.to_owned());
                }
            }
        } else {
            if season.is_some() {
                continue;
            }
            let mut objects = objects;
            if let Purpose::Scrape(filter) = purpose {
                let kind = if image_name == "fanart" {
                    "backdrop"
                } else {
                    &image_name
                };
                let found = filter.pick(kind, &objects);
                if !found.is_empty() {
                    objects = found;
                }
            }
            let Some(image) = pick_best_image(config, &objects, purpose) else {
                continue;
            };
            if let Some(url) = image_url(image) {
                let filename = format!("{image_name}{}", image_suffix(url));
                out.images.insert(filename.clone(), url.to_owned());
                let lang = image
                    .get("lang")
                    .filter(|value| truthy(Some(value)))
                    .map(py_str)
                    .unwrap_or_default();
                let lang = py_strip(&lang).to_lowercase();
                if !lang.is_empty() {
                    out.languages.insert(filename, lang);
                }
            }
        }
    }
    (!out.images.is_empty()).then_some(out)
}

fn image_url(image: &Record) -> Option<&str> {
    image
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suffix_normalization() {
        assert_eq!(image_suffix("https://a/b/x.JPEG"), ".jpg");
        assert_eq!(image_suffix("https://a/b/x.png?x=1"), ".png");
        assert_eq!(image_suffix("https://a/b/noext"), ".jpg");
        assert_eq!(image_suffix("https://a/b/x.webp"), ".webp");
        assert_eq!(image_suffix("https://a/b/.png"), ".jpg");
    }

    #[test]
    fn key_token_matches_python() {
        // hashlib.sha256(b"").hexdigest()[:16]
        assert_eq!(key_token(""), "e3b0c44298fc1c14");
    }
}
