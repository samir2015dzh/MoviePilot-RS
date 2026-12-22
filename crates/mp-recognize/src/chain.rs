//! 识别链（Python `app/chain/_recognition.py` 的 `RecognitionMixin` 与 `app/chain/media/` 的
//! `recognize_by_meta`、`recognize_by_path`、`recognize_help`、`select_recognize_source`）。
//!
//! 一次 `recognize_media`：
//! 1. 规范请求身份（显式标识必须与来源成对有效，否则拒绝）；限定类型缺省时取元数据的电影/电视剧类型；
//! 2. 原生识别：按优先级依次调用 TMDB（1）与豆瓣（2）模块，第一个非空结果胜出，模块异常隔离后继续；
//!    `cache` 为假时在强制刷新作用域内执行（跳过响应缓存与识别缓存读取）；
//! 3. 原生结果没有来源身份时广播 `media.recognize` 链式事件，采信插件返回的带身份媒体信息；
//! 4. 有身份：名称识别（未指定标识）且结果不是来自识别缓存时上报共享识别，返回结果；
//! 5. 没有身份且允许共享识别（`MEDIA_RECOGNIZE_SHARE` 开启、未指定来源与标识）：查询共享服务，命中后按共享身份
//!    再做一次原生识别，成功则用查询前的元数据快照回填 TMDB 识别缓存（覆盖负缓存）并记一次共享命中；
//! 6. 都没有身份时返回最早的无身份结果（没有则为 `None`）。
//!
//! `MediaChain` 风格（[`ChainFlavor::Media`]）的原生识别在未指定来源时固定用 TMDB（影视主来源），
//! 所以按名称识别时豆瓣模块不参与；`ChainBase` 风格（[`ChainFlavor::Base`]）不指定来源，由各模块按
//! `RECOGNIZE_SOURCE` 决定。

use std::sync::{Arc, PoisonError, RwLock};

use mp_media::text::truthy;
use mp_meta::{MediaType, MetaInfo, ParseOptions, parse_metainfo_path};
use serde_json::{Map, Value};

use crate::douban::DoubanRecognizer;
use crate::error::{ModuleError, ModuleFailure, RecognizeError};
use crate::hooks::{ChainEvent, MediaFinalizer, NoHooks, RecognitionHooks, ShareHitCounter};
use crate::identity::{self, TMDB};
use crate::media_info::MediaInfo;
use crate::share::{ShareClient, ShareParams};
use crate::tmdb::{RecognizeArgs, TmdbRecognizer};

/// 识别模块的方法名，用于失败记录。
const RECOGNIZE: &str = "async_recognize_media";

/// 识别链风格。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ChainFlavor {
    /// `ChainBase`：不补主来源
    #[default]
    Base,
    /// `MediaChain`：按名称识别时补入影视主来源（TMDB）
    Media,
}

/// 识别链的运行配置。
#[derive(Debug, Clone, Default)]
pub struct ChainSettings {
    /// `MEDIA_RECOGNIZE_SHARE`
    pub media_recognize_share: bool,
    /// `RECOGNIZE_PLUGIN_FIRST`
    pub recognize_plugin_first: bool,
    /// `SEARCH_SOURCE`：提供附加信息的来源，逗号分隔，空表示全部启用
    pub search_source: String,
}

impl ChainSettings {
    /// 由部署配置构造。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            media_recognize_share: settings.media_recognize_share,
            recognize_plugin_first: settings.recognize_plugin_first,
            search_source: settings.search_source.clone(),
        }
    }
}

/// `recognize_media` 的参数。
#[derive(Debug, Clone, Copy)]
pub struct RecognizeRequest<'a> {
    /// 限定的媒体类型
    pub mtype: Option<MediaType>,
    /// 请求的来源（内置来源、别名或插件来源标识）
    pub media_source: Option<&'a str>,
    /// 来源原生标识（必须与来源成对有效）
    pub media_id: Option<&'a str>,
    /// 剧集组
    pub episode_group: Option<&'a str>,
    /// 是否允许复用缓存（默认真）
    pub cache: bool,
    /// 共享识别关键字来源（未被本地修正覆盖的原始元数据）；`None` 时用 `meta`
    pub share_meta: Option<&'a MetaInfo>,
    /// 识别链风格
    pub flavor: ChainFlavor,
}

