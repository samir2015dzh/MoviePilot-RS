//! TMDB 基础客户端，对应 Python `tmdbv3api.tmdb.TMDb` 的异步路径（`async_request` /
//! `_async_request_obj`）以及各对象类（`Search`、`Find`、`Movie`、`TV`、`Season`、`Episode`、
//! `Person`、`Collection`、`Group`）中实际用到的接口。
//!
//! 请求形状：`https://{domain}/3{action}?api_key={key}&{params}&language={language}`，参数串按
//! Python 的 `%` 拼接原样生成（`params` 为空时出现 `&&`）。响应快照（响应头 + JSON）进入全进程共享的
//! TLRU 缓存：键为 `(方法, 完整 URL, 本地日期)`，业务失败（`success == false`）不缓存，空结果
//! （`results` 为空数组、`/find` 各分组均为空）按 `EMPTY_RESULT_CACHE_TTL` 缓存，其余按元数据缓存期。

use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use mp_http::{ClientOptions, HttpClient, Method, RequestOptions};
use serde_json::Value;

use super::error::{API_KEY_MISSING, CONNECTION_FAILED, RATE_LIMITED, TmdbError};
use crate::cache::{TlruCache, seconds};
use crate::text::{
    invalid_int_message, parse_py_int, path_segment, prefix_chars, py_repr, py_str, py_strip,
    py_type_name, url_quote,
};

/// 请求超时（Python `TMDb._timeout`）。
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// 连接失败后的重试等待（Python `RETRY_BACKOFF_SECONDS`）。
pub const RETRY_BACKOFF: Duration = Duration::from_secs(2);
/// 响应头缺少剩余配额时的默认值。
const DEFAULT_RATE_LIMIT_REMAINING: i64 = 40;
/// `/find` 接口的结果分组。
const FIND_RESULT_KEYS: [&str; 5] = [
    "movie_results",
    "person_results",
    "tv_results",
    "tv_episode_results",
    "tv_season_results",
];

/// 客户端配置，来自运行配置（Python 在 `TMDb.__init__` 时读取）。
#[derive(Debug, Clone)]
pub struct TmdbConfig {
    /// `TMDB_API_KEY`；空串时所有请求报“API Key 未设置”
    pub api_key: String,
    /// 查询语言：调用方指定值，否则 `TMDB_LOCALE`，再否则 `en-US`
    pub language: String,
    /// `TMDB_API_DOMAIN`
    pub domain: String,
    /// 系统代理（`PROXY_HOST`）
    pub proxy: Option<String>,
    /// User-Agent（`NORMAL_USER_AGENT`）
    pub user_agent: String,
    /// 单次请求超时
    pub timeout: Duration,
    /// 连接失败后重试前的等待
    pub retry_backoff: Duration,
    /// 限流时是否等待重置后重试（Python `wait_on_rate_limit`，默认开启）
    pub wait_on_rate_limit: bool,
    /// `TMDB_LOCALE` 原值，用于图片语言回退列表
    pub tmdb_locale: String,
}

impl TmdbConfig {
    /// 由运行配置构造；`language` 为空时依次回退 `TMDB_LOCALE` 与 `en-US`。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings, language: Option<&str>) -> Self {
        let language = [language.unwrap_or(""), settings.tmdb_locale.as_str()]
            .into_iter()
            .find(|value| !value.is_empty())
            .unwrap_or("en-US")
            .to_owned();
        Self {
            api_key: settings.tmdb_api_key.clone(),
            language,
            domain: settings.tmdb_api_domain.clone(),
            proxy: mp_http::proxy_from_settings(settings),
            user_agent: mp_config::NORMAL_USER_AGENT.to_owned(),
            timeout: REQUEST_TIMEOUT,
            retry_backoff: RETRY_BACKOFF,
            wait_on_rate_limit: true,
            tmdb_locale: settings.tmdb_locale.clone(),
        }
    }
}

/// 缓存的响应快照：小写响应头与已解析 JSON。
#[derive(Debug, Clone)]
struct Snapshot {
    headers: Vec<(String, String)>,
    json: Value,
}

