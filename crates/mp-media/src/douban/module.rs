//! 豆瓣识别模块（Python `app/modules/douban/__init__.py` 的 `DoubanModule` 异步路径）。
//!
//! 返回值约定：Python 返回 `MediaInfo`/`MediaPerson` 的地方，这里返回豆瓣原始条目（`douban_info`）
//! 或 `MediaPerson` 的 `model_dump(exclude_unset=True)` 投影；`MediaInfo` 的组装属于 #36。

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use mp_meta::{MediaSource, MediaType, ParseOptions};
use serde_json::Value;

use super::api::{DoubanApi, Page, PersonWorkQuery, snapshot};
use super::error::DoubanError;
use super::limiter::ExponentialLimiter;
use super::plan::{
    self, DetailState, SearchMedia, VideoPlan, celebrity_persons, classify_detail, detail_order,
    ip_rate_limit_error, merge_celebrities, process_imdbid, process_search,
};
use crate::text::{Record, py_str, truthy};
use crate::tmdb::MatchMeta;
use crate::zh::{ChineseConverter, IdentityConverter, ZhconvConverter};

/// `match_doubaninfo` 的重试参数（`@retry(Exception, 5, 3, 3)`）：最多 5 次，等待 3、9、27、81 秒。
pub const RETRY_TRIES: u32 = 5;
/// 首次重试前的等待秒数。
pub const RETRY_DELAY: u64 = 3;
/// 等待时间倍数。
pub const RETRY_BACKOFF: u64 = 3;

/// 重试等待（可注入，测试记录等待秒数而不真正等待）。
pub type Sleeper = Arc<dyn Fn(u64) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

fn tokio_sleeper() -> Sleeper {
    Arc::new(|secs| Box::pin(tokio::time::sleep(Duration::from_secs(secs))))
}

/// 来源设置（Python 每次调用时读取的 `SEARCH_SOURCE`、`RECOGNIZE_SOURCE`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSettings {
    /// `SEARCH_SOURCE`
    pub search_source: String,
    /// `RECOGNIZE_SOURCE`
    pub recognize_source: String,
}

impl Default for SourceSettings {
    fn default() -> Self {
        Self {
            search_source: "themoviedb".to_owned(),
            recognize_source: "themoviedb".to_owned(),
        }
    }
}

impl SourceSettings {
    /// 从部署配置读取。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            search_source: settings.search_source.clone(),
            recognize_source: settings.recognize_source.clone(),
        }
    }
}

/// 补图输入（`MediaInfo` 中 `obtain_images` 读写的字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageTarget {
    /// 媒体类型
    pub media_type: Option<MediaType>,
    /// 媒体主身份来源
    pub media_source: Option<MediaSource>,
    /// 豆瓣标识
    pub douban_id: Option<String>,
    /// 背景图（可能被补齐或覆盖）
    pub backdrop_path: Option<String>,
}

/// 豆瓣识别模块。
#[derive(Clone)]
pub struct DoubanModule {
    api: DoubanApi,
    converter: Arc<dyn ChineseConverter>,
    parse_options: Arc<ParseOptions>,
    sources: Arc<RwLock<SourceSettings>>,
    info_limiter: Arc<ExponentialLimiter>,
    match_limiter: Arc<ExponentialLimiter>,
    sleeper: Sleeper,
}

impl std::fmt::Debug for DoubanModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DoubanModule")
            .field("api", &self.api)
            .field("sources", &self.sources)
            .finish_non_exhaustive()
    }
}

impl DoubanModule {
    /// 由客户端构造；简繁转换默认不转换，识别选项用内置默认，来源设置为 Python 默认值。
    #[must_use]
    pub fn new(api: DoubanApi) -> Self {
        Self {
            api,
            converter: Arc::new(IdentityConverter),
            parse_options: ParseOptions::default_shared(),
            sources: Arc::new(RwLock::new(SourceSettings::default())),
            info_limiter: Arc::new(ExponentialLimiter::new("douban_info")),
            match_limiter: Arc::new(ExponentialLimiter::new("match_doubaninfo")),
            sleeper: tokio_sleeper(),
        }
    }

