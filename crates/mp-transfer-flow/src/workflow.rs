//! 整理请求工作流（Python `app/chain/transfer/workflow.py` 的 `do_transfer`/`_run_transfer_workflow`、
//! `_build_transfer_tasks`、`_execute_transfer_tasks`，`execution.py` 的 `__handle_transfer`/`__perform_transfer`/
//! `__handle_transfer_execution_error`，以及 `records.py` 的手动整理历史判定）。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use build::{BuildContext, BuiltTasks};
use mp_history::download_history::DownloadHistoryRow;
use mp_history::projection::normalize_identity;
use mp_history::retry::{FailedRetryCache, RetryPolicy};
use mp_history::{HistoryClock, transfer_history};
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_naming::{DirectoryHelper, NamingSettings};
use mp_recognize::MediaInfo;
use mp_storage::instances::{StorageRecord, StorageSnapshot};
use mp_storage::{FileItem, LocalStorage};
use mp_transfer::admission::TransferAdmissions;
use mp_transfer::lease::TransferLeases;
use mp_transfer::model::TransferAdmission;
use mp_transfer::task::TransferTask;
use mp_transfer_exec::executor::{SettledTask, TransferFollowup};
use mp_transfer_exec::handler::DestinationCleanup;
use mp_transfer_exec::repository::ExecutionRepository;
use mp_transfer_exec::settlement::SettlementEffects;
use mp_transfer_exec::transferinfo::TransferInfo;
use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::candidates::{Candidate, CollectRequest, ContinueCallback, ContinueFn, Scan};
use crate::error::{FlowError, FlowResult};
use crate::files::{SharedRules, display_name, path_text, posix};
use crate::format::{EpisodeFormat, FormatParser};
use crate::jobs::{JobId, JobTaskRef, JobView};
use crate::meta::CandidatePlanner;
use crate::recognizer::{BoxFuture, FlowRecognizer, IdQuery};
use crate::scrape::{Batches, ScrapeSink};
use crate::submission::{PreviewSource, ReceiptState, SubmissionCollector, WorkflowResult};

mod build;
mod execute;

/// 一次请求读取的配置（Python 在请求与执行时实时读取的系统配置与部署配置）。
pub struct FlowEnv {
    /// 整理目录规则（含分类解析器）。
    pub directories: DirectoryHelper,
    /// `Directories` 配置中的对象项（与 [`DirectoryHelper::dirs`] 同序），用于还原完整目录配置。
    pub directory_values: Vec<Map<String, Value>>,
    /// 命名配置。
    pub naming: NamingSettings,
    /// 存储实例配置。
    pub storages: Vec<StorageRecord>,
    /// 整理屏蔽词（`TransferExcludeWords`）。
    pub exclude_words: Vec<String>,
    /// 识别选项。
    pub parse_options: Arc<ParseOptions>,
    /// `SCRAP_FOLLOW_TMDB`。
    pub scrape_follow_tmdb: bool,
    /// `TRANSFER_MAX_FAILED_RETRIES`。
    pub max_failed_retries: i64,
    /// `MountedLocalDiskDeleteEmptyDirs`（缺省开启，只有显式 `false` 时关闭）：移动整理后是否也清理挂载盘上的
    /// 源空目录。
    pub delete_mounted_empty_dirs: bool,
}

impl std::fmt::Debug for FlowEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlowEnv").finish_non_exhaustive()
    }
}

impl FlowEnv {
    /// 由一次读取的配置构造（目录规则与原始目录对象保持同序）。
    #[must_use]
    pub fn from_config(config: FlowConfig) -> Self {
        let directory_values = config
            .directories
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default();
        let directories = DirectoryHelper::new(
            mp_naming::DirectoryConf::list(&config.directories),
            config.storages.clone(),
            config.resolver,
            Arc::new(mp_naming::DeviceTopology),
        );
        Self {
            directories,
            directory_values,
            naming: config.naming,
            storages: config.storages,
            exclude_words: crate::files::exclude_words(&config.exclude_words),
            parse_options: config.parse_options,
            scrape_follow_tmdb: config.scrape_follow_tmdb,
            max_failed_retries: config.max_failed_retries,
            delete_mounted_empty_dirs: true,
        }
    }

    /// 本次请求的存储身份快照（`StorageSnapshot.capture()`）。
    #[must_use]
    pub fn snapshot(&self) -> StorageSnapshot {
        StorageSnapshot::new(&self.storages)
    }