/// TMDB 响应缓存（Python `TMDb.request` / `async_request` 上的 `@cached`）。
#[derive(Debug)]
pub struct ResponseCache {
    entries: TlruCache<Snapshot>,
    ttl: Duration,
    empty_ttl: Duration,
}

impl ResponseCache {
    /// 创建缓存：容量 `maxsize`，常规存活期 `ttl`，空结果存活期 `empty_ttl`。
    #[must_use]
    pub fn new(maxsize: usize, ttl: Duration, empty_ttl: Duration) -> Self {
        Self {
            entries: TlruCache::new(maxsize),
            ttl,
            empty_ttl,
        }
    }

    /// 按运行配置创建（`CONF.tmdb`、`CONF.meta`、`EMPTY_RESULT_CACHE_TTL`）。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        let conf = settings.conf();
        Self::new(
            usize::try_from(conf.tmdb).unwrap_or(0),
            seconds(conf.meta),
            seconds(settings.empty_result_cache_ttl),
        )
    }

    /// 全进程共享的缓存（Python 缓存区按函数全局共享，参数在首次创建时确定）。
    pub fn shared(settings: &mp_config::Settings) -> Arc<Self> {
        static SHARED: OnceLock<Arc<ResponseCache>> = OnceLock::new();
        SHARED
            .get_or_init(|| Arc::new(Self::from_settings(settings)))
            .clone()
    }

    /// 清空缓存（`TMDb.cache_clear`）。
    pub fn clear(&self) {
        self.entries.clear();
    }

    fn get(&self, key: &str) -> Option<Snapshot> {
        self.entries.get(key)
    }

    fn put(&self, key: &str, snapshot: &Snapshot) {
        if is_business_failure(&snapshot.json) {
            return;
        }
        let ttl = if is_empty_result(&snapshot.json) {
            self.empty_ttl
        } else {
            self.ttl
        };
        self.entries.set(key, snapshot.clone(), ttl);
    }
}

/// `_is_business_failure_snapshot`：`success` 字段严格为 `false`。
fn is_business_failure(json: &Value) -> bool {
    json.get("success") == Some(&Value::Bool(false))
}

/// `_is_empty_result_snapshot`：`results` 为空数组，或 `/find` 已出现的分组全为空数组。
fn is_empty_result(json: &Value) -> bool {
    let Some(map) = json.as_object() else {
        return false;
    };
    if let Some(Value::Array(results)) = map.get("results") {
        return results.is_empty();
    }
    if map.contains_key("movie_results") && map.contains_key("tv_results") {
        return FIND_RESULT_KEYS
            .iter()
            .filter_map(|key| map.get(*key))
            .all(|value| value.as_array().is_some_and(Vec::is_empty));
    }
    false
}

/// TMDB 基础客户端（可廉价克隆，共享连接与缓存）。
#[derive(Debug, Clone)]
pub struct TmdbClient {
    config: Arc<TmdbConfig>,
    http: Arc<HttpClient>,
    cache: Arc<ResponseCache>,
}

impl TmdbClient {
    /// 由配置与缓存创建。HTTP 客户端与 Python 一致：`NORMAL_USER_AGENT`、系统代理、15 秒超时、
    /// 不使用 HTTP/2。
    #[must_use]
    pub fn new(config: TmdbConfig, cache: Arc<ResponseCache>) -> Self {
        let http = HttpClient::new(ClientOptions {
            ua: Some(config.user_agent.clone()),
            proxy: config.proxy.clone(),
            timeout: Some(config.timeout),
            http2: false,
            ..ClientOptions::default()
        });
        Self {
            config: Arc::new(config),
            http: Arc::new(http),
            cache,
        }
    }

    /// 当前配置。
    #[must_use]
    pub fn config(&self) -> &TmdbConfig {
        &self.config
    }

    /// 查询语言（`TMDb.language`）。
    #[must_use]
    pub fn language(&self) -> &str {
        &self.config.language
    }

    /// 响应缓存。
    #[must_use]
    pub fn cache(&self) -> &Arc<ResponseCache> {
        &self.cache
    }

