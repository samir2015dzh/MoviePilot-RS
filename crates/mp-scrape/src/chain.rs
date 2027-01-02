//! 刮削链（Python `app/chain/scraping.py` 的 `ScrapingChain`）：为电影、电视剧、季与单集生成 NFO，下载并
//! 落盘海报、背景图等图片，以及处理整理后的元数据刮削事件（`MetadataScrape`）。
//!
//! 流程与 Python 相同：
//! - [`ScrapingChain::scrape_metadata`] 校验路径（文件必须是视频）、按路径识别元数据与媒体信息，再按媒体类型
//!   分派。电影文件写 NFO（`init_folder` 时再写目录图片）；电影目录逐个刮削视频文件，
//!   原盘目录只写目录级 NFO；电视剧目录递归刮削视频文件与季目录（`Specials` 等特别篇目录、能识别出季号的
//!   目录），再按目录名写季或整剧元数据；单集文件按文件名识别集号并重新识别单集信息。
//! - 每项元数据先查开关（跳过/仅缺失/覆盖），文件已存在且不覆盖时跳过；图片“已存在”包括同目录的同类别名
//!   文件（如 `fanart.png` 视为背景图已存在）。
//! - 同一图片地址只下载一次：校验并规范格式（见 [`crate::artwork`]）后写到全部目标，后续目标优先硬链接。
//! - 写文件都先落到本地临时文件，再经存储上传（本地存储为原子复制）。
//!
//! 保存 NFO 失败（上传无结果或临时文件写入失败）对应 Python 的 `OSError`：当前项返回失败与错误消息。目录里
//! 有子项失败（包括识别出错）时继续刮削其余子项与目录自身，最后整体返回失败（Python 在第一个失败处中止）。
//! 顶层识别抛出的异常不在此处理，原样返回给调用方。
//!
//! 同一目录树的刮削依次执行，停机时中断，见 [`crate::control`]；手动刮削的路径范围见 [`crate::scope`]。

use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use indexmap::IndexMap;
use mp_meta::{MediaType, MetaInfo, ParseOptions, parse_metainfo, parse_metainfo_path};
use mp_recognize::{ChainFlavor, MediaInfo, MetaRequest, RecognitionChain, RecognizeRequest};
use mp_storage::FileItem;
use mp_storage::pathutil;
use serde_json::Value;

use crate::artwork::normalize_artwork;
use crate::control::{STOPPED_MESSAGE, ScrapeControl, TreeGuard};
use crate::error::PyError;
use crate::fetch::{ImageFetcher, TempFile};
use crate::layout::{self, DirectoryCache, Target};
use crate::policy::{ScrapingConfig, ScrapingMetadata, ScrapingOption, ScrapingTarget};
use crate::scope::{ScopedStorage, ScrapeScope};
use crate::settings::{ScrapeSettings, SettingsProvider};
use crate::sources::MetadataModules;
use crate::storage::{BoxFuture, ScrapeStorage};

/// 识别端口（Python `MediaChain().recognize_by_meta` 与 `recognize_media`）。
pub trait ScrapeRecognizer: Send + Sync {
    /// 按元数据识别（会更新 `meta`）。
    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, PyError>>;

    /// 按完整身份识别单集所属媒体（`MediaChain` 风格，可带剧集组）。
    fn recognize_media<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, PyError>>;
}

impl ScrapeRecognizer for RecognitionChain {
    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, PyError>> {
        Box::pin(async move {
            RecognitionChain::recognize_by_meta(self, meta, MetaRequest::default())
                .await
                .map_err(|err| PyError {
                    class: err.class,
                    message: err.message,
                })
        })
    }

    fn recognize_media<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, PyError>> {
        Box::pin(async move {
            RecognitionChain::recognize_media(
                self,
                Some(meta),
                RecognizeRequest {
                    media_source: Some(media_source),
                    media_id: Some(media_id),
                    episode_group,
                    flavor: ChainFlavor::Media,
                    ..RecognizeRequest::default()
                },
            )
            .await
            .map_err(|err| PyError {
                class: err.class,
                message: err.message,
            })
        })
    }
}

/// 刮削结果（Python `(success, message)`，另附没有完成的部分）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrapeOutcome {
    /// 是否成功
    pub success: bool,
    /// 消息
    pub message: String,
    /// 每个失败项的消息
    pub failures: Vec<String>,
    /// 没能下载或保存的图片数；与 Python 相同，不影响 `success`
    pub failed_images: usize,
    /// 不在 [`ScrapeRequest::scope`] 内而跳过的目录数（多为指向范围外的符号链接）
    pub skipped_directories: usize,
}

impl ScrapeOutcome {
    fn fail(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            failures: vec![message.clone()],
            message,
            ..Self::default()
        }
    }

    /// 各项失败的汇总：只有一项时就是它的消息。
    fn failed(failures: Vec<String>) -> Self {
        let message = match failures.as_slice() {
            [first, _, ..] => format!("{first}（共 {} 项失败）", failures.len()),
            _ => failures.concat(),
        };
        Self {
            message,
            failures,
            ..Self::default()
        }
    }
}

/// 一次刮削请求（Python `scrape_metadata` 的参数）。
#[derive(Debug, Clone)]
pub struct ScrapeRequest {
    /// 文件或目录
    pub fileitem: FileItem,
    /// 元数据；缺省时按路径识别
    pub meta: Option<MetaInfo>,
    /// 媒体信息；缺省时按元数据识别
    pub mediainfo: Option<MediaInfo>,
    /// 是否刮削目录级元数据与图片（默认真）
    pub init_folder: bool,
    /// 父目录项（缺省时按需查询）
    pub parent: Option<FileItem>,
    /// 是否覆盖已有文件（默认假）
    pub overwrite: bool,
    /// 目录是否递归刮削子项（默认真）
    pub recursive: bool,
    /// 允许读写的目录；缺省时不限制
    pub scope: Option<ScrapeScope>,
}