    /// 由部署配置构造（共享响应缓存，来源设置取自配置，简繁转换为 [`ZhconvConverter`]，同 TMDB）。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        let module =
            Self::new(DoubanApi::from_settings(settings)).with_converter(Arc::new(ZhconvConverter));
        module.set_sources(SourceSettings::from_settings(settings));
        module
    }

    /// 注入简繁转换器。
    #[must_use]
    pub fn with_converter(mut self, converter: Arc<dyn ChineseConverter>) -> Self {
        self.converter = converter;
        self
    }

    /// 注入标题识别选项（`MetaInfo(title)` 用到的自定义识别词等）。
    #[must_use]
    pub fn with_parse_options(mut self, options: Arc<ParseOptions>) -> Self {
        self.parse_options = options;
        self
    }

    /// 注入重试等待。
    #[must_use]
    pub fn with_sleeper(mut self, sleeper: Sleeper) -> Self {
        self.sleeper = sleeper;
        self
    }

    /// 更新来源设置（配置变更后调用）。
    pub fn set_sources(&self, sources: SourceSettings) {
        *self.sources.write().unwrap_or_else(PoisonError::into_inner) = sources;
    }

    fn sources(&self) -> SourceSettings {
        self.sources
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 底层客户端。
    #[must_use]
    pub fn api(&self) -> &DoubanApi {
        &self.api
    }

    /// 模块名（`get_name`）。
    #[must_use]
    pub fn name(&self) -> &'static str {
        "豆瓣"
    }

    /// 模块优先级（`get_priority`）。
    #[must_use]
    pub fn priority(&self) -> i32 {
        2
    }

    /// 连通性检查（`test`）：请求豆瓣电影首页，取得任意响应即成功，不看状态码。
    pub async fn test(&self) -> (bool, String) {
        if self.api.http_test().await {
            (true, String::new())
        } else {
            (false, "豆瓣网络连接失败".to_owned())
        }
    }

    /// 清空响应缓存（`clear_cache`）。
    pub fn clear_cache(&self) {
        tracing::info!("开始清除豆瓣缓存 ...");
        self.api.clear_cache();
        tracing::info!("豆瓣缓存清除完成");
    }

    async fn detail(
        &self,
        doubanid: &str,
        mtype: MediaType,
    ) -> Result<Option<Record>, DoubanError> {
        let (detail_name, celebrities_name) = if mtype == MediaType::Tv {
            ("tv_detail", "tv_celebrities")
        } else {
            ("movie_detail", "movie_celebrities")
        };
        let info = self.api.detail_shared(detail_name, doubanid).await?;
        let current = info.as_ref().map(snapshot);
        match classify_detail(current.as_ref()) {
            DetailState::Missing => return Ok(None),
            DetailState::RateLimited => {
                return Err(ip_rate_limit_error(
                    current.as_ref().unwrap_or(&Value::Null),
                ));
            }
            DetailState::Matched => {}
        }
        let Some(info) = info else {
            return Ok(None);
        };
        let celebrities = self
            .api
            .detail_shared(celebrities_name, doubanid)
            .await?
            .as_ref()
            .map(snapshot);
        let mut guard = info.lock().unwrap_or_else(PoisonError::into_inner);
        merge_celebrities(&mut guard, celebrities.as_ref());
        Ok(guard.as_object().cloned())
    }

    /// 获取豆瓣详情（`douban_info`，限流来源 `douban_info`）。
    ///
    /// 未指定类型时先电影后电视剧；命中后合并演职员（`directors`、`actors`）。返回 `None` 表示
    /// 空标识、未命中或被限流跳过。
    ///
    /// # Errors
    ///
    /// `raise_exception` 为真时的限流错误，以及响应正文解码失败。
    pub async fn douban_info(
        &self,
        doubanid: &str,
        mtype: Option<MediaType>,
        raise_exception: bool,
    ) -> Result<Option<Record>, DoubanError> {
        let result = self
            .info_limiter
            .run(raise_exception, async {
                if doubanid.is_empty() {
                    return Ok(None);
                }
                tracing::info!("开始获取豆瓣信息：{doubanid} ...");
                for detail_type in detail_order(mtype) {
                    if let Some(info) = self.detail(doubanid, detail_type).await?
                        && !info.is_empty()
                    {
                        return Ok(Some(info));
                    }
                }
                Ok(None)
            })
            .await?;
        Ok(result.flatten())
    }

    async fn match_once(
        &self,
        name: &str,
        imdbid: Option<&str>,
        mtype: Option<MediaType>,
        year: Option<&str>,
        season: Option<i64>,
    ) -> Result<Record, DoubanError> {
        if let Some(imdbid) = imdbid.filter(|id| !id.is_empty()) {
            tracing::info!("开始使用IMDBID {imdbid} 查询豆瓣信息 ...");
            if let Some(shared) = self.api.imdbid_shared(imdbid, None).await? {
                let processed = {
                    let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    process_imdbid(Some(&mut guard))
                };
                if let Some(Value::Object(processed)) = processed.filter(|v| truthy(Some(v))) {
                    return Ok(processed);
                }
            }
        }
        tracing::info!("开始使用名称 {name} 匹配豆瓣信息 ...");
        let keyword = format!("{name} {}", year.unwrap_or(""));
        let result = self
            .api
            .search(crate::text::py_strip(&keyword), &Page::default())
            .await?;
        process_search(
            result.as_ref(),
            name,
            mtype,
            year,
            season,
            &self.parse_options,
        )
    }

    /// 搜索并匹配豆瓣条目（`match_doubaninfo`）。
    ///
    /// 有 `IMDb` 标识时先查 `IMDb`，否则（或未命中）按 `"{name} {year}"` 搜索后按名称、季与年份挑选。
    /// 返回 `Some(空对象)` 表示未匹配，`None` 表示被限流跳过。外层按 `@retry(Exception, 5, 3, 3)`
    /// 重试解码错误，限流错误不重试。
    ///
    /// # Errors
    ///
    /// `raise_exception` 为真时的限流错误；5 次都失败时最后一次的解码错误。
    pub async fn match_doubaninfo(
        &self,
        name: &str,
        imdbid: Option<&str>,
        mtype: Option<MediaType>,
        year: Option<&str>,
        season: Option<i64>,
        raise_exception: bool,
    ) -> Result<Option<Record>, DoubanError> {
        let mut delay = RETRY_DELAY;
        for _ in 1..RETRY_TRIES {
            let attempt = self
                .match_limiter
                .run(
                    raise_exception,
                    self.match_once(name, imdbid, mtype, year, season),
                )
                .await;
            match attempt {
                Err(err) if !err.is_limit() => {
                    tracing::warn!("{err}, {delay} 秒后重试 ...");
                    (self.sleeper)(delay).await;
                    delay *= RETRY_BACKOFF;
                }
                other => return other,
            }
        }
        self.match_limiter
            .run(
                raise_exception,
                self.match_once(name, imdbid, mtype, year, season),
            )
            .await
    }

    /// 识别媒体（`recognize_media`）：返回豆瓣详情（`douban_info`）。
    ///
    /// `media_source` 不是豆瓣时不处理；有 `media_id` 时直接查详情；否则要求 `media_source`（或
    /// `RECOGNIZE_SOURCE`）恰为 `douban`，按 `[中文名, 简体名, 英文名]` 逐个匹配，命中后查详情。
    /// 显式 `mtype` 与 meta 类型不同时会回写 `meta.media_type`（与 Python 一致）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败（匹配阶段重试 5 次后）。
    pub async fn recognize_media(
        &self,
        mut meta: Option<&mut MatchMeta>,
        mtype: Option<MediaType>,
        media_source: Option<MediaSource>,
        media_id: Option<&str>,
    ) -> Result<Option<Record>, DoubanError> {
        if media_source.is_some_and(|source| source != MediaSource::Douban) {
            return Ok(None);
        }
        let sources = self.sources();
        let effective: &str = match media_source {
            Some(source) => source.as_str(),
            None => &sources.recognize_source,
        };
        let Some(plan) = plan::video_plan(
            meta.as_deref(),
            mtype,
            media_id,
            Some(effective),
            self.converter.as_ref(),
        ) else {
            return Ok(None);
        };
        if !plan::prepare_video_plan(&plan, meta.as_deref_mut()) {
            return Ok(None);
        }
        let info = self.run_plan(&plan, meta.as_deref()).await?;
        if info.as_ref().is_none_or(Record::is_empty) {
            let label = meta
                .as_deref()
                .map(plan::meta_name)
                .or_else(|| plan.douban_id.clone())
                .unwrap_or_default();
            tracing::info!("{label} 未匹配到豆瓣媒体信息");
            return Ok(None);
        }
        Ok(info)
    }

    async fn run_plan(
        &self,
        plan: &VideoPlan,
        meta: Option<&MatchMeta>,
    ) -> Result<Option<Record>, DoubanError> {
        if let Some(douban_id) = &plan.douban_id {
            return self.douban_info(douban_id, plan.media_type, false).await;
        }
        let Some(meta) = meta else {
            return Ok(None);
        };
        let mut info = None;
        for name in &plan.search_names {
            if let Some(season) = meta.begin_season {
                tracing::info!("正在识别 {name} 第{season}季 ...");
            } else {
                tracing::info!("正在识别 {name} ...");
            }
            let matched = self
                .match_doubaninfo(
                    name,
                    None,
                    plan.media_type,
                    meta.year.as_deref(),
                    meta.begin_season,
                    false,
                )
                .await?;
            let Some(matched) = matched.filter(|m| !m.is_empty()) else {
                continue;
            };
            let id = match matched.get("id") {
                None | Some(Value::Null) => String::new(),
                Some(id) => py_str(id),
            };
            info = self.douban_info(&id, plan.media_type, false).await?;
            if info.as_ref().is_some_and(|info| !info.is_empty()) {
                break;
            }
        }
        Ok(info)
    }

    /// 搜索媒体（`search_medias`）：来源不适用时 `None`，查询为空时空列表。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn search_medias(
        &self,
        meta: &MatchMeta,
        media_source: Option<&[MediaSource]>,
    ) -> Result<Option<Vec<SearchMedia>>, DoubanError> {
        let name = plan::meta_name(meta);
        let plan = plan::search_plan(
            Some(name.as_str()),
            media_source,
            &self.sources().search_source,
        );
        if !plan.enabled {
            return Ok(None);
        }
        let Some(query) = plan.query.filter(|query| !query.is_empty()) else {
            return Ok(Some(Vec::new()));
        };
        let result = self.api.search(&query, &Page::default()).await?;
        let items = result
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|result| result.get("items"));
        Ok(Some(plan::build_search_medias(meta, items)))
    }

    /// 搜索人物（`search_persons`）：返回 `MediaPerson` 投影。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn search_persons(
        &self,
        name: &str,
        media_source: Option<&[MediaSource]>,
    ) -> Result<Option<Vec<Record>>, DoubanError> {
        let plan = plan::search_plan(Some(name), media_source, &self.sources().search_source);
        if !plan.enabled {
            return Ok(None);
        }
        let Some(query) = plan.query.filter(|query| !query.is_empty()) else {
            return Ok(Some(Vec::new()));
        };
        let result = self.api.person_search(&query, &Page::default()).await?;
        Ok(Some(plan::project_person_search(&query, result.as_ref())))
    }

    async fn credits(&self, name: &str, doubanid: &str) -> Result<Vec<Record>, DoubanError> {
        let Some(shared) = self.api.detail_shared(name, doubanid).await? else {
            return Ok(Vec::new());
        };
        let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
        if !truthy(Some(&guard)) {
            return Ok(Vec::new());
        }
        Ok(celebrity_persons(&mut guard))
    }

    /// 电影演员（`douban_movie_credits`）：只取 `actors`，并把缓存中演员的 `id` 改写为条目内标识。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn movie_credits(&self, doubanid: &str) -> Result<Vec<Record>, DoubanError> {
        self.credits("movie_celebrities", doubanid).await
    }

    /// 电视剧演员（`douban_tv_credits`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn tv_credits(&self, doubanid: &str) -> Result<Vec<Record>, DoubanError> {
        self.credits("tv_celebrities", doubanid).await
    }

    /// 电影推荐（`douban_movie_recommend`）：返回各条目的 `douban_info`。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn movie_recommend(&self, doubanid: &str) -> Result<Vec<Record>, DoubanError> {
        let recommend = self
            .api
            .movie_recommendations(doubanid, &Page::default())
            .await?;
        Ok(plan::recommendations(recommend.as_ref()))
    }

    /// 电视剧推荐（`douban_tv_recommend`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn tv_recommend(&self, doubanid: &str) -> Result<Vec<Record>, DoubanError> {
        let recommend = self
            .api
            .tv_recommendations(doubanid, &Page::default())
            .await?;
        Ok(plan::recommendations(recommend.as_ref()))
    }

    /// 人物详情（`douban_person_detail`）：`MediaPerson` 投影；无详情时只有 `source`。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn person_detail(&self, person_id: &str) -> Result<Record, DoubanError> {
        let detail = self.api.person_detail(person_id).await?;
        Ok(plan::person_detail(detail.as_ref()))
    }

    /// 人物作品（`douban_person_credits`）：先查人物详情取作品集合，再按每页 20 条读取；
    /// 返回各作品的 `subject`（缺失为 `null`）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn person_credits(
        &self,
        person_id: &str,
        page: i64,
    ) -> Result<Vec<Value>, DoubanError> {
        let personinfo = self.api.person_detail(person_id).await?;
        let Some(personinfo) = personinfo.filter(|info| truthy(Some(info))) else {
            return Ok(Vec::new());
        };
        let Some(collection_id) = plan::work_collection_id(&personinfo) else {
            return Ok(Vec::new());
        };
        let query = PersonWorkQuery {
            page: Page {
                start: Some(page.saturating_sub(1).saturating_mul(20)),
                count: Some(20),
                ts: None,
            },
            ..PersonWorkQuery::default()
        };
        let collections = self.api.person_work(&collection_id, &query).await?;
        Ok(plan::works(collections.as_ref()))
    }

    /// 补充背景图（`obtain_images`）：来源是豆瓣或 `RECOGNIZE_SOURCE` 为 `douban`、有豆瓣标识且尚无
    /// 背景图时，取第一张剧照的大图（电影查电影剧照，其余查电视剧剧照）。
    ///
    /// # Errors
    ///
    /// 响应正文解码失败。
    pub async fn obtain_images(&self, media: &mut ImageTarget) -> Result<(), DoubanError> {
        if media.media_source != Some(MediaSource::Douban)
            && self.sources().recognize_source != "douban"
        {
            return Ok(());
        }
        let Some(douban_id) = media.douban_id.clone().filter(|id| !id.is_empty()) else {
            return Ok(());
        };
        if media
            .backdrop_path
            .as_deref()
            .is_some_and(|path| !path.is_empty())
        {
            return Ok(());
        }
        let info = if media.media_type == Some(MediaType::Movie) {
            self.api.movie_photos(&douban_id, &Page::default()).await?
        } else {
            self.api.tv_photos(&douban_id, &Page::default()).await?
        };
        plan::apply_images(&mut media.backdrop_path, info.as_ref());
        Ok(())
    }
}