    /// 选中目录的完整配置（`TransferDirectoryConf` 形状）。
    fn directory_payload(&self, found: &mp_naming::DirectoryConf) -> Option<Map<String, Value>> {
        let index = self
            .directories
            .dirs()
            .iter()
            .position(|d| std::ptr::eq(d, found))?;
        let raw = self.directory_values.get(index)?;
        mp_transfer::snapshot::directory_dump(raw).ok()
    }
}

/// 配置来源（每个请求与每次执行读取一次）。
pub trait FlowEnvSource: Send + Sync {
    /// 读取当前配置。
    fn load(&self) -> BoxFuture<'_, Result<FlowEnv, String>>;
}

/// 工作流中的任务（Python `TransferTask` 中 `mp-transfer` 未建模的字段一并携带）。
#[derive(Debug, Clone)]
pub struct FlowTask {
    /// 准入与规划使用的任务。
    pub task: TransferTask,
    /// 下载历史。
    pub download_history: Option<DownloadHistoryRow>,
    /// 批次标识。
    pub transfer_batch_id: Option<String>,
    /// 元数据由持久快照恢复（启动回放的任务）。
    pub meta_restored: bool,
    /// 终态是否已原子结算。
    pub terminal_settled: bool,
}

impl FlowTask {
    /// 作业视图引用。
    #[must_use]
    pub fn job_ref(&self) -> JobTaskRef<'_> {
        JobTaskRef {
            fileitem: &self.task.fileitem,
            meta: self.task.meta.as_ref(),
            media: self.task.mediainfo.as_ref(),
            downloader: self.task.downloader.as_deref(),
            download_hash: self.task.download_hash.as_deref(),
            username: self.task.username.as_deref(),
            download_path: self
                .task
                .target_directory
                .as_ref()
                .and_then(|dir| dir.get("download_path"))
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty()),
        }
    }

    fn preview_source(&self) -> PreviewSource<'_> {
        PreviewSource {
            fileitem: &self.task.fileitem,
            meta: self.task.meta.as_ref(),
            media: self.task.mediainfo.as_ref(),
        }
    }

    fn name(&self) -> String {
        display_name(&self.task.fileitem)
    }

    pub(crate) fn preview(&self) -> bool {
        self.task.is_preview()
    }
}

/// `do_transfer` 的参数（公开签名 `TransferChain.do_transfer` 与内部 `_run_transfer_workflow` 的扩展参数）。
///
/// 目录监控（#49 的 `TransferIntake`）只需设置 `fileitem`（以及按需的 `downloader`/`download_hash`），其余保持缺省，
/// 即 Python `do_transfer(fileitem=..., background=True)`。
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct TransferRequest {
    /// 文件项（文件或目录）。
    pub fileitem: FileItem,
    /// 显式元数据。
    pub meta: Option<MetaInfo>,
    /// 已识别的媒体信息。
    pub mediainfo: Option<MediaInfo>,
    /// 未提供媒体信息时的媒体类型提示。
    pub mtype: Option<MediaType>,
    /// 请求级识别与刮削数据源。
    pub media_source: Option<String>,
    /// 数据源原生 ID（与来源成对传入）。
    pub media_id: Option<String>,
    /// 目标目录配置（`TransferDirectoryConf` 形状）。
    pub target_directory: Option<Map<String, Value>>,
    /// 目标存储。
    pub target_storage: Option<String>,
    /// 目标路径。
    pub target_path: Option<String>,
    /// 整理方式。
    pub transfer_type: Option<String>,
    /// 是否刮削。
    pub scrape: Option<bool>,
    /// 媒体库类型子目录。
    pub library_type_folder: Option<bool>,
    /// 媒体库类别子目录。
    pub library_category_folder: Option<bool>,
    /// 季。
    pub season: Option<i64>,
    /// 集数定位。
    pub epformat: Option<EpisodeFormat>,
    /// 最小文件大小（MB）。
    pub min_filesize: i64,
    /// 下载器。
    pub downloader: Option<String>,
    /// 下载 hash。
    pub download_hash: Option<String>,
    /// 强制整理（跳过历史判定）。
    pub force: bool,
    /// 后台运行（进入整理队列）。
    pub background: bool,
    /// 手动整理。
    pub manual: bool,
    /// 仅预览。
    pub preview: bool,
    /// 同步整理同媒体附加文件。
    pub sync_extra_files: bool,
    /// 确认存在待整理任务后需要清理的旧目标。
    pub cleanup_dest_fileitem: Option<FileItem>,
    /// 清理已有成功记录后重新整理。
    pub reorganize: bool,
    /// 内部恢复调用绑定的既有持久任务。
    pub recovery_admission: Option<TransferAdmission>,
    /// 前端显式选中的文件。
    pub selected_fileitems: Option<Vec<FileItem>>,
    /// 返回实际阶段回执。
    pub report_results: bool,
    /// 在预览、历史清理及任务准入前跳过成功记录。
    pub skip_success: bool,
    /// 下载器报告尚未下载完成的文件（相对 `fileitem`）。
    pub incomplete_files: Vec<String>,
}