impl ScrapeRequest {
    /// 对 `fileitem` 的默认请求。
    #[must_use]
    pub fn new(fileitem: FileItem) -> Self {
        Self {
            fileitem,
            meta: None,
            mediainfo: None,
            init_folder: true,
            parent: None,
            overwrite: false,
            recursive: true,
            scope: None,
        }
    }
}

/// 元数据刮削事件（`EventType.MetadataScrape` 的数据）。
#[derive(Debug, Clone, Default)]
pub struct MetadataScrapeEvent {
    /// 刮削根（文件或目录）
    pub fileitem: Option<FileItem>,
    /// 本次整理产生的文件（为空时刮削整个目录）
    pub file_list: Vec<String>,
    /// 元数据
    pub meta: Option<MetaInfo>,
    /// 媒体信息
    pub mediainfo: Option<MediaInfo>,
    /// 是否覆盖
    pub overwrite: bool,
}

/// 处理器内部的中止原因：`Os` 对应 Python 的 `OSError`（当前层转为失败结果，每个失败项一条消息），`Fatal`
/// 原样上抛。
enum Abort {
    Os(Vec<String>),
    Fatal(PyError),
}

impl From<PyError> for Abort {
    fn from(err: PyError) -> Self {
        Self::Fatal(err)
    }
}

type Flow = Result<(), Abort>;

/// 目录刮削中各子项的失败。
#[derive(Default)]
struct Failures(Vec<String>);

impl Failures {
    /// 记录子项的结果；失败不影响其余子项（Python 遇到第一个失败就放弃整个目录）。
    fn child(&mut self, item: &FileItem, result: Result<ScrapeOutcome, PyError>) {
        match result {
            Ok(outcome) => self.0.extend(outcome.failures),
            Err(err) => {
                let path = item.path_os().to_string_lossy();
                tracing::error!("{path} 刮削出错：{err}");
                self.0.push(format!("刮削出错：{path}"));
            }
        }
    }

    /// 与目录自身的结果合并。
    fn finish(mut self, own: Flow) -> Flow {
        match own {
            Ok(()) => {}
            Err(Abort::Os(messages)) => self.0.extend(messages),
            Err(fatal) => return Err(fatal),
        }
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Abort::Os(self.0))
        }
    }
}

/// 刮削链的依赖。
#[derive(Clone)]
pub struct ScrapeDeps {
    /// 存储端口
    pub storage: Arc<dyn ScrapeStorage>,
    /// 数据源模块
    pub modules: MetadataModules,
    /// 图片下载
    pub fetcher: Arc<dyn ImageFetcher>,
    /// 识别
    pub recognizer: Arc<dyn ScrapeRecognizer>,
    /// 运行配置
    pub settings: SettingsProvider,
    /// 元数据解析选项
    pub parse_options: Arc<ParseOptions>,
    /// 临时文件目录（Python `tempfile.gettempdir()`）
    pub temp_dir: PathBuf,
}

/// 刮削链。
pub struct ScrapingChain {
    deps: ScrapeDeps,
    policies: RwLock<ScrapingConfig>,
    lock: tokio::sync::Mutex<()>,
    control: ScrapeControl,
}

impl std::fmt::Debug for ScrapingChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScrapingChain").finish_non_exhaustive()
    }
}

/// 一次刮削调用期间不变的上下文。
struct Ctx {
    settings: ScrapeSettings,
    policies: ScrapingConfig,
    storage: Arc<dyn ScrapeStorage>,
    failed_images: AtomicUsize,
}

impl Ctx {
    fn storage(&self) -> &dyn ScrapeStorage {
        self.storage.as_ref()
    }
}