    fn build_url(&self, action: &str, params: &str) -> String {
        format!(
            "https://{}/3{}?api_key={}&{}&language={}",
            self.config.domain, action, self.config.api_key, params, self.config.language
        )
    }

    /// `_async_request_obj`：发起 GET，处理缓存、限流与业务错误；`key` 非空时取对象中的该字段。
    pub async fn request_obj(
        &self,
        action: &str,
        params: &str,
        key: Option<&str>,
    ) -> Result<Value, TmdbError> {
        if self.config.api_key.is_empty() {
            return Err(TmdbError::Api(API_KEY_MISSING.to_owned()));
        }
        let url = self.build_url(action, params);
        let mut use_cache = true;
        let mut rate_limit_retried = false;
        let snapshot = loop {
            let snapshot = self.request(&url, use_cache).await?;
            let wait = self.rate_limit_wait(&snapshot.headers)?;
            if wait == 0 {
                break snapshot;
            }
            if rate_limit_retried {
                crate::outage::note();
                return Err(TmdbError::Api(RATE_LIMITED.to_owned()));
            }
            tracing::warn!("达到请求频率限制，将在 {wait} 秒后重试...");
            tokio::time::sleep(seconds(wait)).await;
            rate_limit_retried = true;
            use_cache = false;
        };
        let json = snapshot.json;
        validate_json_response(&json)?;
        handle_errors(&json)?;
        match key.filter(|key| !key.is_empty()) {
            Some(key) => match json {
                Value::Object(mut map) => Ok(map.remove(key).unwrap_or(Value::Null)),
                other => Err(TmdbError::Api(format!(
                    "TheMovieDb 返回数据格式异常：期望JSON对象包含字段 {}，实际为{}",
                    mp_config::str_repr(key),
                    py_type_name(&other)
                ))),
            },
            None => Ok(json),
        }
    }

    /// `async_request`（带缓存）：未取得响应时等待后重试一次。
    async fn request(&self, url: &str, use_cache: bool) -> Result<Snapshot, TmdbError> {
        let cache_key = format!("GET\n{url}\n{}", local_date());
        if use_cache
            && !crate::cache::is_fresh()
            && let Some(snapshot) = self.cache.get(&cache_key)
        {
            return Ok(snapshot);
        }
        let mut response = self.request_once(url).await;
        if response.is_none() {
            tracing::debug!(
                "TMDB异步请求失败，等待{:?}后重试一次",
                self.config.retry_backoff
            );
            tokio::time::sleep(self.config.retry_backoff).await;
            response = self.request_once(url).await;
        }
        let Some(response) = response else {
            crate::outage::note();
            return Err(TmdbError::Connection(CONNECTION_FAILED.to_owned()));
        };
        crate::outage::note_status(response.status().as_u16());
        let snapshot = snapshot_response(&response)?;
        self.cache.put(&cache_key, &snapshot);
        Ok(snapshot)
    }

    async fn request_once(&self, url: &str) -> Option<mp_http::Response> {
        match self
            .http
            .request(Method::GET, url, RequestOptions::default())
            .await
        {
            Ok(response) => Some(response),
            Err(err) => {
                tracing::debug!("TMDB 请求失败：{err}");
                None
            }
        }
    }

    /// `_handle_headers` + `_handle_rate_limit`：返回需要等待的秒数。
    fn rate_limit_wait(&self, headers: &[(String, String)]) -> Result<i64, TmdbError> {
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        let remaining = match header("x-ratelimit-remaining") {
            Some(value) => parse_py_int(value)
                .ok_or_else(|| TmdbError::value_error(invalid_int_message(value)))?,
            None => DEFAULT_RATE_LIMIT_REMAINING,
        };
        let reset = match header("x-ratelimit-reset") {
            Some(value) => Some(
                parse_py_int(value)
                    .ok_or_else(|| TmdbError::value_error(invalid_int_message(value)))?,
            ),
            None => None,
        };
        if remaining >= 1 {
            return Ok(0);
        }
        match reset {
            Some(reset) if self.config.wait_on_rate_limit => {
                Ok((reset - jiff::Timestamp::now().as_second()).max(0))
            }
            _ => Err(TmdbError::Api(RATE_LIMITED.to_owned())),
        }
    }