impl TransferRequest {
    /// `do_transfer(fileitem)` 的缺省参数（`background=True`，其余为空）。
    #[must_use]
    pub fn new(fileitem: FileItem) -> Self {
        Self {
            fileitem,
            meta: None,
            mediainfo: None,
            mtype: None,
            media_source: None,
            media_id: None,
            target_directory: None,
            target_storage: None,
            target_path: None,
            transfer_type: None,
            scrape: None,
            library_type_folder: None,
            library_category_folder: None,
            season: None,
            epformat: None,
            min_filesize: 0,
            downloader: None,
            download_hash: None,
            force: false,
            background: true,
            manual: false,
            preview: false,
            sync_extra_files: false,
            cleanup_dest_fileitem: None,
            reorganize: false,
            recovery_admission: None,
            selected_fileitems: None,
            report_results: false,
            skip_success: false,
            incomplete_files: Vec::new(),
        }
    }
}

/// 整理工作流的依赖。
pub struct FlowDeps {
    /// 数据库连接池。
    pub pool: PgPool,
    /// 时钟。
    pub clock: HistoryClock,
    /// 本进程租约持有者标识。
    pub owner_id: String,
    /// 本地存储。
    pub storage: LocalStorage,
    /// 扩展名规则。
    pub rules: SharedRules,
    /// 识别端口。
    pub recognizer: Arc<dyn FlowRecognizer>,
    /// 配置来源。
    pub env: Arc<dyn FlowEnvSource>,
    /// 失败计数缓存（生产为进程共享的 [`FailedRetryCache::global`]，与整理历史接口、目录监控共用）。
    pub retry_cache: &'static FailedRetryCache,
    /// 结算事务内的附加写入（生产为 #48 的 `transfer.*` 结果事件）。
    pub effects: Option<Arc<dyn SettlementEffects>>,
    /// 结算后的后续动作（生产为 #48 的 AI 接管与通知聚合；前台手动整理的成功结算不调用，见
    /// `ForegroundManual`）。
    pub followup: Option<Arc<dyn TransferFollowup>>,
    /// 刮削事件的发送端（生产为事件总线上的 `metadata.scrape`）；为空时不发出事件。
    pub scrape: Option<ScrapeSink>,
    /// 契约测试接缝：设置时 [`TransferFlow::put_to_queue`] 不准入、不入队，把任务交给探针并以其返回值作为
    /// 是否接收（Python 契约以记录器替换 `put_to_queue`）。生产装配保持 `None`。
    pub queue_probe: Option<QueueProbe>,
}

/// 前台手动整理（`manual` 且非后台）的结算后续动作：成功结算不做后续动作，失败照常处理。
///
/// Python `notify_successful_transfer` 对 `task.manual and not task.background` 保持静默；Rust 版成功结算的
/// 后续动作只有成功通知（刮削与下载器联动不走此钩子，在执行收口时直接调用），因此整体跳过。
struct ForegroundManual<'a>(&'a dyn TransferFollowup);

impl TransferFollowup for ForegroundManual<'_> {
    fn settled<'b>(
        &'b self,
        task_id: &'b str,
        settled: &'b SettledTask,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'b>> {
        if settled.transferinfo.success {
            return Box::pin(async {});
        }
        self.0.settled(task_id, settled)
    }
}

/// 见 [`FlowDeps::queue_probe`]。
pub type QueueProbe = Arc<dyn Fn(&FlowTask) -> bool + Send + Sync>;