fn path_of(item: &FileItem) -> PathBuf {
    pathutil::py_path(item.path_os())
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn is_file(item: &FileItem) -> bool {
    item.kind.as_deref() == Some("file")
}

fn has_storage_and_path(item: &FileItem) -> bool {
    item.storage.as_deref().is_some_and(|s| !s.is_empty())
        && item.path.as_ref().is_some_and(|p| !p.is_empty())
}

/// `contains_bluray_subdirectories`：有名为 `BDMV` 或 `CERTIFICATE` 的子目录。
fn contains_bluray_subdirectories(items: &[FileItem]) -> bool {
    items.iter().any(|item| {
        item.kind.as_deref() == Some("dir")
            && item
                .name
                .as_deref()
                .is_some_and(|name| name == "BDMV" || name == "CERTIFICATE")
    })
}

/// `_should_scrape`：跳过策略不刮削；文件不存在时刮削；存在时只有覆盖策略或全局覆盖才刮削。
#[must_use]
pub fn should_scrape(option: &ScrapingOption, exists: bool, overwrite: bool) -> bool {
    if option.is_skip() {
        tracing::info!(
            "{} {} 刮削策略 {}",
            option.target.value(),
            option.metadata.value(),
            option.policy.value()
        );
        return false;
    }
    if !exists {
        return true;
    }
    if option.is_overwrite() || overwrite {
        tracing::info!(
            "{} {} 文件存在，{}",
            option.target.value(),
            option.metadata.value(),
            if option.is_overwrite() {
                "配置为覆盖"
            } else {
                "配置为全局覆盖"
            }
        );
        true
    } else {
        tracing::info!(
            "{} {} 文件已存在，跳过",
            option.target.value(),
            option.metadata.value()
        );
        false
    }
}

impl ScrapingChain {
    /// 创建刮削链；`policies` 为系统配置 `ScrapingSwitchs` 解析出的开关表。
    #[must_use]
    pub fn new(deps: ScrapeDeps, policies: ScrapingConfig) -> Self {
        Self {
            deps,
            policies: RwLock::new(policies),
            lock: tokio::sync::Mutex::new(()),
            control: ScrapeControl::default(),
        }
    }

    /// 与其他刮削链共用目录占用与停机状态。
    #[must_use]
    pub fn with_control(mut self, control: ScrapeControl) -> Self {
        self.control = control;
        self
    }

    fn context(&self) -> Ctx {
        Ctx {
            settings: (self.deps.settings)(),
            policies: self
                .policies
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            storage: Arc::clone(&self.deps.storage),
            failed_images: AtomicUsize::new(0),
        }
    }

    /// 占用一次刮削会写到的目录树：文件为所在目录，季目录为剧集根目录（季图片写在那里）。
    async fn lock_tree(&self, ctx: &Ctx, fileitem: &FileItem) -> TreeGuard {
        let path = path_of(fileitem);
        let name = pathutil::name(&path).to_string_lossy().into_owned();
        let use_parent = is_file(fileitem)
            || ctx.settings.season_zero_names.contains(&name)
            || self.meta_of_title(&name, None).begin_season.is_some();
        let root = if use_parent {
            pathutil::parent(&path)
        } else {
            path
        };
        let real = tokio::task::spawn_blocking({
            let root = root.clone();
            move || pathutil::realpath(&root)
        })
        .await
        .unwrap_or(root);
        self.control.lock(&real).await
    }

    /// `MetaInfoPath(path)`。
    fn meta_of_path(&self, path: &Path) -> MetaInfo {
        parse_metainfo_path(&path_text(path), None, &self.deps.parse_options)
    }

    /// `MetaInfo(title, custom_words=...)`。
    fn meta_of_title(&self, title: &str, custom_words: Option<&[String]>) -> MetaInfo {
        parse_metainfo(title, None, custom_words, &self.deps.parse_options)
    }

    /// 刮削文件或目录。同一目录树的刮削依次执行；停机时中断，返回失败。
    pub async fn scrape_metadata(&self, request: ScrapeRequest) -> Result<ScrapeOutcome, PyError> {
        self.control
            .run(self.scrape_request(request))
            .await
            .unwrap_or_else(|| Ok(ScrapeOutcome::fail(STOPPED_MESSAGE)))
    }

    async fn scrape_request(&self, request: ScrapeRequest) -> Result<ScrapeOutcome, PyError> {
        let mut ctx = self.context();
        let scoped = request
            .scope
            .map(|scope| Arc::new(ScopedStorage::new(Arc::clone(&ctx.storage), scope)));
        if let Some(scoped) = &scoped {
            ctx.storage = Arc::clone(scoped) as _;
        }
        let _guard = self.lock_tree(&ctx, &request.fileitem).await;
        let mut media = request.mediainfo;
        let mut outcome = self
            .scrape(
                &ctx,
                &request.fileitem,
                request.meta,
                media.as_mut(),
                request.init_folder,
                request.parent.as_ref(),
                request.overwrite,
                request.recursive,
            )
            .await?;
        outcome.failed_images = ctx.failed_images.load(Ordering::Relaxed);
        outcome.skipped_directories = scoped.map_or(0, |scoped| scoped.skipped());
        Ok(outcome)
    }

    /// `scrape_metadata` 本体（递归调用共享同一份媒体信息）。
    #[allow(clippy::too_many_arguments)]
    fn scrape<'a>(
        &'a self,
        ctx: &'a Ctx,
        fileitem: &'a FileItem,
        meta: Option<MetaInfo>,
        media: Option<&'a mut MediaInfo>,
        init_folder: bool,
        parent: Option<&'a FileItem>,
        overwrite: bool,
        recursive: bool,
    ) -> BoxFuture<'a, Result<ScrapeOutcome, PyError>> {
        Box::pin(async move {
            if !has_storage_and_path(fileitem) {
                return Ok(ScrapeOutcome::fail("未提供有效的刮削文件路径和存储类型"));
            }
            let filepath = path_of(fileitem);
            let file_name = pathutil::name(&filepath).to_string_lossy().into_owned();
            if is_file(fileitem) {
                let suffix = pathutil::suffix(pathutil::name(&filepath));
                if !ctx.settings.is_video_suffix(&suffix.to_string_lossy()) {
                    return Ok(ScrapeOutcome::fail("刮削路径不是支持的媒体文件"));
                }
            }
            let mut meta = meta.unwrap_or_else(|| self.meta_of_path(&filepath));
            let mut recognized;
            let media: &mut MediaInfo = if let Some(media) = media {
                media
            } else {
                recognized = self.deps.recognizer.recognize_by_meta(&mut meta).await?;
                let Some(media) = recognized.as_mut() else {
                    tracing::warn!("{} 无法识别文件媒体信息！", path_text(&filepath));
                    return Ok(ScrapeOutcome::fail("未识别到媒体信息"));
                };
                media
            };
            tracing::info!("开始刮削：{} ...", path_text(&filepath));
            let result = match media.media_type() {
                Some(MediaType::Movie) => {
                    self.handle_movie(
                        ctx,
                        fileitem,
                        &meta,
                        media,
                        init_folder,
                        parent,
                        overwrite,
                        recursive,
                    )
                    .await
                }
                Some(MediaType::Tv) => {
                    self.handle_tv(
                        ctx,
                        fileitem,
                        &meta,
                        media,
                        init_folder,
                        parent,
                        overwrite,
                        recursive,
                    )
                    .await
                }
                other => {
                    tracing::warn!(
                        "{} 媒体类型不支持刮削：{}",
                        path_text(&filepath),
                        other.map_or("None", MediaType::as_str)
                    );
                    return Ok(ScrapeOutcome::fail("媒体类型不支持刮削"));
                }
            };
            match result {
                Ok(()) => {
                    tracing::info!("{file_name} 刮削完成");
                    Ok(ScrapeOutcome {
                        success: true,
                        message: format!("{file_name} 刮削完成"),
                        ..ScrapeOutcome::default()
                    })
                }
                Err(Abort::Os(failures)) => {
                    let outcome = ScrapeOutcome::failed(failures);
                    tracing::warn!("{} 刮削失败：{}", path_text(&filepath), outcome.message);
                    Ok(outcome)
                }
                Err(Abort::Fatal(err)) => Err(err),
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_movie(
        &self,
        ctx: &Ctx,
        fileitem: &FileItem,
        meta: &MetaInfo,
        media: &mut MediaInfo,
        init_folder: bool,
        parent: Option<&FileItem>,
        overwrite: bool,
        recursive: bool,
    ) -> Flow {
        if is_file(fileitem) {
            self.scrape_nfo(
                ctx,
                fileitem,
                meta,
                media,
                ScrapingTarget::Movie,
                parent,
                overwrite,
                None,
                None,
            )
            .await?;
            if init_folder {
                self.scrape_images(
                    ctx,
                    fileitem,
                    media,
                    ScrapingTarget::Movie,
                    parent,
                    overwrite,
                    None,
                    None,
                    &[],
                )
                .await;
            }
            return Ok(());
        }
        let files = ctx
            .storage()
            .list_files(fileitem, false)
            .await
            .unwrap_or_default();
        let bluray = contains_bluray_subdirectories(&files);
        let mut failures = Failures::default();
        let is_video = |file: &&FileItem| {
            let suffix = pathutil::suffix(pathutil::name(path_of(file)));
            file.kind.as_deref() != Some("dir")
                && file.has_path()
                && ctx.settings.is_video_suffix(&suffix.to_string_lossy())
        };
        let videos: Vec<&FileItem> = if bluray {
            Vec::new()
        } else {
            files.iter().filter(is_video).collect()
        };
        if recursive {
            for &file in &videos {
                let result = self
                    .scrape(
                        ctx,
                        file,
                        None,
                        Some(&mut *media),
                        false,
                        Some(fileitem),
                        overwrite,
                        true,
                    )
                    .await;
                failures.child(file, result);
            }
        }
        let own = if init_folder {
            let stems: Vec<String> = videos
                .iter()
                .map(|file| layout::path_stem(&path_text(&path_of(file))))
                .collect();
            self.init_movie_directory(ctx, fileitem, meta, media, bluray, overwrite, &stems)
                .await
        } else {
            Ok(())
        };
        failures.finish(own)
    }

    /// 电影目录自身的图片；原盘目录另写目录级 NFO。`video_stems` 为目录里各视频的文件名，供图片按视频命名。
    #[allow(clippy::too_many_arguments)]
    async fn init_movie_directory(
        &self,
        ctx: &Ctx,
        fileitem: &FileItem,
        meta: &MetaInfo,
        media: &mut MediaInfo,
        bluray: bool,
        overwrite: bool,
        video_stems: &[String],
    ) -> Flow {
        if bluray {
            self.scrape_nfo(
                ctx,
                fileitem,
                meta,
                media,
                ScrapingTarget::Movie,
                None,
                overwrite,
                None,
                None,
            )
            .await?;
        }
        self.scrape_images(
            ctx,
            fileitem,
            media,
            ScrapingTarget::Movie,
            None,
            overwrite,
            None,
            None,
            video_stems,
        )
        .await;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_tv(
        &self,
        ctx: &Ctx,
        fileitem: &FileItem,
        meta: &MetaInfo,
        media: &mut MediaInfo,
        init_folder: bool,
        parent: Option<&FileItem>,
        overwrite: bool,
        recursive: bool,
    ) -> Flow {
        let filepath = path_of(fileitem);
        if is_file(fileitem) {
            return self
                .handle_episode(ctx, fileitem, &filepath, media, parent, overwrite)
                .await;
        }
        let mut failures = Failures::default();
        if recursive {
            let files = ctx
                .storage()
                .list_files(fileitem, false)
                .await
                .unwrap_or_default();
            for file in &files {
                let file_is_dir = file.kind.as_deref() == Some("dir");
                if is_file(file) {
                    let suffix = file
                        .has_path()
                        .then(|| pathutil::suffix(pathutil::name(path_of(file))));
                    let video =
                        suffix.is_some_and(|s| ctx.settings.is_video_suffix(&s.to_string_lossy()));
                    if !video {
                        continue;
                    }
                }
                if file_is_dir {
                    let name = file
                        .name
                        .as_deref()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if !ctx.settings.season_zero_names.contains(&name)
                        && self.meta_of_title(&name, None).begin_season.is_none()
                    {
                        continue;
                    }
                }
                let result = self
                    .scrape(
                        ctx,
                        file,
                        None,
                        Some(&mut *media),
                        file_is_dir,
                        if is_file(file) { Some(fileitem) } else { None },
                        overwrite,
                        true,
                    )
                    .await;
                failures.child(file, result);
            }
        }
        let own = if init_folder {
            self.init_tv_directory(ctx, fileitem, &filepath, meta, media, parent, overwrite)
                .await
        } else {
            Ok(())
        };
        failures.finish(own)
    }

    async fn handle_episode(
        &self,
        ctx: &Ctx,
        fileitem: &FileItem,
        filepath: &Path,
        media: &MediaInfo,
        parent: Option<&FileItem>,
        overwrite: bool,
    ) -> Flow {
        let name = pathutil::name(filepath).to_string_lossy().into_owned();
        let mut file_meta = self.meta_of_path(filepath);
        if file_meta.begin_episode.is_none() {
            tracing::warn!("{name} 无法识别文件集数！");
            return Ok(());
        }
        let Some((source, media_id)) = media.identity() else {
            tracing::warn!("{name} 缺少完整媒体身份，无法识别剧集信息！");
            return Ok(());
        };
        let group = media
            .get("episode_group")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let file_media = self
            .deps
            .recognizer
            .recognize_media(&mut file_meta, &source, &media_id, group.as_deref())
            .await?;
        let Some(mut file_media) = file_media else {
            tracing::warn!("{name} 无法识别文件媒体信息！");
            return Ok(());
        };
        file_media.set(
            "scrape_source",
            media.get("scrape_source").cloned().unwrap_or(Value::Null),
        );
        let (season, episode) = (file_meta.begin_season, file_meta.begin_episode);
        self.scrape_nfo(
            ctx,
            fileitem,
            &file_meta,
            &mut file_media,
            ScrapingTarget::Episode,
            parent,
            overwrite,
            season,
            episode,
        )
        .await?;
        self.scrape_images(
            ctx,
            fileitem,
            &mut file_media,
            ScrapingTarget::Episode,
            parent,
            overwrite,
            season,
            episode,
            &[],
        )
        .await;
        Ok(())
    }

    /// `_initialize_tv_directory_metadata`：目录名是季（特别篇目录名或能识别出季号，且排除辅助识别词后仍能识别）
    /// 时写季元数据，否则写整剧元数据。
    #[allow(clippy::too_many_arguments)]
    async fn init_tv_directory(
        &self,
        ctx: &Ctx,
        fileitem: &FileItem,
        filepath: &Path,
        meta: &MetaInfo,
        media: &mut MediaInfo,
        parent: Option<&FileItem>,
        overwrite: bool,
    ) -> Flow {
        let dir_name = pathutil::name(filepath).to_string_lossy().into_owned();
        let season_meta = self.meta_of_title(&dir_name, None);
        let mut season = season_meta.begin_season;
        if ctx.settings.season_zero_names.contains(&dir_name) {
            season = Some(0);
        } else if !season_meta.name().is_empty() && season.is_some() {
            let plain = self.meta_of_title(&dir_name, Some(&["#".to_owned()]));
            if plain.begin_season.is_none() {
                season = None;
            }
        }
        if let Some(season) = season {
            self.scrape_nfo(
                ctx,
                fileitem,
                meta,
                media,
                ScrapingTarget::Season,
                None,
                overwrite,
                Some(season),
                None,
            )
            .await?;
            self.scrape_images(
                ctx,
                fileitem,
                media,
                ScrapingTarget::Season,
                parent,
                overwrite,
                Some(season),
                None,
                &[],
            )
            .await;
        } else if !season_meta.name().is_empty() {
            self.scrape_nfo(
                ctx,
                fileitem,
                meta,
                media,
                ScrapingTarget::Tv,
                None,
                overwrite,
                None,
                None,
            )
            .await?;
            self.scrape_images(
                ctx,
                fileitem,
                media,
                ScrapingTarget::Tv,
                None,
                overwrite,
                None,
                None,
                &[],
            )
            .await;
        } else {
            tracing::warn!("无法识别元数据，跳过：{dir_name}");
        }
        Ok(())
    }

    /// `_scrape_nfo_generic`。
    #[allow(clippy::too_many_arguments)]
    async fn scrape_nfo(
        &self,
        ctx: &Ctx,
        current: &FileItem,
        meta: &MetaInfo,
        media: &mut MediaInfo,
        item_type: ScrapingTarget,
        parent: Option<&FileItem>,
        overwrite: bool,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> Flow {
        let option = ctx.policies.option(item_type, ScrapingMetadata::Nfo);
        if option.is_skip() {
            tracing::info!(
                "{} {} 刮削策略 {}",
                item_type.value(),
                ScrapingMetadata::Nfo.value(),
                option.policy.value()
            );
            return Ok(());
        }
        let (base_item, nfo_path) = layout::target_path(
            ctx.storage(),
            current,
            item_type,
            ScrapingMetadata::Nfo,
            None,
            parent,
        )
        .await;
        let Some(nfo_path) = nfo_path else {
            return Ok(());
        };
        let Some(storage) = base_item.storage.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let exists = ctx
            .storage()
            .get_file_item(storage, &nfo_path)
            .await
            .is_some();
        if !should_scrape(&option, exists, overwrite) {
            return Ok(());
        }
        let content = self
            .deps
            .modules
            .metadata_nfo(&ctx.settings, meta.begin_episode, media, season, episode)
            .await;
        if let Some(content) = content.filter(|c| !c.is_empty()) {
            self.save_file(ctx, &base_item, &nfo_path, content.as_bytes())
                .await
        } else {
            tracing::warn!(
                "{} NFO 文件生成失败！",
                pathutil::name(&nfo_path).to_string_lossy()
            );
            Ok(())
        }
    }

    /// `_save_file`：写临时文件后上传；上传无结果时失败（`OSError`）。
    async fn save_file(&self, ctx: &Ctx, item: &FileItem, path: &Path, content: &[u8]) -> Flow {
        if content.is_empty() {
            return Ok(());
        }
        let suffix = pathutil::suffix(pathutil::name(path))
            .to_string_lossy()
            .into_owned();
        let temp = TempFile::write(&self.deps.temp_dir, &suffix, content)
            .await
            .map_err(|err| Abort::Os(vec![err.to_string()]))?;
        let name = pathutil::name(path);
        let uploaded = ctx.storage().upload_file(item, temp.path(), &name).await;
        if let Some(saved) = uploaded {
            tracing::info!("已保存文件：{}", saved.path_os().to_string_lossy());
            Ok(())
        } else {
            tracing::warn!("文件保存失败：{}", path_text(path));
            Err(Abort::Os(vec![format!(
                "文件保存失败：{}",
                path_text(path)
            )]))
        }
    }

    /// 一张图片要写到哪些位置：有命名或位置偏好的按偏好，其余按原来的规则并补别名。
    #[allow(clippy::too_many_arguments)]
    async fn image_targets(
        ctx: &Ctx,
        current: &FileItem,
        item_type: ScrapingTarget,
        metadata: ScrapingMetadata,
        image_name: &str,
        parent: Option<&FileItem>,
        season: Option<i64>,
        video_stems: &[String],
    ) -> Vec<Target> {
        let artwork = &ctx.settings.artwork;
        let settings = ctx.settings.layout();
        let named = artwork.names(item_type, metadata, image_name).is_some();
        let placed =
            item_type == ScrapingTarget::Season && artwork.season_places(metadata).is_some();
        let targets = if named || placed {
            layout::preferred_paths(
                ctx.storage(),
                &ctx.settings,
                current,
                item_type,
                metadata,
                image_name,
                parent,
                season,
                video_stems,
            )
            .await
        } else {
            layout::target_paths(
                ctx.storage(),
                &settings,
                current,
                item_type,
                metadata,
                Some(image_name),
                parent,
            )
            .await
        };
        if named {
            return targets;
        }
        let targets = targets.into_iter().map(|(i, p)| (i, Some(p))).collect();
        layout::expand_with_aliases(&settings, &ctx.policies, targets, item_type)
            .into_iter()
            .filter_map(|(item, path)| Some((item, path?)))
            .collect()
    }

    /// `_scrape_images_generic`：取图片清单，逐个判断类型、开关、季匹配与已有文件，同一地址合并下载。
    #[allow(clippy::too_many_arguments)]
    async fn scrape_images(
        &self,
        ctx: &Ctx,
        current: &FileItem,
        media: &mut MediaInfo,
        item_type: ScrapingTarget,
        parent: Option<&FileItem>,
        overwrite: bool,
        season: Option<i64>,
        episode: Option<i64>,
        video_stems: &[String],
    ) {
        let (img_season, img_episode) = match item_type {
            ScrapingTarget::Episode => (season, episode),
            ScrapingTarget::Season => (season, None),
            _ => (None, None),
        };
        let images = self
            .deps
            .modules
            .metadata_img(&ctx.settings, media, img_season, img_episode)
            .await;
        let Some(images) = images else {
            tracing::info!("未获取到 {} 的图片信息，跳过图片刮削。", item_type.value());
            return;
        };
        let artwork = &ctx.settings.artwork;
        let mut pending: IndexMap<String, Vec<Target>> = IndexMap::new();
        let mut cache = DirectoryCache::new();
        let mut seen: HashSet<(String, PathBuf, String)> = HashSet::new();
        for (image_name, image_url) in &images {
            let (metadata, is_4k) =
                layout::image_metadata_type(image_name, item_type, Some(current));
            let Some(metadata) = metadata else {
                tracing::debug!("未找到图片类型 {image_name} 对应的 ScrapingMetadata，跳过。");
                continue;
            };
            if is_4k && !ctx.settings.scrap_4k_background {
                tracing::info!("已关闭 4K 背景图刮削，跳过：{image_name}");
                continue;
            }
            let option = ctx.policies.option(item_type, metadata);
            if option.is_skip() {
                tracing::info!(
                    "{} {} 刮削策略 {}",
                    item_type.value(),
                    option.metadata.value(),
                    option.policy.value()
                );
                continue;
            }
            if !layout::matches_image_season(image_name, item_type, season) {
                continue;
            }
            let named = artwork.names(item_type, metadata, image_name).is_some();
            let targets = Self::image_targets(
                ctx,
                current,
                item_type,
                metadata,
                image_name,
                parent,
                season,
                video_stems,
            )
            .await;
            for (base_item, image_path) in targets {
                let Some(storage) = base_item.storage.clone().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let key = (
                    storage,
                    pathutil::parent(&image_path),
                    layout::path_stem(&path_text(&image_path)).to_lowercase(),
                );
                if !seen.insert(key) {
                    continue;
                }
                let exists = layout::image_exists_for_type(
                    ctx.storage(),
                    &base_item,
                    &image_path,
                    metadata,
                    &mut cache,
                    named,
                )
                .await;
                if should_scrape(&option, exists, overwrite) {
                    pending
                        .entry(image_url.clone())
                        .or_default()
                        .push((base_item, image_path));
                }
            }
        }
        for (url, targets) in pending {
            let failed = self.download_and_save(ctx, &url, &targets).await;
            ctx.failed_images.fetch_add(failed, Ordering::Relaxed);
        }
    }

    /// `_download_and_save_image`：下载一次，写到全部目标（同存储的后续目标优先硬链接）；任何失败只记日志，
    /// 返回没能保存的目标数。
    async fn download_and_save(&self, ctx: &Ctx, url: &str, targets: &[Target]) -> usize {
        let Some((_, first_path)) = targets.first() else {
            return 0;
        };
        if url.is_empty() {
            return targets.len();
        }
        tracing::info!("正在下载图片：{url} ...");
        let suffix = pathutil::suffix(pathutil::name(first_path))
            .to_string_lossy()
            .into_owned();
        let downloaded = match self.download_to_temp(url, &suffix).await {
            Ok(Some(downloaded)) => downloaded,
            Ok(None) => return targets.len(),
            Err(err) => {
                Self::log_download_error(url, &err);
                return targets.len();
            }
        };
        let (temp, image_suffix) = downloaded;
        let mut source: Option<FileItem> = None;
        let mut saved: BTreeSet<(Option<String>, PathBuf)> = BTreeSet::new();
        let mut failed = 0;
        for (target_item, target_path) in targets {
            let Some(target_path) = pathutil::with_suffix(target_path, image_suffix) else {
                Self::log_download_error(
                    url,
                    &PyError::value(format!("{} has an empty name", path_text(target_path))),
                );
                failed += 1;
                break;
            };
            if !saved.insert((target_item.storage.clone(), target_path.clone())) {
                continue;
            }
            if self
                .reuse_image(ctx, source.as_ref(), target_item, &target_path)
                .await
            {
                continue;
            }
            let item = self
                .upload_image(ctx, target_item, &target_path, temp.path())
                .await;
            if let Some(item) = item {
                tracing::info!("已保存图片：{}", item.path_os().to_string_lossy());
                if source.is_none() {
                    source = Some(item);
                }
            } else {
                tracing::warn!("图片保存失败：{}", path_text(&target_path));
                failed += 1;
            }
        }
        failed
    }

    fn log_download_error(url: &str, err: &PyError) {
        if err.class == "ValueError" && layout::normalize_image_suffix(Some(url)) == ".svg" {
            tracing::warn!("跳过不支持的 SVG 图片：{url} - {}", err.message);
        } else {
            tracing::error!("{url} 图片下载失败：{}！", err.message);
        }
    }

    /// `_download_image_to_temp`：非 200 时为 `None`；下载内容经 [`normalize_artwork`] 规范后写回临时文件。
    async fn download_to_temp(
        &self,
        url: &str,
        suffix: &str,
    ) -> Result<Option<(TempFile, &'static str)>, PyError> {
        let temp = TempFile::reserve(&self.deps.temp_dir, suffix);
        if !self
            .deps
            .fetcher
            .download(url, temp.path())
            .await
            .map_err(|message| PyError {
                class: "OSError",
                message,
            })?
        {
            tracing::info!("{url} 图片下载失败");
            return Ok(None);
        }
        let original = tokio::fs::read(temp.path())
            .await
            .map_err(|err| PyError::value(err.to_string()))?;
        let (content, image_suffix) = normalize_artwork(&original)?;
        if content != original {
            tokio::fs::write(temp.path(), &content)
                .await
                .map_err(|err| PyError::value(err.to_string()))?;
        }
        Ok(Some((temp, image_suffix)))
    }

    /// `_reuse_image_file`：同存储时把已保存的图片硬链接到目标。
    async fn reuse_image(
        &self,
        ctx: &Ctx,
        source: Option<&FileItem>,
        target_item: &FileItem,
        target_path: &Path,
    ) -> bool {
        let Some(source) = source else {
            return false;
        };
        if source.storage != target_item.storage {
            return false;
        }
        if ctx.storage().link_file(source, target_path).await {
            tracing::info!("已通过硬链接保存图片：{}", path_text(target_path));
            return true;
        }
        tracing::debug!(
            "图片硬链接不可用，改用下载副本上传：{}",
            path_text(target_path)
        );
        false
    }

    /// `_upload_downloaded_image`：复制下载文件到新的临时文件后上传。
    async fn upload_image(
        &self,
        ctx: &Ctx,
        item: &FileItem,
        path: &Path,
        downloaded: &Path,
    ) -> Option<FileItem> {
        let suffix = pathutil::suffix(pathutil::name(path))
            .to_string_lossy()
            .into_owned();
        let content = match tokio::fs::read(downloaded).await {
            Ok(content) => content,
            Err(err) => {
                tracing::warn!("图片上传失败：{} - {err}", path_text(path));
                return None;
            }
        };
        let temp = match TempFile::write(&self.deps.temp_dir, &suffix, &content).await {
            Ok(temp) => temp,
            Err(err) => {
                tracing::warn!("图片上传失败：{} - {err}", path_text(path));
                return None;
            }
        };
        let name = pathutil::name(path);
        ctx.storage()
            .upload_file(item, temp.path(), OsStr::new(&name))
            .await
    }

    /// 处理元数据刮削事件（Python `scrape_metadata_event`）：同一时间只处理一个事件。
    ///
    /// 文件：刮削该文件（含目录级图片）。目录且带文件清单：原盘目录只刮削根目录；否则先刮削根目录与文件之间的
    /// 各级目录（根目录是季目录的电视剧补上剧集根目录），再逐个刮削清单中的文件。目录无清单：刮削整个目录。
    /// 停机时中断。
    pub async fn scrape_metadata_event(&self, event: MetadataScrapeEvent) -> Result<(), PyError> {
        self.control
            .run(self.handle_event(event))
            .await
            .unwrap_or_else(|| {
                tracing::warn!("{STOPPED_MESSAGE}");
                Ok(())
            })
    }

    async fn handle_event(&self, event: MetadataScrapeEvent) -> Result<(), PyError> {
        let Some(fileitem) = event.fileitem.filter(has_storage_and_path) else {
            return Ok(());
        };
        let _guard = self.lock.lock().await;
        let ctx = self.context();
        let _tree = self.lock_tree(&ctx, &fileitem).await;
        let storage = fileitem.storage.clone().unwrap_or_default();
        let mut media = event.mediainfo;
        let overwrite = event.overwrite;
        if ctx.storage().get_item(&fileitem).await.is_none() {
            tracing::warn!("文件项不存在：{}", fileitem.path_os().to_string_lossy());
            return Ok(());
        }
        let mut file_list: Vec<String> = Vec::new();
        for file in event.file_list {
            if !file_list.contains(&file) {
                file_list.push(file);
            }
        }
        if is_file(&fileitem) {
            let parent = ctx.storage().get_parent_item(&fileitem).await;
            self.scrape(
                &ctx,
                &fileitem,
                None,
                media.as_mut(),
                true,
                parent.as_ref(),
                overwrite,
                true,
            )
            .await?;
            return Ok(());
        }
        if file_list.is_empty() {
            tracing::info!("开始刮削目录 {} ...", fileitem.path_os().to_string_lossy());
            self.scrape(
                &ctx,
                &fileitem,
                event.meta,
                media.as_mut(),
                true,
                None,
                overwrite,
                true,
            )
            .await?;
            return Ok(());
        }
        if Self::is_bluray_folder(&ctx, &fileitem).await {
            tracing::info!(
                "检测到BDMV原盘目录，只对根目录进行刮削：{}",
                fileitem.path_os().to_string_lossy()
            );
            self.scrape(
                &ctx,
                &fileitem,
                None,
                media.as_mut(),
                true,
                None,
                overwrite,
                false,
            )
            .await?;
            return Ok(());
        }
        self.scrape_listed(
            &ctx,
            &fileitem,
            &storage,
            file_list,
            media.as_mut(),
            overwrite,
        )
        .await
    }

    /// 带文件清单的目录事件：先刮削根目录到各文件之间的目录（按层级、路径排序），再按路径顺序刮削文件。
    async fn scrape_listed(
        &self,
        ctx: &Ctx,
        fileitem: &FileItem,
        storage: &str,
        mut file_list: Vec<String>,
        mut media: Option<&mut MediaInfo>,
        overwrite: bool,
    ) -> Result<(), PyError> {
        let root = path_of(fileitem);
        let mut dirs: BTreeSet<PathBuf> = BTreeSet::from([root.clone()]);
        for sub_file in &file_list {
            let mut current = pathutil::parent(sub_file);
            while current != root && pathutil::is_relative_to(&current, &root) {
                let next = pathutil::parent(&current);
                dirs.insert(current);
                current = next;
            }
        }
        let root_name = pathutil::name(&root).to_string_lossy().into_owned();
        if media.as_deref().and_then(MediaInfo::media_type) == Some(MediaType::Tv)
            && pathutil::parent(&root) != root
            && (ctx.settings.season_zero_names.contains(&root_name)
                || self.meta_of_title(&root_name, None).begin_season.is_some())
        {
            dirs.insert(pathutil::parent(&root));
        }
        let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
        dirs.sort_by(|a, b| {
            (a.components().count(), path_text(a)).cmp(&(b.components().count(), path_text(b)))
        });
        for dir in dirs {
            let Some(item) = ctx.storage().get_file_item(storage, &dir).await else {
                tracing::warn!("无法获取目录项：{}", path_text(&dir));
                continue;
            };
            tracing::info!("为目录生成海报和nfo：{}", path_text(&dir));
            self.scrape(
                ctx,
                &item,
                None,
                media.as_deref_mut(),
                true,
                None,
                overwrite,
                false,
            )
            .await?;
        }
        tracing::info!("开始刮削 {} 个文件", file_list.len());
        file_list.sort();
        for sub_file in &file_list {
            let path = PathBuf::from(sub_file);
            let Some(item) = ctx.storage().get_file_item(storage, &path).await else {
                tracing::warn!("无法获取文件项：{sub_file}");
                continue;
            };
            self.scrape(
                ctx,
                &item,
                None,
                media.as_deref_mut(),
                false,
                None,
                overwrite,
                true,
            )
            .await?;
        }
        Ok(())
    }

    /// `StorageChain.is_bluray_folder`：目录下有 `BDMV` 或 `CERTIFICATE`。
    async fn is_bluray_folder(ctx: &Ctx, item: &FileItem) -> bool {
        if item.kind.as_deref() != Some("dir") || !has_storage_and_path(item) {
            return false;
        }
        let storage = item.storage.as_deref().unwrap_or_default();
        let root = path_of(item);
        for name in ["BDMV", "CERTIFICATE"] {
            if ctx
                .storage()
                .get_file_item(storage, &pathutil::join(&root, name))
                .await
                .is_some()
            {
                return true;
            }
        }
        false
    }
}