    // ---------------------------------------------------------------- Search

    /// `Search.async_movies`。
    pub async fn search_movies(&self, query: &SearchQuery<'_>) -> Result<Value, TmdbError> {
        let mut params = query.base();
        query.push_adult_region(&mut params);
        if let Some(year) = query.year {
            let _ = write!(params, "&year={year}");
        }
        if let Some(year) = query.release_year {
            let _ = write!(params, "&primary_release_year={year}");
        }
        self.request_obj("/search/movie", &params, Some("results"))
            .await
    }

    /// `Search.async_tv_shows`（`release_year` 对应 `first_air_date_year`）。
    pub async fn search_tv_shows(&self, query: &SearchQuery<'_>) -> Result<Value, TmdbError> {
        let mut params = query.base();
        if let Some(adult) = query.adult {
            let _ = write!(params, "&include_adult={adult}");
        }
        if let Some(year) = query.release_year {
            let _ = write!(params, "&first_air_date_year={year}");
        }
        self.request_obj("/search/tv", &params, Some("results"))
            .await
    }

    /// `Search.async_multi`。
    pub async fn search_multi(&self, query: &SearchQuery<'_>) -> Result<Value, TmdbError> {
        let mut params = query.base();
        query.push_adult_region(&mut params);
        self.request_obj("/search/multi", &params, Some("results"))
            .await
    }

    /// `Search.async_people`。
    pub async fn search_people(&self, query: &SearchQuery<'_>) -> Result<Value, TmdbError> {
        let mut params = query.base();
        query.push_adult_region(&mut params);
        self.request_obj("/search/person", &params, Some("results"))
            .await
    }

    /// `Search.async_collections`。
    pub async fn search_collections(&self, term: &str, page: i64) -> Result<Value, TmdbError> {
        let params = format!("query={}&page={page}", url_quote(term));
        self.request_obj("/search/collection", &params, Some("results"))
            .await
    }

    // ---------------------------------------------------------------- Find

    /// `Find.async_find`：外部标识中的 `/` 转义为 `%2F`。
    pub async fn find(&self, external_id: &str, external_source: &str) -> Result<Value, TmdbError> {
        let action = format!("/find/{}", external_id.replace('/', "%2F"));
        self.request_obj(&action, &format!("external_source={external_source}"), None)
            .await
    }

    /// `Find.async_find_by_imdb_id`。
    pub async fn find_by_imdb_id(&self, imdb_id: &str) -> Result<Value, TmdbError> {
        self.find(imdb_id, "imdb_id").await
    }

    /// `Find.async_find_by_tvdb_id`。
    pub async fn find_by_tvdb_id(&self, tvdb_id: &str) -> Result<Value, TmdbError> {
        self.find(tvdb_id, "tvdb_id").await
    }

    // ---------------------------------------------------------------- Movie / TV

    /// `Movie.async_details`。
    pub async fn movie_details(
        &self,
        movie_id: i64,
        append_to_response: &str,
    ) -> Result<Value, TmdbError> {
        self.request_obj(
            &format!("/movie/{movie_id}"),
            &format!("append_to_response={append_to_response}"),
            None,
        )
        .await
    }

    /// `TV.async_details`。
    pub async fn tv_details(
        &self,
        tv_id: i64,
        append_to_response: &str,
    ) -> Result<Value, TmdbError> {
        self.request_obj(
            &format!("/tv/{tv_id}"),
            &format!("append_to_response={append_to_response}"),
            None,
        )
        .await
    }

    /// `Movie.async_images` / `TV.async_images`。
    pub async fn images(
        &self,
        kind: MediaPath,
        id: i64,
        include_image_language: Option<&str>,
    ) -> Result<Value, TmdbError> {
        let params = include_image_language
            .filter(|value| !value.is_empty())
            .map(|value| format!("include_image_language={value}"))
            .unwrap_or_default();
        self.request_obj(&format!("/{}/{id}/images", kind.segment()), &params, None)
            .await
    }