/// [`FlowEnv::from_config`] 的输入：一次读取的系统配置与部署配置。
pub struct FlowConfig {
    /// `Directories` 系统配置（原样 JSON）。
    pub directories: Value,
    /// `Storages` 系统配置。
    pub storages: Vec<StorageRecord>,
    /// 分类解析器（活动分类策略）。
    pub resolver: mp_naming::CategoryResolver,
    /// 命名配置。
    pub naming: NamingSettings,
    /// `TransferExcludeWords` 系统配置（原样 JSON）。
    pub exclude_words: Value,
    /// 识别选项。
    pub parse_options: Arc<ParseOptions>,
    /// `SCRAP_FOLLOW_TMDB`。
    pub scrape_follow_tmdb: bool,
    /// `TRANSFER_MAX_FAILED_RETRIES`。
    pub max_failed_retries: i64,
}

impl std::fmt::Debug for FlowConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlowConfig").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for FlowDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlowDeps").finish_non_exhaustive()
    }
}

/// 历史目标清理（`__cleanup_transfer_destination`/`__observe_cleanup_destination`）。
struct Cleanup<'a> {
    deleter: mp_history::MediaFileDeleter<'a>,
}

impl DestinationCleanup for Cleanup<'_> {
    fn cleanup<'a>(
        &'a self,
        item: &'a FileItem,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, String>> + Send + 'a>>
    {
        Box::pin(async move {
            if item.path.as_ref().is_none_or(|p| p.is_empty()) {
                return Ok(false);
            }
            if !self.deleter.exists(item).await.map_err(|e| e.0)? {
                return Ok(true);
            }
            self.deleter.delete_media_file(item).await.map_err(|e| e.0)
        })
    }

    fn observe<'a>(
        &'a self,
        item: &'a FileItem,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, String>> + Send + 'a>>
    {
        Box::pin(async move {
            if item.path.as_ref().is_none_or(|p| p.is_empty()) {
                return Ok(false);
            }
            self.deleter
                .exists(item)
                .await
                .map(|exists| !exists)
                .map_err(|e| e.0)
        })
    }
}

/// 一次执行的结果。
#[derive(Debug)]
pub(crate) struct Performed {
    /// 是否成功。
    pub status: bool,
    /// 提示。
    pub message: String,
    /// 整理结果（预览或已结算）。
    pub info: Option<TransferInfo>,
}

impl Performed {
    fn plain(status: bool, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            info: None,
        }
    }
}

/// 整理工作流（`TransferChain` 中与请求、执行和队列相关的部分）。
pub struct TransferFlow {
    pub(crate) deps: FlowDeps,
    pub(crate) leases: TransferLeases,
    pub(crate) execution: ExecutionRepository,
    pub(crate) jobs: JobView,
    /// 各作业已成功整理的目标文件（`_success_target_files`），作业结束时取走。
    target_files: std::sync::Mutex<HashMap<JobId, Vec<String>>>,
    /// 未结束的整理批次（`_scrape_batches`）。
    pub(crate) batches: Batches,
    pub(crate) stopped: AtomicBool,
    pub(crate) queue: crate::queue::QueueState,
    pub(crate) downloader: crate::downloader::DownloaderState,
}

impl std::fmt::Debug for TransferFlow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferFlow").finish_non_exhaustive()
    }
}

/// 新的整理租约持有者标识（Python `uuid.uuid4().hex`）。
#[must_use]
pub fn new_owner_id() -> String {
    uuid4().replace('-', "")
}

/// `uuid.uuid4()` 文本。
fn uuid4() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        bytes = nanos.to_le_bytes();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().fold(String::with_capacity(32), |mut out, b| {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
        out
    });
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn bind_item(snapshot: &StorageSnapshot, item: &mut FileItem) {
    if let Some(storage) = item.storage.as_mut().filter(|s| !s.is_empty()) {
        *storage = snapshot.get_id(storage);
    }
    for child in item.children.iter_mut().flatten() {
        bind_item(snapshot, child);
    }
}

fn bind_directory(snapshot: &StorageSnapshot, payload: &mut Map<String, Value>) {
    for key in ["storage", "library_storage"] {
        if let Some(Value::String(storage)) = payload.get_mut(key)
            && !storage.is_empty()
        {
            *storage = snapshot.get_id(storage);
        }
    }
}

pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::Bool(b)) => *b,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `_requires_automatic_category`。
fn requires_automatic_category(task: &TransferTask) -> bool {
    let directory = task.target_directory.as_ref();
    if directory
        .is_some_and(|d| truthy(d.get("media_category_id")) || truthy(d.get("media_category")))
    {
        return false;
    }
    if let Some(flag) = task.library_category_folder {
        return flag;
    }
    directory.is_some_and(|d| d.get("library_category_folder") == Some(&Value::Bool(true)))
}

/// `_transfer_validation_error`。
fn validation_error(task: &TransferTask) -> Option<String> {
    let media = task.mediainfo.as_ref()?;
    if !requires_automatic_category(task) || truthy(media.get("category")) {
        return None;
    }
    Some(if truthy(media.get("tmdb_id")) {
        "TMDB 信息未匹配到媒体分类，无法按媒体类别整理".to_owned()
    } else {
        "媒体识别结果未匹配到媒体分类，无法按媒体类别整理".to_owned()
    })
}

/// `apply_download_history_classification`。
pub(crate) fn apply_history_classification(
    media: &MediaInfo,
    history: &DownloadHistoryRow,
) -> MediaInfo {
    let text = |v: &Option<String>| v.clone().map(Value::String);
    let snapshot = mp_transfer::classification::persisted_snapshot(
        text(&history.media_category_id).as_ref(),
        text(&history.media_category).as_ref(),
        text(&history.classification_rule_id).as_ref(),
        history
            .classification_policy_revision
            .map(Value::from)
            .as_ref(),
        text(&history.classification_source).as_ref(),
    );
    mp_transfer::classification::apply_snapshot(media, &snapshot)
}

/// `_download_history_media_type`。
fn history_media_type(history_type: &str, fallback: Option<MediaType>) -> Option<MediaType> {
    match MediaType::from_zh(history_type) {
        None | Some(MediaType::Unknown) => fallback,
        Some(kind) => Some(kind),
    }
}

impl TransferFlow {
    /// 由依赖构造（队列尚未启动）。
    #[must_use]
    pub fn new(deps: FlowDeps) -> Self {
        let admissions = TransferAdmissions::new(deps.pool.clone(), deps.clock.clone());
        let leases = TransferLeases::new(admissions, deps.owner_id.clone());
        let execution = ExecutionRepository::new(deps.pool.clone(), deps.clock.clone());
        Self {
            deps,
            leases,
            execution,
            jobs: JobView::new(),
            target_files: std::sync::Mutex::default(),
            batches: Batches::new(),
            stopped: AtomicBool::new(false),
            queue: crate::queue::QueueState::default(),
            downloader: crate::downloader::DownloaderState::default(),
        }
    }

    /// 本进程租约。
    #[must_use]
    pub fn leases(&self) -> &TransferLeases {
        &self.leases
    }

    pub(crate) fn pool(&self) -> &PgPool {
        &self.deps.pool
    }

    /// 作业视图。
    #[must_use]
    pub fn jobs(&self) -> &JobView {
        &self.jobs
    }

    /// 本地存储。
    #[must_use]
    pub fn storage(&self) -> &LocalStorage {
        &self.deps.storage
    }

    /// 识别端口（手动整理按来源与编号预先识别时使用，#51）。
    #[must_use]
    pub fn recognizer(&self) -> &Arc<dyn FlowRecognizer> {
        &self.deps.recognizer
    }

    /// 读取当前配置。
    ///
    /// # Errors
    ///
    /// 配置读取失败。
    pub async fn load_env(&self) -> FlowResult<FlowEnv> {
        self.deps.env.load().await.map_err(FlowError::Runtime)
    }