impl Default for RecognizeRequest<'_> {
    fn default() -> Self {
        Self {
            mtype: None,
            media_source: None,
            media_id: None,
            episode_group: None,
            cache: true,
            share_meta: None,
            flavor: ChainFlavor::Base,
        }
    }
}

/// `recognize_by_meta` / `recognize_by_path` 的参数。
#[derive(Debug, Clone, Copy, Default)]
pub struct MetaRequest<'a> {
    /// 限定的媒体类型
    pub mtype: Option<MediaType>,
    /// 请求的来源
    pub media_source: Option<&'a str>,
    /// 已核实的来源原生标识（指定时直接查询，不走辅助识别）
    pub media_id: Option<&'a str>,
    /// 剧集组
    pub episode_group: Option<&'a str>,
}

/// 冻结的识别计划（`_RecognitionPlan`）。
#[derive(Debug, Clone)]
struct Plan {
    mtype: Option<MediaType>,
    media_source: Option<String>,
    media_id: Option<String>,
    episode_group: Option<String>,
    cache: bool,
    identity_valid: bool,
}

/// 识别链。
pub struct RecognitionChain {
    tmdb: Option<TmdbRecognizer>,
    douban: Option<DoubanRecognizer>,
    share: Arc<ShareClient>,
    counter: Option<Arc<dyn ShareHitCounter>>,
    hooks: Arc<dyn RecognitionHooks>,
    finalizer: Option<Arc<dyn MediaFinalizer>>,
    settings: ChainSettings,
    parse_options: Arc<ParseOptions>,
}

/// 可替换的识别链：使用方每次取当前的一条，配置变更后整条换掉，克隆共享同一位置。
#[derive(Debug, Clone)]
pub struct ChainHandle(Arc<RwLock<Arc<RecognitionChain>>>);