    /// `Movie.async_similar` / `TV.async_similar`。
    pub async fn similar(&self, kind: MediaPath, id: i64, page: i64) -> Result<Value, TmdbError> {
        self.request_obj(
            &format!("/{}/{id}/similar", kind.segment()),
            &format!("page={page}"),
            Some("results"),
        )
        .await
    }

    /// `Movie.async_recommendations` / `TV.async_recommendations`。
    pub async fn recommendations(
        &self,
        kind: MediaPath,
        id: i64,
        page: i64,
    ) -> Result<Value, TmdbError> {
        self.request_obj(
            &format!("/{}/{id}/recommendations", kind.segment()),
            &format!("page={page}"),
            Some("results"),
        )
        .await
    }

    /// `Movie.async_credits` / `TV.async_credits`。
    pub async fn credits(&self, kind: MediaPath, id: i64) -> Result<Value, TmdbError> {
        self.request_obj(&format!("/{}/{id}/credits", kind.segment()), "", None)
            .await
    }

    /// `Movie.async_keywords`（取 `keywords`）/ `TV.async_keywords`（取 `results`）。
    pub async fn keywords(&self, kind: MediaPath, id: i64) -> Result<Value, TmdbError> {
        let key = match kind {
            MediaPath::Movie => "keywords",
            MediaPath::Tv => "results",
        };
        self.request_obj(&format!("/{}/{id}/keywords", kind.segment()), "", Some(key))
            .await
    }

    /// `Movie.async_alternative_titles`（取 `titles`，可按国家过滤）/ `TV.async_alternative_titles`
    /// （取 `results`，不支持国家参数）。
    pub async fn alternative_titles(
        &self,
        kind: MediaPath,
        id: i64,
        country: Option<&str>,
    ) -> Result<Value, TmdbError> {
        let (params, key) = match kind {
            MediaPath::Movie => (
                country
                    .filter(|value| !value.is_empty())
                    .map(|value| format!("country={value}"))
                    .unwrap_or_default(),
                "titles",
            ),
            MediaPath::Tv => (String::new(), "results"),
        };
        self.request_obj(
            &format!("/{}/{id}/alternative_titles", kind.segment()),
            &params,
            Some(key),
        )
        .await
    }

    /// `Movie.async_translations` / `TV.async_translations`（取 `translations`）。
    pub async fn translations(&self, kind: MediaPath, id: i64) -> Result<Value, TmdbError> {
        self.request_obj(
            &format!("/{}/{id}/translations", kind.segment()),
            "",
            Some("translations"),
        )
        .await
    }

    /// `Movie.async_external_ids` / `TV.async_external_ids`。
    pub async fn external_ids(&self, kind: MediaPath, id: i64) -> Result<Value, TmdbError> {
        self.request_obj(&format!("/{}/{id}/external_ids", kind.segment()), "", None)
            .await
    }

    /// `Movie.async_release_dates`（取 `results`）。
    pub async fn movie_release_dates(&self, movie_id: i64) -> Result<Value, TmdbError> {
        self.request_obj(
            &format!("/movie/{movie_id}/release_dates"),
            "",
            Some("results"),
        )
        .await
    }

    /// `TV.async_content_ratings`（取 `results`）。
    pub async fn tv_content_ratings(&self, tv_id: i64) -> Result<Value, TmdbError> {
        self.request_obj(&format!("/tv/{tv_id}/content_ratings"), "", Some("results"))
            .await
    }

    /// `TV.async_episode_groups`（取 `results`）。
    pub async fn tv_episode_groups(&self, tv_id: i64) -> Result<Value, TmdbError> {
        self.request_obj(&format!("/tv/{tv_id}/episode_groups"), "", Some("results"))
            .await
    }

    /// `TV.async_group_episodes` / `Group.async_details`（取 `groups`）。剧集组编号来自请求，编码为一个路径段；
    /// 编码后仍会改写路径的编号（`.`、`..`）不请求，结果为 `null`。
    pub async fn group_episodes(&self, group_id: &str) -> Result<Value, TmdbError> {
        let Some(group_id) = path_segment(group_id) else {
            return Ok(Value::Null);
        };
        self.request_obj(&format!("/tv/episode_group/{group_id}"), "", Some("groups"))
            .await
    }