    pub(crate) fn policy<'a>(&'a self, env: &FlowEnv) -> RetryPolicy<'a> {
        RetryPolicy::new(self.deps.retry_cache, env.max_failed_retries)
    }

    /// `do_transfer`：整理一个文件或目录（公开入口，#49 `TransferIntake` 与 HTTP 接口调用）。
    ///
    /// 返回 Python 的 `(成功标识, 错误信息或回执字典)`。返回的 future 是 `Send` 的：工作流在独立阻塞线程上
    /// 驱动（见 [`crate::detach`]）。
    ///
    /// # Errors
    ///
    /// 配置读取、数据库或集数定位模板错误（Python 中以异常抛出）。
    pub async fn do_transfer(
        self: &Arc<Self>,
        request: TransferRequest,
        continue_callback: Option<ContinueFn>,
    ) -> FlowResult<WorkflowResult> {
        let flow = Arc::clone(self);
        crate::detach::detached(move || async move {
            Box::pin(flow.do_transfer_local(request, continue_callback.as_deref())).await
        })
        .await
    }

    /// [`Self::do_transfer`] 的当前线程版本（future 不保证 `Send`）。
    ///
    /// # Errors
    ///
    /// 同 [`Self::do_transfer`]。
    pub async fn do_transfer_local(
        &self,
        request: TransferRequest,
        continue_callback: ContinueCallback<'_>,
    ) -> FlowResult<WorkflowResult> {
        let env = self.load_env().await?;
        Box::pin(self.run_workflow(&env, request, continue_callback)).await
    }

    /// `_normalize_transfer_identity`。
    async fn normalize_identity(&self, request: &mut TransferRequest) -> Result<(), String> {
        let explicit = request.media_source.is_some() || request.media_id.is_some();
        let (mut source, mut id) =
            normalize_identity(request.media_source.as_deref(), request.media_id.as_deref());
        if explicit && (source.is_none() || id.is_none()) {
            request.media_source = source;
            request.media_id = id;
            return Err("整理任务需要同时提供有效的 media_source 和 media_id".into());
        }
        if !explicit && let Some(media) = &request.mediainfo {
            (source, id) = normalize_identity(media.media_source(), media.media_id());
        }
        if explicit && request.mediainfo.is_none() {
            request.mediainfo = self
                .deps
                .recognizer
                .recognize_media(IdQuery {
                    mtype: request.mtype,
                    media_source: source.clone().unwrap_or_default(),
                    media_id: id.clone().unwrap_or_default(),
                    episode_group: None,
                })
                .await;
            if request.mediainfo.is_none() {
                request.media_source = source;
                request.media_id = id;
                return Err("未识别到媒体信息，请检查媒体来源和媒体 ID 后重试".into());
            }
        }
        request.media_source = source;
        request.media_id = id;
        Ok(())
    }

    /// `_run_transfer_workflow`。
    ///
    /// # Errors
    ///
    /// 同 [`Self::do_transfer`]。
    #[allow(clippy::too_many_lines)]
    pub async fn run_workflow(
        &self,
        env: &FlowEnv,
        mut request: TransferRequest,
        continue_callback: ContinueCallback<'_>,
    ) -> FlowResult<WorkflowResult> {
        // `_compose_cancel_aware_callback`：用户停止整理队列后，正在扫描、入队或逐个执行的请求随即中止；预览不受影响。
        let epoch = self.cancel_epoch();
        let not_cancelled = move || {
            self.cancel_epoch() == epoch && continue_callback.is_none_or(|callback| callback())
        };
        let continue_callback: ContinueCallback<'_> = if request.preview {
            continue_callback
        } else {
            Some(&not_cancelled)
        };
        // `_bind_transfer_request_storage`
        let snapshot = request.recovery_admission.is_none().then(|| env.snapshot());
        if let Some(snapshot) = &snapshot {
            bind_item(snapshot, &mut request.fileitem);
            if let Some(directory) = &mut request.target_directory {
                bind_directory(snapshot, directory);
            }
            if let Some(storage) = request.target_storage.as_mut().filter(|s| !s.is_empty()) {
                *storage = snapshot.get_id(storage);
            }
            if let Some(item) = &mut request.cleanup_dest_fileitem {
                bind_item(snapshot, item);
            }
            for item in request.selected_fileitems.iter_mut().flatten() {
                bind_item(snapshot, item);
            }
        }
        if let Err(message) = self.normalize_identity(&mut request).await {
            return Ok(WorkflowResult::failure(message));
        }
        let fileitem = request.fileitem.clone();
        let mut submission =
            SubmissionCollector::new(request.report_results, Some(fileitem.clone()));
        let batch_id = uuid4();
        let mut batch_mtype = request.mediainfo.as_ref().and_then(MediaInfo::media_type);
        if matches!(batch_mtype, None | Some(MediaType::Unknown)) {
            batch_mtype = request.mtype;
        }
        let preview = request.preview;
        let background = request.background && !preview;
        let has_template = request
            .epformat
            .as_ref()
            .is_some_and(EpisodeFormat::has_template);
        let formater = request
            .epformat
            .as_ref()
            .map(FormatParser::from_episode_format)
            .transpose()?;
        let rules = self.deps.rules.current();
        let unreadable = std::sync::atomic::AtomicBool::new(false);
        let scan = Scan {
            storage: &self.deps.storage,
            rules: &rules,
            stopped: &self.stopped,
            continue_callback,
            unreadable: &unreadable,
        };
        // 有文件没能登记时，种子留给下一轮扫描补齐。
        let forget_scan = || {
            self.forget_transfer_scan(
                request.downloader.as_deref(),
                request.download_hash.as_deref(),
            );
        };
        let cancelled = |submission: SubmissionCollector| {
            forget_scan();
            submission.result(
                false,
                &[format!("{} 已取消", display_name(&fileitem))],
                false,
                Vec::new(),
            )
        };
        let collected = scan
            .collect(CollectRequest {
                fileitem: &fileitem,
                min_filesize: request.min_filesize,
                epformat: request.epformat.as_ref(),
                selected_fileitems: request.selected_fileitems.as_deref(),
                incomplete_files: &request.incomplete_files,
                exclude_words: &env.exclude_words,
            })
            .await;
        let (mut items, matched_template) = match collected {
            Ok(found) => found,
            Err(FlowError::Interrupted) => return Ok(cancelled(submission)),
            Err(error) => return Err(error),
        };
        if unreadable.load(std::sync::atomic::Ordering::Relaxed) {
            forget_scan();
        }
        if let Some(snapshot) = &snapshot {
            for (item, _) in &mut items {
                bind_item(snapshot, item);
            }
        }
        let path = path_text(&fileitem).unwrap_or_else(|| "None".into());
        if items.is_empty() {
            if has_template && !matched_template {
                tracing::info!("{path} 未匹配到集数定位模板，跳过整理");
                submission.record(
                    &fileitem,
                    ReceiptState::Skipped,
                    Some("未匹配到集数定位模板，跳过整理"),
                    None,
                );
                return Ok(submission.result(true, &[], preview, Vec::new()));
            }
            tracing::warn!("{path} 没有找到可整理的媒体文件");
            return Ok(WorkflowResult::failure(format!(
                "{} 没有找到可整理的媒体文件",
                display_name(&fileitem)
            )));
        }
        let mut conn = self.deps.pool.acquire().await?;
        let policy = self.policy(env);
        let items = self
            .filter_manual_history(
                &mut conn,
                items,
                request.manual && request.skip_success,
                &mut submission,
                snapshot.as_ref(),
            )
            .await?;
        let items = self
            .filter_pending(
                items,
                !(request.manual || preview || request.recovery_admission.is_some()),
                &mut submission,
                snapshot.as_ref(),
            )
            .await?;
        if items.is_empty() {
            return Ok(submission.result(true, &[], preview, Vec::new()));
        }
        let planner = CandidatePlanner {
            meta: request.meta.as_ref(),
            season: request.season,
            formater: formater.as_ref(),
            has_template,
            exclude_words: &env.exclude_words,
            download_hash: request.download_hash.as_deref(),
            sync_extra_files: request.sync_extra_files,
            fileitem: &fileitem,
            parse_options: &env.parse_options,
            rules: &rules,
            storage: &self.deps.storage,
            directories: &env.directories,
            continue_callback,
        };
        let (items, inherited) = match planner.plan_file_items(&mut conn, items).await {
            Ok(result) => result,
            Err(FlowError::Interrupted) => return Ok(cancelled(submission)),
            Err(error) => return Err(error),
        };
        let planned_count = items.len();
        if preview {
            tracing::info!("正在预览 {planned_count} 个文件的整理路径...");
        } else {
            tracing::info!("正在计划整理 {planned_count} 个文件...");
        }
        submission.expect(&items);
        let context = BuildContext {
            env,
            request: &request,
            planner: &planner,
            inherited: &inherited,
            batch_mtype,
            batch_id: &batch_id,
            background,
            preview,
            snapshot: snapshot.as_ref(),
            policy: &policy,
            continue_callback,
            cancel_epoch: epoch,
        };
        // 目录监控逐文件调用，没有完整的批次边界，结束后仍需静默窗口等待同组的后续文件。
        let single = fileitem.kind.as_deref() == Some("file") && !request.manual;
        self.batches.open(&batch_id, single);
        let mut built = BuiltTasks::default();
        let result = self
            .build_tasks(&mut conn, &context, items, &mut submission, &mut built)
            .await;
        drop(conn);
        if result.is_err() {
            self.cancel_unexecuted(&built.tasks);
        }
        self.close_batch(&batch_id);
        match result {
            Ok(()) => {}
            Err(FlowError::Interrupted) => return Ok(cancelled(submission)),
            Err(error) => return Err(error),
        }
        let BuiltTasks {
            tasks,
            mut all_success,
            mut errors,
            skipped_history_count,
            skipped_torrents,
        } = built;
        let preview_items = self
            .execute_tasks(
                env,
                tasks,
                preview,
                continue_callback,
                &mut all_success,
                &mut errors,
                &mut submission,
            )
            .await;
        if skipped_history_count == planned_count && !skipped_torrents.is_empty() {
            for (hash, downloader) in &skipped_torrents {
                tracing::info!("补充设置下载任务已整理标签：{hash}");
                self.mark_torrent_completed_if_done(env, Some(hash), Some(downloader))
                    .await;
            }
        }
        Ok(submission.result(all_success, &errors, preview, preview_items))
    }

    /// `_filter_manual_transfer_history`：规划前跳过已有成功记录的候选。
    async fn filter_manual_history(
        &self,
        conn: &mut sqlx::PgConnection,
        items: Vec<Candidate>,
        skip_success: bool,
        submission: &mut SubmissionCollector,
        snapshot: Option<&StorageSnapshot>,
    ) -> FlowResult<Vec<Candidate>> {
        if !skip_success {
            return Ok(items);
        }
        let mut pending = Vec::new();
        for (item, bluray) in items {
            let storage = item
                .storage
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "local".into());
            let aliases = snapshot
                .map(|s| s.get_aliases(&storage))
                .unwrap_or_default();
            if has_successful_history(conn, &item, &aliases, false).await? {
                submission.record_history_skip(&item);
            } else {
                pending.push((item, bluray));
            }
        }
        Ok(pending)
    }

    /// `_filter_automatic_pending_transfers`：自动发现跳过已有持久任务的源文件。
    async fn filter_pending(
        &self,
        items: Vec<Candidate>,
        enabled: bool,
        submission: &mut SubmissionCollector,
        snapshot: Option<&StorageSnapshot>,
    ) -> FlowResult<Vec<Candidate>> {
        if !enabled {
            return Ok(items);
        }
        let mut out = Vec::new();
        for (item, bluray) in items {
            if let Some(task_id) = self.leases.pending_task_for(&item, snapshot).await? {
                let message = "源文件已有持久整理任务，由原任务继续处理";
                submission.record(&item, ReceiptState::Skipped, Some(message), None);
                tracing::debug!(
                    "{} {message}：{task_id}",
                    path_text(&item).unwrap_or_default()
                );
            } else {
                out.push((item, bluray));
            }
        }
        Ok(out)
    }
}