impl ChainHandle {
    /// 当前的识别链。
    #[must_use]
    pub fn current(&self) -> Arc<RecognitionChain> {
        Arc::clone(&self.0.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// 换成新的识别链；已经取走旧链的调用不受影响。
    pub fn replace(&self, chain: Arc<RecognitionChain>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = chain;
    }
}

impl From<Arc<RecognitionChain>> for ChainHandle {
    fn from(chain: Arc<RecognitionChain>) -> Self {
        Self(Arc::new(RwLock::new(chain)))
    }
}

impl From<RecognitionChain> for ChainHandle {
    fn from(chain: RecognitionChain) -> Self {
        Arc::new(chain).into()
    }
}

impl std::fmt::Debug for RecognitionChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecognitionChain")
            .field("tmdb", &self.tmdb.is_some())
            .field("douban", &self.douban.is_some())
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

/// 媒体信息是否有完整的规范身份。
fn has_identity(media: Option<&MediaInfo>) -> bool {
    media.and_then(MediaInfo::identity).is_some()
}

impl RecognitionChain {
    /// 由识别模块（TMDB、豆瓣，缺省的模块视为未启用）、共享识别客户端、运行配置与识别选项构造；
    /// 扩展点默认没有插件处理器，也不记录共享命中。
    #[must_use]
    pub fn new(
        tmdb: Option<TmdbRecognizer>,
        douban: Option<DoubanRecognizer>,
        share: Arc<ShareClient>,
        settings: ChainSettings,
        parse_options: Arc<ParseOptions>,
    ) -> Self {
        Self {
            tmdb,
            douban,
            share,
            counter: None,
            hooks: Arc::new(NoHooks),
            finalizer: None,
            settings,
            parse_options,
        }
    }

    /// 让 `chain` 沿用这条链的命中计数、扩展点与分类收口。
    pub(crate) fn with_extensions_of(&self, mut chain: Self) -> Self {
        chain.counter.clone_from(&self.counter);
        chain.hooks = Arc::clone(&self.hooks);
        chain.finalizer.clone_from(&self.finalizer);
        chain
    }

    /// 注入扩展点。
    #[must_use]
    pub fn with_hooks(mut self, hooks: Arc<dyn RecognitionHooks>) -> Self {
        self.hooks = hooks;
        self
    }

    /// 注入分类收口；未注入时识别结果不做分类（Python 宿主未装配分类服务时相同）。
    #[must_use]
    pub fn with_finalizer(mut self, finalizer: Arc<dyn MediaFinalizer>) -> Self {
        self.finalizer = Some(finalizer);
        self
    }

    /// 交给分类收口（`_async_finalize_recognition_result`）。
    ///
    /// 媒体上已有的人工或订阅指定分类保持不变；未注入分类收口时原样返回。
    pub async fn finalize(&self, media: Option<MediaInfo>) -> Option<MediaInfo> {
        match (media, &self.finalizer) {
            (Some(media), Some(finalizer)) => Some(finalizer.finalize(media).await),
            (media, _) => media,
        }
    }

    /// 注入共享命中计数。
    #[must_use]
    pub fn with_counter(mut self, counter: Arc<dyn ShareHitCounter>) -> Self {
        self.counter = Some(counter);
        self
    }

    /// TMDB 模块。
    #[must_use]
    pub fn tmdb(&self) -> Option<&TmdbRecognizer> {
        self.tmdb.as_ref()
    }

    /// 豆瓣模块。
    #[must_use]
    pub fn douban(&self) -> Option<&DoubanRecognizer> {
        self.douban.as_ref()
    }

    /// 共享识别客户端。
    #[must_use]
    pub fn share(&self) -> &Arc<ShareClient> {
        &self.share
    }

    /// 提供附加信息的来源配置。
    pub(crate) fn search_source(&self) -> &str {
        &self.settings.search_source
    }

    /// 识别选项（自定义识别词、发布组等）。
    #[must_use]
    pub fn parse_options(&self) -> &Arc<ParseOptions> {
        &self.parse_options
    }

    /// `_build_recognition_plan`。
    fn plan(meta: Option<&MetaInfo>, request: &RecognizeRequest<'_>) -> Plan {
        let explicit = request.media_id.is_some();
        let requested = request
            .media_source
            .map(|source| identity::normalize_source(source).unwrap_or_else(|| source.to_owned()));
        let resolved = if request.media_source.is_some() || request.media_id.is_some() {
            identity::resolve_explicit(request.media_source, request.media_id)
        } else {
            identity::resolve_meta(meta)
        };
        let identity_valid = !explicit || resolved.is_some();
        let (mut source, mut media_id) = match resolved {
            Some((source, id)) => (Some(source), Some(id)),
            None => (None, None),
        };
        if media_id.is_none()
            && let Some(requested) = requested
        {
            source = Some(requested.clone());
            if let Some((meta_source, meta_id)) = identity::resolve_meta(meta)
                && meta_source == requested
            {
                source = Some(meta_source);
                media_id = Some(meta_id);
            }
        }
        let episode_group = request
            .episode_group
            .filter(|group| !group.is_empty())
            .map(str::to_owned)
            .or_else(|| meta.and_then(|m| m.episode_group.clone()));
        let full_identity = source.as_deref().is_some_and(|s| !s.is_empty()) && media_id.is_some();
        let mtype = request.mtype.or_else(|| {
            meta.map(|m| m.media_type)
                .filter(|t| !full_identity && matches!(t, MediaType::Tv | MediaType::Movie))
        });
        Plan {
            mtype,
            media_source: source,
            media_id,
            episode_group,
            cache: request.cache,
            identity_valid,
        }
    }

    /// 识别媒体信息，不含图片（`async_recognize_media`）。
    ///
    /// 显式标识与来源不成对有效时返回 `None`；元数据可能被识别模块改写（类型、TMDB 身份）。
    pub async fn recognize_media(
        &self,
        meta: Option<&mut MetaInfo>,
        request: RecognizeRequest<'_>,
    ) -> Result<Option<MediaInfo>, RecognizeError> {
        let media = Box::pin(self.recognize_media_steps(meta, request)).await?;
        Ok(self.finalize(media).await)
    }

    /// 识别步骤（`_async_run_recognition_steps`），不含分类收口。
    async fn recognize_media_steps(
        &self,
        mut meta: Option<&mut MetaInfo>,
        request: RecognizeRequest<'_>,
    ) -> Result<Option<MediaInfo>, RecognizeError> {
        let plan = Self::plan(meta.as_deref(), &request);
        if !plan.identity_valid {
            tracing::warn!("媒体识别需要同时提供有效的 media_source 和 media_id");
            return Ok(None);
        }
        let has_share_meta = request.share_meta.is_some() || meta.is_some();
        let use_share = self.settings.media_recognize_share
            && has_share_meta
            && plan.media_source.as_deref().is_none_or(str::is_empty)
            && plan.media_id.is_none();
        let candidate = self
            .native(
                meta.as_deref_mut(),
                RecognizeArgs {
                    mtype: plan.mtype,
                    media_source: plan.media_source.as_deref(),
                    media_id: plan.media_id.as_deref(),
                    episode_group: plan.episode_group.as_deref(),
                    cache: plan.cache,
                },
                request.flavor,
            )
            .await;
        let candidate = self.supplement(meta.as_deref(), &plan, candidate).await;
        if has_identity(candidate.as_ref()) {
            let candidate_ref = candidate.as_ref();
            if has_share_meta
                && plan.media_id.is_none()
                && candidate_ref.is_some_and(|m| !m.recognize_cache_hit())
            {
                let keyword_meta = request.share_meta.or(meta.as_deref());
                self.share
                    .report(meta.as_deref(), candidate_ref, keyword_meta)
                    .await;
            }
            return Ok(candidate);
        }
        let mut fallback = candidate;
        if use_share {
            let snapshot = meta.as_deref().cloned();
            let keyword_meta = request.share_meta.or(meta.as_deref());
            let item = self
                .share
                .query(meta.as_deref(), plan.mtype, keyword_meta)
                .await?;
            if let Some(params) = ShareClient::to_recognize_params(item.as_ref()) {
                let shared = self
                    .native_shared(meta, &plan, &params, request.flavor)
                    .await;
                if has_identity(shared.as_ref()) {
                    if let (Some(snapshot), Some(media)) = (snapshot.as_ref(), shared.as_ref()) {
                        self.update_recognize_cache(snapshot, media);
                    }
                    self.record_share_hit().await;
                    return Ok(shared);
                }
                if fallback.is_none() {
                    fallback = shared;
                }
            }
        }
        Ok(fallback)
    }

    async fn native_shared(
        &self,
        meta: Option<&mut MetaInfo>,
        plan: &Plan,
        params: &ShareParams,
        flavor: ChainFlavor,
    ) -> Option<MediaInfo> {
        self.native(
            meta,
            RecognizeArgs {
                mtype: params.mtype.or(plan.mtype),
                media_source: Some(&params.media_source),
                media_id: Some(&params.media_id),
                episode_group: plan.episode_group.as_deref(),
                cache: plan.cache,
            },
            flavor,
        )
        .await
    }

    /// 原生模块识别（`_async_run_native_media_recognize`）。
    async fn native(
        &self,
        meta: Option<&mut MetaInfo>,
        mut args: RecognizeArgs<'_>,
        flavor: ChainFlavor,
    ) -> Option<MediaInfo> {
        if flavor == ChainFlavor::Media
            && args.media_source.is_none_or(str::is_empty)
            && meta.is_some()
        {
            args.media_source = Some(TMDB);
        }
        // 模块识别的 future 很大，装箱避免撑大外层 future
        Box::pin(mp_media::cache::fresh_scope(
            !args.cache,
            self.dispatch(meta, args),
        ))
        .await
    }

    /// 按优先级调用识别模块，第一个非空结果胜出，异常隔离。
    async fn dispatch(
        &self,
        mut meta: Option<&mut MetaInfo>,
        args: RecognizeArgs<'_>,
    ) -> Option<MediaInfo> {
        if let Some(tmdb) = &self.tmdb {
            match tmdb.recognize_media(meta.as_deref_mut(), args).await {
                Ok(Some(media)) => return Some(media),
                Ok(None) => {}
                Err(error) => {
                    self.module_failure("TheMovieDbModule", RECOGNIZE, error);
                }
            }
        }
        if let Some(douban) = &self.douban {
            match douban
                .recognize_media(meta, args.mtype, args.media_source, args.media_id)
                .await
            {
                Ok(Some(media)) => return Some(media),
                Ok(None) => {}
                Err(error) => {
                    self.module_failure("DoubanModule", RECOGNIZE, error);
                }
            }
        }
        None
    }

    /// 模块异常的隔离：交给钩子记录，调用方按没有结果继续。
    pub(crate) fn module_failure(
        &self,
        module: &'static str,
        method: &'static str,
        error: ModuleError,
    ) {
        self.hooks.module_error(&ModuleFailure {
            module,
            method,
            error,
        });
    }

    /// 插件补充识别（`_async_supplement_media_recognize`）。
    async fn supplement(
        &self,
        meta: Option<&MetaInfo>,
        plan: &Plan,
        candidate: Option<MediaInfo>,
    ) -> Option<MediaInfo> {
        if has_identity(candidate.as_ref()) || !self.hooks.check(ChainEvent::MediaRecognize) {
            return candidate;
        }
        let mut payload = Map::new();
        let title = meta.map_or(Value::Null, |meta| {
            if meta.title.is_empty() {
                Value::String(meta.name())
            } else {
                Value::String(meta.title.clone())
            }
        });
        payload.insert("title".into(), title);
        payload.insert(
            "year".into(),
            meta.and_then(|m| m.year.clone())
                .map_or(Value::Null, Value::String),
        );
        payload.insert(
            "season".into(),
            meta.and_then(|m| m.begin_season)
                .map_or(Value::Null, Value::from),
        );
        payload.insert(
            "type".into(),
            plan.mtype
                .map_or(Value::Null, |t| Value::String(t.as_str().to_owned())),
        );
        payload.insert(
            "media_source".into(),
            plan.media_source.clone().map_or(Value::Null, Value::String),
        );
        payload.insert(
            "media_id".into(),
            plan.media_id.clone().map_or(Value::Null, Value::String),
        );
        let Some(event_data) = self.hooks.send(ChainEvent::MediaRecognize, payload).await else {
            return candidate;
        };
        match media_info_from_plugin(&event_data, plan.mtype) {
            Some(media) => {
                tracing::info!(
                    "插件补充媒体识别成功：{}（{}:{}）",
                    media
                        .title()
                        .map(mp_media::text::py_str)
                        .unwrap_or_default(),
                    media.media_source().unwrap_or_default(),
                    media.media_id().unwrap_or_default()
                );
                Some(media)
            }
            None => candidate,
        }
    }

    /// 共享识别成功后回填 TMDB 识别缓存（`async_update_recognize_cache`）。
    fn update_recognize_cache(&self, meta: &MetaInfo, media: &MediaInfo) {
        if let Some(tmdb) = &self.tmdb {
            let _ = tmdb.update_recognize_cache(meta, media);
        }
    }

    /// 记录一次共享命中，失败只记日志。
    async fn record_share_hit(&self) {
        let result = match &self.counter {
            Some(counter) => counter.increment().await,
            None => Err("共享识别命中计数尚未装配".to_owned()),
        };
        if let Err(err) = result {
            tracing::error!("记录共享媒体识别命中次数失败：{err}");
        }
    }

    /// 根据主副标题识别媒体信息（`MediaChain.async_recognize_by_meta`）。
    ///
    /// 未指定标识时按 `RECOGNIZE_PLUGIN_FIRST` 选择原生识别与名称辅助识别（`name.recognize`）的顺序；
    /// 指定标识时直接查询，结果的身份与类型必须与请求一致。
    pub async fn recognize_by_meta(
        &self,
        meta: &mut MetaInfo,
        request: MetaRequest<'_>,
    ) -> Result<Option<MediaInfo>, RecognizeError> {
        let title = meta.title.clone();
        let share_meta = meta.clone();
        let media = if request.media_id.is_some() {
            self.native_by_meta(meta, &share_meta, &request).await?
        } else {
            let plugin_available = self.hooks.check(ChainEvent::NameRecognize);
            if self.settings.recognize_plugin_first && plugin_available {
                tracing::info!("插件识别优先模式已开启。请求辅助识别，标题：{title} ...");
                let helped = self
                    .recognize_help(&title, meta, &share_meta, &request)
                    .await?;
                if helped.is_some() {
                    helped
                } else {
                    tracing::info!("辅助识别未识别到 {title} 的媒体信息，尝试使用原生识别 ...");
                    self.native_by_meta(meta, &share_meta, &request).await?
                }
            } else {
                tracing::info!("开始识别标题：{title} ...");
                let native = self.native_by_meta(meta, &share_meta, &request).await?;
                if native.is_some() || !plugin_available {
                    native
                } else {
                    tracing::info!("原生识别未识别到 {title} 的媒体信息，尝试使用辅助识别 ...");
                    self.recognize_help(&title, meta, &share_meta, &request)
                        .await?
                }
            }
        };
        let media = accepted(&title, &request, media);
        if media.is_none() {
            tracing::warn!("{title} 未识别到媒体信息");
        }
        Ok(self.finalize(media).await)
    }

    async fn native_by_meta(
        &self,
        meta: &mut MetaInfo,
        share_meta: &MetaInfo,
        request: &MetaRequest<'_>,
    ) -> Result<Option<MediaInfo>, RecognizeError> {
        self.recognize_media(
            Some(meta),
            RecognizeRequest {
                mtype: request.mtype,
                media_source: request.media_source,
                media_id: request.media_id,
                episode_group: request.episode_group,
                share_meta: Some(share_meta),
                flavor: ChainFlavor::Media,
                ..RecognizeRequest::default()
            },
        )
        .await
    }

    /// 名称辅助识别（`async_recognize_help`）：插件给出的名称、年份与原识别一致时不重新识别；
    /// 否则改写元数据（名称、年份、季集，带季集时改为电视剧）后重新识别。
    async fn recognize_help(
        &self,
        title: &str,
        meta: &mut MetaInfo,
        share_meta: &MetaInfo,
        request: &MetaRequest<'_>,
    ) -> Result<Option<MediaInfo>, RecognizeError> {
        let mut payload = Map::new();
        payload.insert("title".into(), Value::String(title.to_owned()));
        let Some(event_data) = self.hooks.send(ChainEvent::NameRecognize, payload).await else {
            return Ok(None);
        };
        tracing::info!(
            "获取到辅助识别结果：{}",
            serde_json::Value::Object(event_data.clone())
        );
        let Some(elements) = help_elements(&event_data) else {
            return Ok(None);
        };
        if elements.title == meta.name() && elements.year == meta.year {
            tracing::info!("辅助识别与原始识别结果一致，无需重新识别媒体信息");
            return Ok(None);
        }
        tracing::info!("辅助识别结果与原始识别结果不一致，重新匹配媒体信息 ...");
        meta.set_name(&elements.title);
        meta.year = elements.year;
        meta.begin_season = elements.season;
        meta.begin_episode = elements.episode;
        if meta.begin_season.is_some() || meta.begin_episode.is_some() {
            meta.media_type = MediaType::Tv;
        }
        self.recognize_media(
            Some(meta),
            RecognizeRequest {
                media_source: request.media_source,
                episode_group: request.episode_group,
                share_meta: Some(share_meta),
                flavor: ChainFlavor::Media,
                ..RecognizeRequest::default()
            },
        )
        .await
    }

    /// 根据文件路径识别媒体信息（`MediaChain.async_recognize_by_path`），返回解析出的元数据与识别结果。
    pub async fn recognize_by_path(
        &self,
        path: &str,
        request: MetaRequest<'_>,
    ) -> Result<(MetaInfo, Option<MediaInfo>), RecognizeError> {
        tracing::info!("开始识别媒体信息，文件：{path} ...");
        let mut meta = parse_metainfo_path(path, None, &self.parse_options);
        let media = self
            .recognize_by_meta(
                &mut meta,
                MetaRequest {
                    mtype: None,
                    media_id: None,
                    ..request
                },
            )
            .await?;
        if media.is_none() {
            tracing::warn!("{path} 未识别到媒体信息");
        }
        Ok((meta, media))
    }
}

/// `_accepted_recognition`：指定标识时结果的身份与类型必须一致。
fn accepted(title: &str, request: &MetaRequest<'_>, media: Option<MediaInfo>) -> Option<MediaInfo> {
    let media = media?;
    if request.media_id.is_some() {
        let expected = identity::resolve_explicit(request.media_source, request.media_id);
        let identity_matches = expected.is_some() && media.identity() == expected;
        let type_matches = request.mtype.is_none() || media.media_type() == request.mtype;
        if !(identity_matches && type_matches) {
            tracing::warn!("{title} 识别结果与已核实的媒体身份或类型不一致");
            return None;
        }
    }
    tracing::info!(
        "{title} 识别到媒体信息：{} {}",
        media.media_type().unwrap_or(MediaType::Unknown).as_str(),
        mp_media::text::py_str(&media.title_year())
    );
    Some(media)
}

/// `_media_info_from_plugin`：`mediainfo` 必须是带来源与完整身份的字典。
fn media_info_from_plugin(
    event_data: &Map<String, Value>,
    mtype: Option<MediaType>,
) -> Option<MediaInfo> {
    let mut plugin_info = event_data.get("mediainfo")?.as_object()?.clone();
    if !truthy(plugin_info.get("media_source")) {
        tracing::warn!("插件返回的媒体信息缺少数据源，忽略 ...");
        return None;
    }
    if !truthy(plugin_info.get("type"))
        && let Some(mtype) = mtype
    {
        plugin_info.insert("type".into(), Value::String(mtype.as_str().to_owned()));
    }
    let media = match MediaInfo::from_dict(&plugin_info) {
        Ok(media) => media,
        Err(err) => {
            tracing::warn!("插件返回的媒体信息格式错误：{err}");
            return None;
        }
    };
    if !has_identity(Some(&media)) {
        tracing::warn!("插件返回的媒体信息缺少远端身份，忽略 ...");
        return None;
    }
    Some(media)
}

/// 名称辅助识别结果的规范化要素（`_VideoHelpElements`）。
struct HelpElements {
    title: String,
    year: Option<String>,
    season: Option<i64>,
    episode: Option<i64>,
}

/// `_parse_recognize_event_number`：整数或数字字符串（保留 0）。
fn event_number(value: Option<&Value>) -> Option<i64> {
    let value = value.filter(|v| !v.is_null())?;
    let text = mp_media::text::py_str(value);
    let text = identity::py_strip(&text);
    if identity::is_ascii_digits(text) {
        text.parse().ok()
    } else {
        None
    }
}

/// `_video_help_elements`：名称为空或为 `Unknown` 时拒绝。
fn help_elements(event_data: &Map<String, Value>) -> Option<HelpElements> {
    let first_part = |value: &Value| -> String {
        let text = mp_media::text::py_str(value);
        identity::py_strip(text.split('/').next().unwrap_or_default()).to_owned()
    };
    let title = event_data
        .get("name")
        .filter(|v| truthy(Some(v)))
        .map(|name| first_part(name).replace('.', " "))?;
    if title.is_empty() || title == "Unknown" {
        return None;
    }
    let year = event_data
        .get("year")
        .filter(|v| truthy(Some(v)))
        .map(first_part)
        .filter(|year| identity::is_ascii_digits(year));
    Some(HelpElements {
        title,
        year,
        season: event_number(event_data.get("season")),
        episode: event_number(event_data.get("episode")),
    })
}