    // ---------------------------------------------------------------- Season / Episode

    /// `Season.async_details`。
    pub async fn season_details(
        &self,
        tv_id: i64,
        season_num: i64,
        append_to_response: &str,
    ) -> Result<Value, TmdbError> {
        self.request_obj(
            &format!("/tv/{tv_id}/season/{season_num}"),
            &format!("append_to_response={append_to_response}"),
            None,
        )
        .await
    }

    /// `Episode.async_details`。
    pub async fn episode_details(
        &self,
        tv_id: i64,
        season_num: i64,
        episode_num: i64,
        append_to_response: &str,
    ) -> Result<Value, TmdbError> {
        self.request_obj(
            &format!("/tv/{tv_id}/season/{season_num}/episode/{episode_num}"),
            &format!("append_to_response={append_to_response}"),
            None,
        )
        .await
    }

    // ---------------------------------------------------------------- Person / Collection

    /// `Person.async_details`。
    pub async fn person_details(
        &self,
        person_id: i64,
        append_to_response: &str,
    ) -> Result<Value, TmdbError> {
        self.request_obj(
            &format!("/person/{person_id}"),
            &format!("append_to_response={append_to_response}"),
            None,
        )
        .await
    }

    /// `Person.async_movie_credits`。
    pub async fn person_movie_credits(&self, person_id: i64) -> Result<Value, TmdbError> {
        self.request_obj(&format!("/person/{person_id}/movie_credits"), "", None)
            .await
    }

    /// `Person.async_tv_credits`。
    pub async fn person_tv_credits(&self, person_id: i64) -> Result<Value, TmdbError> {
        self.request_obj(&format!("/person/{person_id}/tv_credits"), "", None)
            .await
    }

    /// `Collection.async_details`（取 `parts`）。
    pub async fn collection_details(&self, collection_id: i64) -> Result<Value, TmdbError> {
        self.request_obj(&format!("/collection/{collection_id}"), "", Some("parts"))
            .await
    }
}

/// 电影或剧集路径段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaPath {
    /// `/movie/...`
    Movie,
    /// `/tv/...`
    Tv,
}

impl MediaPath {
    fn segment(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Tv => "tv",
        }
    }
}

/// 搜索参数（`Search.async_*` 的关键字参数）。
#[derive(Debug, Clone, Copy)]
pub struct SearchQuery<'a> {
    /// 搜索词，按 `urllib.parse.quote` 编码
    pub term: &'a str,
    /// 页码
    pub page: i64,
    /// `include_adult`，`None` 时不带
    pub adult: Option<bool>,
    /// `region`
    pub region: Option<&'a str>,
    /// 电影 `year`
    pub year: Option<&'a str>,
    /// 电影 `primary_release_year` / 剧集 `first_air_date_year`
    pub release_year: Option<&'a str>,
}

impl<'a> SearchQuery<'a> {
    /// 只有搜索词、第 1 页的查询。
    #[must_use]
    pub fn new(term: &'a str) -> Self {
        Self {
            term,
            page: 1,
            adult: None,
            region: None,
            year: None,
            release_year: None,
        }
    }

    fn base(&self) -> String {
        format!("query={}&page={}", url_quote(self.term), self.page)
    }

    fn push_adult_region(&self, params: &mut String) {
        if let Some(adult) = self.adult {
            let _ = write!(params, "&include_adult={adult}");
        }
        if let Some(region) = self.region {
            let _ = write!(params, "&region={}", url_quote(region));
        }
    }
}

/// 本地日期（缓存键的 `_ts`，`YYYYMMDD`）。
fn local_date() -> String {
    jiff::ZonedDateTime::now().strftime("%Y%m%d").to_string()
}

/// `_snapshot_response`：解析 JSON 并校验顶层结构。
fn snapshot_response(response: &mp_http::Response) -> Result<Snapshot, TmdbError> {
    let mut headers: Vec<(String, String)> = Vec::new();
    for (name, value) in response.headers() {
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        let name = name.as_str().to_ascii_lowercase();
        if let Some((_, existing)) = headers.iter_mut().find(|(key, _)| *key == name) {
            existing.push_str(", ");
            existing.push_str(&value);
        } else {
            headers.push((name, value));
        }
    }
    let json = decode_json(response, &headers)?;
    validate_json_response(&json)?;
    Ok(Snapshot { headers, json })
}