/// 成功记录的源或成功移动目标（`_get_successful_manual_transfer_histories`）。
///
/// # Errors
///
/// 数据库错误。
pub async fn successful_histories(
    conn: &mut sqlx::PgConnection,
    item: &FileItem,
    aliases: &[String],
    recursive: bool,
) -> FlowResult<Vec<transfer_history::TransferHistoryRow>> {
    let Some(path) = path_text(item).filter(|p| !p.is_empty()) else {
        return Ok(Vec::new());
    };
    let storage = item
        .storage
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".into());
    let mut references = vec![storage];
    for alias in aliases {
        if !references.contains(alias) {
            references.push(alias.clone());
        }
    }
    let mut found: indexmap::IndexMap<i32, transfer_history::TransferHistoryRow> =
        indexmap::IndexMap::new();
    for reference in &references {
        let mut rows =
            transfer_history::list_success_by_src(conn, &path, Some(reference), recursive).await?;
        rows.extend(
            transfer_history::list_success_move_by_dest(conn, &path, Some(reference), recursive)
                .await?,
        );
        for row in rows {
            found.insert(row.id, row);
        }
    }
    Ok(found.into_values().collect())
}

async fn has_successful_history(
    conn: &mut sqlx::PgConnection,
    item: &FileItem,
    aliases: &[String],
    recursive: bool,
) -> FlowResult<bool> {
    Ok(!successful_histories(conn, item, aliases, recursive)
        .await?
        .is_empty())
}

/// `posix` 的再导出（供队列模块规范路径）。
#[must_use]
pub(crate) fn normalized(path: &str) -> String {
    posix(path)
}