/// `_decode_response_json`：UTF-8（允许 BOM）解码后解析 JSON；失败时生成诊断信息。
fn decode_json(
    response: &mp_http::Response,
    headers: &[(String, String)],
) -> Result<Value, TmdbError> {
    let body = response.bytes();
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    let Ok(text) = std::str::from_utf8(body) else {
        return Err(TmdbError::Api(invalid_json_message(
            Some(response.status().as_u16()),
            headers,
            "",
            true,
        )));
    };
    serde_json::from_str(text).map_err(|_| {
        TmdbError::Api(invalid_json_message(
            Some(response.status().as_u16()),
            headers,
            &response.text(),
            false,
        ))
    })
}

/// `_build_invalid_json_message`。
#[must_use]
pub fn invalid_json_message(
    status: Option<u16>,
    headers: &[(String, String)],
    text: &str,
    encoding_error: bool,
) -> String {
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .filter(|value| !value.is_empty())
    };
    let content_type = header("content-type");
    let content_encoding = header("content-encoding");
    let mut preview = String::new();
    if !encoding_error && content_encoding.is_none() {
        let stripped = py_strip(text);
        preview = if stripped.chars().count() > 200 {
            format!("{}...", prefix_chars(stripped, 200))
        } else {
            stripped.to_owned()
        };
    }
    let mut parts = vec!["TheMovieDb 返回数据不是有效JSON".to_owned()];
    if let Some(status) = status {
        parts.push(format!("HTTP状态码：{status}"));
    }
    if let Some(content_type) = content_type {
        parts.push(format!("Content-Type：{content_type}"));
    }
    if let Some(content_encoding) = content_encoding {
        parts.push(format!("Content-Encoding：{content_encoding}"));
    }
    if encoding_error || content_encoding.is_some() {
        parts.push("响应内容编码异常，已省略原始内容".to_owned());
    } else if !preview.is_empty() {
        parts.push(format!("响应内容：{}", mp_config::str_repr(&preview)));
    } else {
        parts.push("响应内容为空".to_owned());
    }
    parts.join("，")
}

/// `_validate_json_response`：顶层必须是对象或数组。
pub fn validate_json_response(json: &Value) -> Result<(), TmdbError> {
    if json.is_object() || json.is_array() {
        return Ok(());
    }
    let mut preview = py_repr(json);
    if preview.chars().count() > 200 {
        preview = format!("{}...", prefix_chars(&preview, 200));
    }
    Err(TmdbError::Api(format!(
        "TheMovieDb 返回数据格式异常：期望JSON对象或数组，实际为{}，内容：{preview}",
        py_type_name(json)
    )))
}

/// `_handle_errors`：`errors` 字段或 `success == false` 转为异常。
fn handle_errors(json: &Value) -> Result<(), TmdbError> {
    let Some(map) = json.as_object() else {
        return Ok(());
    };
    if let Some(errors) = map.get("errors") {
        return Err(TmdbError::Api(py_str(errors)));
    }
    if map.get("success") == Some(&Value::Bool(false)) {
        return Err(match map.get("status_message") {
            Some(message) => TmdbError::Api(py_str(message)),
            None => TmdbError::Python {
                class: "KeyError",
                message: "'status_message'".to_owned(),
            },
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn empty_result_detection() {
        assert!(is_empty_result(&json!({"page": 1, "results": []})));
        assert!(!is_empty_result(&json!({"results": [1]})));
        assert!(is_empty_result(
            &json!({"movie_results": [], "tv_results": []})
        ));
        assert!(!is_empty_result(
            &json!({"movie_results": [], "tv_results": [], "person_results": [1]})
        ));
        assert!(!is_empty_result(&json!({"id": 1})));
        assert!(is_business_failure(&json!({"success": false})));
        assert!(!is_business_failure(&json!({"success": 0})));
    }
}
