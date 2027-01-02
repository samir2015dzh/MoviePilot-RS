//! 整理请求工作流（Python `app/chain/transfer/workflow.py` 的 `do_transfer`/`_run_transfer_workflow`、
//! `_build_transfer_tasks`、`_execute_transfer_tasks`，`execution.py` 的 `__handle_transfer`/`__perform_transfer`/
//! `__handle_transfer_execution_error`，以及 `records.py` 的手动整理历史判定）。

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use mp_history::download_history::DownloadHistoryRow;
use mp_history::projection::normalize_identity;
use mp_history::retry::{FailedRetryCache, FileFingerprint, RetryPolicy};
use mp_history::{HistoryClock, TransferHistorySnapshot, transfer_history};
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_naming::{DirQuery, DirectoryHelper, Namer, NamingSettings, NoRenameHooks};
use mp_recognize::MediaInfo;
use mp_storage::instances::{StorageRecord, StorageSnapshot};
use mp_storage::{FileItem, LocalStorage};
use mp_transfer::admission::TransferAdmissions;
use mp_transfer::error::TransferError;
use mp_transfer::lease::TransferLeases;
use mp_transfer::model::TransferAdmission;
use mp_transfer::planner::{LocalSources, PlanningContext, TransferPlanner, build_planning_input};
use mp_transfer::task::TransferTask;
use mp_transfer_exec::executor::{
    FAILURE_MESSAGE, JobSummary, MANUAL_REVIEW_MESSAGE, SettledTask, TaskExecutor, TransferFollowup,
};
use mp_transfer_exec::handler::{DestinationCleanup, HandlerEnv};
use mp_transfer_exec::repository::ExecutionRepository;
use mp_transfer_exec::settlement::SettlementEffects;
use mp_transfer_exec::transferinfo::TransferInfo;
use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::candidates::{
    Candidate, CollectRequest, ContinueCallback, ContinueFn, Scan, resolve_download_history,
};
use crate::error::{FlowError, FlowResult, SOURCE_OFFLINE_MESSAGE};
use crate::files::{SharedRules, display_name, file_key, media_year_conflict, path_text, posix};
use crate::format::{EpisodeFormat, FormatParser};
use crate::jobs::{JobId, JobTaskRef, JobView};
use crate::meta::{CandidatePlanner, InheritedMeta};
use crate::recognizer::{BoxFuture, FlowRecognizer, IdQuery, MetaQuery};
use crate::scrape::{Batches, ScrapeSink};
use crate::submission::{
    ExecutionReceipt, PreviewSource, ReceiptState, SubmissionCollector, WorkflowResult,
    build_preview_item,
};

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

/// `_build_transfer_tasks` 的上下文。
struct BuildContext<'a> {
    env: &'a FlowEnv,
    request: &'a TransferRequest,
    planner: &'a CandidatePlanner<'a>,
    inherited: &'a InheritedMeta,
    batch_mtype: Option<MediaType>,
    batch_id: &'a str,
    background: bool,
    preview: bool,
    snapshot: Option<&'a StorageSnapshot>,
    policy: &'a RetryPolicy<'a>,
    continue_callback: ContinueCallback<'a>,
    /// 请求开始时的队列取消世代。
    cancel_epoch: u64,
}

/// `_build_transfer_tasks` 的结果。
struct BuiltTasks {
    tasks: Vec<FlowTask>,
    all_success: bool,
    errors: Vec<String>,
    skipped_history_count: usize,
    skipped_torrents: BTreeSet<(String, String)>,
}

impl Default for BuiltTasks {
    fn default() -> Self {
        Self {
            tasks: Vec::new(),
            all_success: true,
            errors: Vec::new(),
            skipped_history_count: 0,
            skipped_torrents: BTreeSet::new(),
        }
    }
}

fn is_successful_move(history: &TransferHistorySnapshot) -> bool {
    history.status
        && history
            .row
            .mode
            .as_deref()
            .is_some_and(|mode| !mode.is_empty() && mode.contains("move"))
}

impl TransferFlow {
    /// `_get_manual_transfer_history`。
    async fn manual_history(
        &self,
        conn: &mut sqlx::PgConnection,
        policy: &RetryPolicy<'_>,
        item: &FileItem,
        include_move_dest: bool,
        aliases: &[String],
    ) -> FlowResult<Option<TransferHistorySnapshot>> {
        let Some(path) = path_text(item).filter(|p| !p.is_empty()) else {
            return Ok(None);
        };
        let storage = item.storage.as_deref();
        let extra: Vec<String> = if aliases.iter().any(|a| Some(a.as_str()) != storage) {
            aliases.to_vec()
        } else {
            Vec::new()
        };
        let history = policy.resolve_history(conn, &path, storage, &extra).await?;
        if history.is_some() || !include_move_dest {
            return Ok(history);
        }
        let mut references: Vec<Option<String>> = vec![item.storage.clone()];
        for alias in aliases {
            if !references.contains(&Some(alias.clone())) {
                references.push(Some(alias.clone()));
            }
        }
        for reference in references {
            if let Some(row) =
                transfer_history::get_by_dest(conn, &path, reference.as_deref()).await?
            {
                let snapshot = TransferHistorySnapshot::project(row, policy);
                if is_successful_move(&snapshot) {
                    return Ok(Some(snapshot));
                }
            }
        }
        Ok(None)
    }

    /// `_request_durable_transfer_retry`：旧历史返回 `None`。
    pub(crate) async fn request_durable_retry(
        &self,
        history: &TransferHistorySnapshot,
        requested_by: &str,
    ) -> Option<(bool, String)> {
        let task_id = history
            .row
            .transfer_task_id
            .as_deref()
            .filter(|t| !t.is_empty())?;
        let reason = format!("用户请求重试整理历史 #{}", history.row.id);
        match self
            .execution
            .request_retry(task_id, &reason, requested_by)
            .await
        {
            Ok(result) => Some((result.accepted, result.message)),
            Err(error) => {
                tracing::warn!(
                    "登记 durable 整理重试失败：history_id={} task_id={task_id} error={error}",
                    history.row.id
                );
                Some((false, "整理任务暂时无法重试，请稍后重试".into()))
            }
        }
    }

    /// 历史的目标位置是否已是其他成功记录的文件（洗版覆盖后两条记录同路径），是则重新整理前不能当旧目标删除。
    /// 拒绝覆盖的失败记录由调用方按是否确认重新整理决定，这里不拦。
    pub(crate) async fn target_taken_over(
        &self,
        env: &FlowEnv,
        history: &TransferHistorySnapshot,
    ) -> FlowResult<bool> {
        if history.refused_existing_target() {
            return Ok(false);
        }
        let mut conn = self.deps.pool.acquire().await?;
        let snapshot = StorageSnapshot::new(&env.storages);
        let owner =
            transfer_history::other_target_owner(&mut conn, &history.row, &snapshot).await?;
        if let Some(owner) = owner {
            tracing::info!(
                "重新整理历史 #{}：{} 已是整理记录 #{owner} 的文件，予以保留",
                history.row.id,
                history.row.dest.as_deref().unwrap_or_default()
            );
        }
        Ok(owner.is_some())
    }

    /// `_delete_manual_transfer_history`：放弃旧任务、删除旧目标与历史。
    pub(crate) async fn delete_manual_history(
        &self,
        env: &FlowEnv,
        policy: &RetryPolicy<'_>,
        history: &TransferHistorySnapshot,
        snapshot: Option<&StorageSnapshot>,
    ) -> FlowResult<(bool, String)> {
        if let Some(task_id) = history
            .row
            .transfer_task_id
            .as_deref()
            .filter(|t| !t.is_empty())
        {
            let recovery =
                mp_history::TransferRecovery::new(self.deps.pool.clone(), self.deps.clock.clone());
            let discard = recovery
                .discard_corrupt_by_history(task_id, history.row.id)
                .await?;
            if !discard.discarded {
                return Ok((false, discard.message));
            }
        }
        if let Some(dest) = history
            .row
            .dest_fileitem
            .as_ref()
            .filter(|v| truthy(Some(v)))
            && !is_successful_move(history)
            && !self.target_taken_over(env, history).await?
        {
            let Value::Object(dest) = dest else {
                return Ok((
                    false,
                    "目标文件历史数据无效，请删除该整理记录后从文件管理重新整理".into(),
                ));
            };
            let Ok(mut dest_item) = mp_transfer::snapshot::fileitem_from_payload(dest) else {
                return Ok((
                    false,
                    "目标文件历史数据无效，请删除该整理记录后从文件管理重新整理".into(),
                ));
            };
            if let Some(snapshot) = snapshot {
                bind_item(snapshot, &mut dest_item);
            }
            let dest_path = path_text(&dest_item).unwrap_or_default();
            if dest_item.storage.as_deref().is_none_or(str::is_empty) || dest_path.is_empty() {
                return Ok((
                    false,
                    "目标文件历史数据缺少存储或路径，请检查该整理记录".into(),
                ));
            }
            let rules = self.deps.rules.current();
            let deleter = mp_history::MediaFileDeleter::new(
                &self.deps.storage,
                &env.storages,
                &env.directories,
                &rules.media_exts,
            )
            .keeping(&rules.unfinished_exts);
            let outcome: Result<Option<(bool, String)>, String> = async {
                if deleter.exists(&dest_item).await.map_err(|e| e.0)? {
                    let removed = deleter.delete_media_file(&dest_item).await.map_err(|e| e.0)?;
                    if !removed && deleter.exists(&dest_item).await.map_err(|e| e.0)? {
                        return Ok(Some((
                            false,
                            format!(
                                "旧目标文件 {dest_path} 删除失败，请检查媒体库权限，或手动删除该文件后重试"
                            ),
                        )));
                    }
                }
                Ok(None)
            }
            .await;
            match outcome {
                Ok(Some(failure)) => return Ok(failure),
                Ok(None) => {}
                Err(_) => {
                    return Ok((
                        false,
                        format!("无法确认旧目标文件 {dest_path} 的状态，请检查存储后重试"),
                    ));
                }
            }
        }
        let mut conn = self.deps.pool.acquire().await?;
        transfer_history::delete_non_durable(&mut conn, history.row.id).await?;
        policy.clear_transfer_failures(
            history.row.src.as_deref(),
            Some(history.row.src_storage.as_str()),
        );
        Ok((true, String::new()))
    }

    /// `_build_transfer_tasks`：历史去重、下载历史与元数据、构建任务并准入（后台）或登记作业视图（同步）。
    /// 出错或取消时 `built` 保留已登记的任务，由调用方撤销。
    #[allow(clippy::too_many_lines)]
    async fn build_tasks(
        &self,
        conn: &mut sqlx::PgConnection,
        ctx: &BuildContext<'_>,
        items: Vec<Candidate>,
        submission: &mut SubmissionCollector,
        built: &mut BuiltTasks,
    ) -> FlowResult<()> {
        let request = ctx.request;
        let explicit_identity = request.media_source.is_some() || request.media_id.is_some();
        let mut cleanup_assigned = false;
        for (item, bluray) in items {
            let interrupted = self.stopped.load(std::sync::atomic::Ordering::SeqCst)
                || ctx.continue_callback.is_some_and(|callback| !callback());
            if interrupted {
                return Err(FlowError::Interrupted);
            }
            let file_path = path_text(&item).unwrap_or_default();
            let file_name = crate::files::base_name(&file_path);
            let storage = item
                .storage
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "local".into());
            let aliases = ctx
                .snapshot
                .map(|s| s.get_aliases(&storage))
                .unwrap_or_default();
            if (!request.force || request.reorganize || (request.manual && explicit_identity))
                && !ctx.preview
            {
                let mut history = self
                    .manual_history(
                        conn,
                        ctx.policy,
                        &item,
                        request.manual && request.reorganize,
                        &aliases,
                    )
                    .await?;
                if let Some(found) = history.clone()
                    && request.manual
                    && (request.reorganize || !found.status)
                {
                    if !request.reorganize
                        && !explicit_identity
                        && let Some((accepted, message)) = self
                            .request_durable_retry(&found, "manual_reorganize")
                            .await
                    {
                        if accepted {
                            submission.record(&item, ReceiptState::RetryWait, Some(&message), None);
                            tracing::info!("{message}");
                        } else {
                            submission.record(&item, ReceiptState::Failed, Some(&message), None);
                            built.all_success = false;
                            tracing::error!("{message}");
                            built.errors.push(message);
                        }
                        continue;
                    }
                    // 没有确认重新整理时，拒绝覆盖所指向的已有文件不属于失败任务，不能随历史一起删除。
                    let found = if request.reorganize {
                        found
                    } else {
                        found.without_refused_target()
                    };
                    let (deleted, message) = self
                        .delete_manual_history(ctx.env, ctx.policy, &found, ctx.snapshot)
                        .await?;
                    if !deleted {
                        submission.record(&item, ReceiptState::Failed, Some(&message), None);
                        built.all_success = false;
                        tracing::error!("{message}");
                        built.errors.push(message);
                        continue;
                    }
                    tracing::info!("{file_path} 已清理旧整理记录，继续重新整理。");
                    history = None;
                }
                if let Some(found) = history {
                    let fingerprint = FileFingerprint {
                        size: item.size,
                        modify_time: item.modify_time,
                        fileid: item.fileid.clone().filter(|f| !f.is_empty()),
                    };
                    let description = ctx.policy.describe_history_gate(Some(&found), &fingerprint);
                    let mut skip = true;
                    if !request.manual {
                        let action = ctx.policy.evaluate_history_gate(
                            Some(&found),
                            &fingerprint,
                            Some(found.retry_count),
                        );
                        if !action.is_skip() {
                            tracing::info!("{file_path} 命中{description}，重新送入整理");
                            skip = false;
                        }
                    }
                    if skip {
                        let message = format!("{} 已整理过", display_name(&item));
                        submission.record(
                            &item,
                            if found.status {
                                ReceiptState::Skipped
                            } else {
                                ReceiptState::Failed
                            },
                            Some(&message),
                            None,
                        );
                        built.skipped_history_count += 1;
                        if !found.status {
                            built.all_success = false;
                        }
                        let hash = request
                            .download_hash
                            .clone()
                            .or_else(|| found.row.download_hash.clone());
                        let downloader = request
                            .downloader
                            .clone()
                            .or_else(|| found.row.downloader.clone());
                        if let (Some(hash), Some(downloader)) = (
                            hash.filter(|h| !h.is_empty()),
                            downloader.filter(|d| !d.is_empty()),
                        ) {
                            built.skipped_torrents.insert((hash, downloader));
                        }
                        tracing::info!(
                            "{file_path} 已整理过（{description}），如需重新处理，请删除整理记录。"
                        );
                        built.errors.push(message);
                        continue;
                    }
                }
            }
            let download_history = resolve_download_history(
                conn,
                &ctx.env.directories,
                &file_path,
                bluray,
                request.download_hash.as_deref(),
            )
            .await?;
            let file_meta = ctx
                .planner
                .build_file_context(
                    conn,
                    &item,
                    download_history.as_ref(),
                    ctx.inherited.get(&file_key(&item)),
                )
                .await?;
            let Some(file_meta) = file_meta else {
                let message = format!("{file_name} 无法识别有效信息");
                submission.record(&item, ReceiptState::Failed, Some(&message), None);
                built.all_success = false;
                tracing::error!("{message}");
                built.errors.push(message);
                continue;
            };
            let (downloader, download_hash) = match &download_history {
                Some(history)
                    if request.downloader.is_none() || request.download_hash.is_none() =>
                {
                    (history.downloader.clone(), history.download_hash.clone())
                }
                _ => (request.downloader.clone(), request.download_hash.clone()),
            };
            let mut task_media = request.mediainfo.clone();
            if !request.manual
                && task_media
                    .as_ref()
                    .is_some_and(|media| media_year_conflict(&file_meta, media))
            {
                task_media = None;
            }
            let mut task = TransferTask::new(item.clone());
            task.meta = Some(file_meta);
            task.mediainfo = task_media;
            task.media_source.clone_from(&request.media_source);
            task.media_id.clone_from(&request.media_id);
            task.mtype = ctx.batch_mtype;
            task.target_directory.clone_from(&request.target_directory);
            task.target_storage.clone_from(&request.target_storage);
            task.target_path.clone_from(&request.target_path);
            task.transfer_type.clone_from(&request.transfer_type);
            task.scrape = request.scrape;
            task.library_type_folder = request.library_type_folder;
            task.library_category_folder = request.library_category_folder;
            task.downloader = downloader;
            task.download_hash = download_hash;
            task.manual = Some(request.manual);
            task.background = Some(ctx.background);
            task.preview = Some(ctx.preview);
            let cleanup_intent = if !ctx.preview && !cleanup_assigned {
                request.cleanup_dest_fileitem.as_ref()
            } else {
                None
            };
            if let Some(snapshot) = ctx.snapshot {
                task.bind_storage_identity(snapshot.clone());
            }
            task.bind_planning_input(build_planning_input(&task, cleanup_intent)?)?;
            if let Some(admission) = &request.recovery_admission
                && item.storage.as_deref() == Some(admission.storage.as_str())
                && path_text(&item).as_deref() == Some(admission.src_path.as_str())
            {
                task.bind_admission_task_id(admission.task_id.clone());
                self.leases.bind_claimed(&mut task, admission)?;
                task.bind_planning_input(admission.planning_input.clone())?;
                if let Some(checkpoint) = &admission.checkpoint {
                    task.bind_plan_checkpoint(checkpoint.clone());
                }
            }
            let flow_task = FlowTask {
                task,
                download_history,
                transfer_batch_id: Some(ctx.batch_id.to_owned()),
                meta_restored: false,
                terminal_settled: false,
            };
            let queued = if ctx.background {
                match Box::pin(self.put_to_queue_at(flow_task, ctx.cancel_epoch)).await {
                    Ok(queued) => queued,
                    Err(FlowError::Interrupted) => return Err(FlowError::Interrupted),
                    Err(error) => {
                        tracing::error!("{} 加入整理队列失败：{error}", display_name(&item));
                        self.forget_transfer_scan(
                            request.downloader.as_deref(),
                            request.download_hash.as_deref(),
                        );
                        let message =
                            if matches!(error, FlowError::Transfer(TransferError::Conflict(_))) {
                                error.to_string()
                            } else {
                                "未能加入整理队列，请稍后重试".to_owned()
                            };
                        built
                            .errors
                            .push(format!("{} {message}", display_name(&item)));
                        submission.record(
                            &item,
                            ReceiptState::Failed,
                            Some(&message),
                            request.target_path.as_deref(),
                        );
                        built.all_success = false;
                        continue;
                    }
                }
            } else {
                let mut flow_task = flow_task;
                let queued = self.put_to_jobview(&mut flow_task);
                if queued {
                    self.register_batch_task(&flow_task);
                    built.tasks.push(flow_task);
                } else {
                    tracing::debug!("{file_name} 已在整理列表中，跳过");
                }
                queued
            };
            if ctx.background {
                if queued {
                    submission.record(
                        &item,
                        ReceiptState::Accepted,
                        Some("已添加到整理队列"),
                        request.target_path.as_deref(),
                    );
                    tracing::info!("{file_name} 已添加到整理队列");
                } else {
                    tracing::debug!("{file_name} 已在整理队列中，跳过");
                }
            }
            if queued && cleanup_intent.is_some() {
                cleanup_assigned = true;
            }
            if !queued && request.manual {
                submission.record(
                    &item,
                    ReceiptState::Failed,
                    Some("已在整理队列中，请等待当前任务结束后重新整理"),
                    None,
                );
                built.all_success = false;
                built.errors.push(format!(
                    "{file_name} 已在整理队列中，请等待当前任务结束后重新整理"
                ));
            }
        }
        Ok(())
    }

    /// `__put_to_jobview`：固定存储身份；手动整理先清掉已退出执行的旧终态视图。
    pub(crate) fn put_to_jobview(&self, task: &mut FlowTask) -> bool {
        if task.task.manual == Some(true) {
            self.jobs.remove_task(&task.task.fileitem, true);
        }
        self.jobs.add_task(&task.job_ref(), "waiting")
    }

    /// `_cancel_unexecuted_tasks`。
    fn cancel_unexecuted(&self, tasks: &[FlowTask]) {
        for task in tasks {
            self.jobs.fail_unfinished_task(&task.task.fileitem);
            self.jobs.try_remove_job(&task.job_ref());
            self.finish_batch_task(task);
        }
    }

    /// `_execute_transfer_tasks`：同步消费已登记的任务。
    #[allow(clippy::too_many_arguments)]
    async fn execute_tasks(
        &self,
        env: &FlowEnv,
        tasks: Vec<FlowTask>,
        preview: bool,
        continue_callback: ContinueCallback<'_>,
        all_success: &mut bool,
        errors: &mut Vec<String>,
        submission: &mut SubmissionCollector,
    ) -> Vec<Map<String, Value>> {
        let mut preview_items: Vec<Map<String, Value>> = Vec::new();
        let total = tasks.len();
        if total == 0 {
            return preview_items;
        }
        if !preview {
            tracing::info!("开始整理，共 {total} 个文件 ...");
        }
        let mut tasks = tasks;
        for index in 0..tasks.len() {
            let cancelled = self.stopped.load(std::sync::atomic::Ordering::SeqCst)
                || continue_callback.is_some_and(|callback| !callback());
            if cancelled {
                self.cancel_unexecuted(&tasks[index..]);
                *all_success = false;
                errors.push("整理已取消，剩余文件未执行".into());
                break;
            }
            let task = &mut tasks[index];
            let (status, message, terminal, durable_settled, info) =
                Box::pin(self.run_one(env, task)).await;
            let mut status = status;
            let mut message = message;
            if let Some(info) = &info {
                submission.capture(index, info);
                if preview {
                    preview_items.push(build_preview_item(task.preview_source(), info));
                }
            }
            if terminal && !durable_settled {
                status = false;
                message = "整理任务结果暂未确认，后台将自动重试".into();
            }
            let durable_state = if submission.enabled && !task.terminal_settled {
                self.durable_state(task).await
            } else {
                None
            };
            submission.execution(ExecutionReceipt {
                task_index: index,
                source: task.preview_source(),
                terminal_settled: task.terminal_settled,
                success: status,
                message: &message,
                durable_state: durable_state.as_deref(),
                target_dir: task.task.target_path.as_deref(),
            });
            let source = path_text(&task.task.fileitem);
            if status {
                if preview {
                    self.jobs.finish_task(&task.job_ref());
                    self.jobs.try_remove_job(&task.job_ref());
                }
            } else {
                *all_success = false;
                if !message.starts_with("整理任务已转入人工复核") {
                    tracing::warn!("{} {message}", task.name());
                }
                errors.push(format!("{} {message}", task.name()));
                if preview {
                    self.jobs.fail_task(&task.job_ref());
                    self.jobs.try_remove_job(&task.job_ref());
                    let last_source = preview_items
                        .last()
                        .and_then(|item| item.get("source"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if preview_items.is_empty() || last_source != source {
                        let failure = TransferInfo {
                            success: false,
                            message: Some(message.clone()),
                            ..TransferInfo::default()
                        };
                        preview_items.push(build_preview_item(task.preview_source(), &failure));
                    }
                }
            }
        }
        preview_items
    }

    /// `_submission_execution_state`。
    async fn durable_state(&self, task: &FlowTask) -> Option<String> {
        let task_id = task.task.admission_task_id().filter(|t| !t.is_empty())?;
        match self.execution.get_snapshot(task_id).await {
            Ok(snapshot) => snapshot.map(|s| s.state.as_str().to_owned()),
            Err(error) => {
                tracing::error!("读取整理提交回执状态失败：{task_id} - {error}");
                Some("unknown".into())
            }
        }
    }

    /// 执行一个已登记任务：认领、执行、收口与结束执行（同步路径与队列 worker 共用）。
    ///
    /// 返回 `(状态, 提示, 是否终态, 终态是否已确认, 整理结果)`。
    pub(crate) async fn run_one(
        &self,
        env: &FlowEnv,
        task: &mut FlowTask,
    ) -> (bool, String, bool, bool, Option<TransferInfo>) {
        let preview = task.preview();
        let mut terminal = false;
        let result: FlowResult<Performed> = async {
            if !preview {
                self.leases
                    .claim_for_execution(&mut task.task, None, |t| build_planning_input(t, None))
                    .await?;
            }
            self.jobs.start_execution(&task.task.fileitem);
            Box::pin(self.handle_transfer(env, task)).await
        }
        .await;
        let (status, message, info) = match result {
            Ok(performed) => {
                terminal = preview || task.task.plan_checkpoint().is_some();
                (performed.status, performed.message, performed.info)
            }
            Err(error) => {
                if task.terminal_settled {
                    terminal = true;
                }
                let (status, message) = self.handle_execution_error(task, &error).await;
                (status, message, None)
            }
        };
        let durable_settled = self.finish_job_execution(task, terminal).await;
        (status, message, terminal, durable_settled, info)
    }

    /// `__finish_job_execution`。
    async fn finish_job_execution(&self, task: &FlowTask, terminal: bool) -> bool {
        self.jobs.finish_execution(&task.task.fileitem);
        if task.preview() {
            return true;
        }
        if terminal {
            if task.terminal_settled {
                if let (Some(task_id), Some(token)) =
                    (task.task.admission_task_id(), task.task.lease_token())
                {
                    self.leases.forget(task_id, token);
                }
                return true;
            }
            self.leases
                .release_task(&task.task, Some("整理终态未完成 durable 原子结算"))
                .await;
            return false;
        }
        self.leases.release_task(&task.task, None).await;
        true
    }

    /// `__handle_transfer_execution_error`。
    async fn handle_execution_error(&self, task: &FlowTask, error: &FlowError) -> (bool, String) {
        let preview = task.preview();
        let excluded = matches!(
            error,
            FlowError::Transfer(
                TransferError::Conflict(_)
                    | TransferError::LeaseLost(_)
                    | TransferError::ExecutionConflict(_)
            )
        );
        let mut manual_review = false;
        if !preview
            && !task.terminal_settled
            && !excluded
            && let (Some(task_id), Some(token)) =
                (task.task.admission_task_id(), task.task.lease_token())
        {
            match self
                .execution
                .isolate_unhandled_failure(task_id, token, &error.to_string())
                .await
            {
                Ok(isolated) => manual_review = isolated,
                Err(record_error) => tracing::error!("记录整理执行异常失败：{record_error}"),
            }
        }
        let message = if manual_review {
            tracing::warn!(
                "{} 已转入人工复核，未自动重放；请打开整理队列查看详情，确认外部操作状态后再决定是否重试：{error}",
                task.name()
            );
            MANUAL_REVIEW_MESSAGE.to_owned()
        } else {
            tracing::error!("{} 整理任务处理出现错误：{error}", task.name());
            if matches!(
                error,
                FlowError::Transfer(TransferError::Conflict(_)) | FlowError::SourceOffline
            ) {
                error.to_string()
            } else {
                FAILURE_MESSAGE.to_owned()
            }
        };
        if !preview {
            if let FlowError::Transfer(TransferError::ExecutionConflict(text)) = error
                && let (Some(task_id), Some(token)) =
                    (task.task.admission_task_id(), task.task.lease_token())
                && let Err(cleanup) = self
                    .execution
                    .discard_conflict(
                        task_id,
                        token,
                        &mp_transfer_exec::ExecError::Conflict(text.clone()),
                    )
                    .await
            {
                tracing::error!("清理损坏整理任务 durable 证据失败：{task_id} - {cleanup}");
            }
            self.jobs.fail_unfinished_task(&task.task.fileitem);
            self.jobs.try_remove_job(&task.job_ref());
        }
        // 没有取得租约时还没进入 `perform_transfer`，批次任务在这里结束。
        self.finish_batch_task(task);
        (false, message)
    }

    /// `__handle_transfer`：执行并记录检查点前的失败。
    async fn handle_transfer(&self, env: &FlowEnv, task: &mut FlowTask) -> FlowResult<Performed> {
        let result = self.perform_transfer(env, task).await;
        let failure = match &result {
            Err(error) => Some(error.to_string()),
            Ok(performed) if !performed.status && task.task.plan_checkpoint().is_none() => {
                Some(performed.message.clone())
            }
            Ok(_) => None,
        };
        if let Some(failure) = failure {
            self.record_uncheckpointed_failure(task, &failure).await;
        }
        result
    }

    /// `__record_uncheckpointed_failure`。
    async fn record_uncheckpointed_failure(&self, task: &FlowTask, error: &str) {
        if task.preview() || task.task.plan_checkpoint().is_some() {
            return;
        }
        let (Some(task_id), Some(token)) = (task.task.admission_task_id(), task.task.lease_token())
        else {
            return;
        };
        if let Err(record_error) = self
            .leases
            .admissions()
            .record_planning_failure(task_id, token, error)
            .await
        {
            tracing::error!("记录整理规划前失败原因出错：{record_error}");
        }
    }

    fn planner<'a>(&'a self, env: &'a FlowEnv, sources: &'a LocalSources) -> TransferPlanner<'a> {
        TransferPlanner {
            leases: &self.leases,
            context: PlanningContext {
                namer: Namer {
                    settings: &env.naming,
                    resolver: env.directories.resolver(),
                    hooks: &NoRenameHooks,
                },
                directories: &env.directories,
                sources,
            },
        }
    }

    /// 执行已冻结计划并结算（`__handle_planned_transfer` → 执行器）。
    async fn execute_planned(&self, env: &FlowEnv, task: &mut FlowTask) -> FlowResult<Performed> {
        let task_id = task
            .task
            .admission_task_id()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| FlowError::Runtime("整理任务缺少持久任务身份".into()))?
            .to_owned();
        let token = task
            .task
            .lease_token()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| FlowError::Runtime("整理任务缺少执行租约".into()))?
            .to_owned();
        let rules = self.deps.rules.current();
        let deleter = mp_history::MediaFileDeleter::new(
            &self.deps.storage,
            &env.storages,
            &env.directories,
            &rules.media_exts,
        )
        .keeping(&rules.unfinished_exts);
        let cleanup = Cleanup { deleter };
        let handler_env = HandlerEnv {
            storage: &self.deps.storage,
            parse_options: &env.parse_options,
            subtitle_exts: &rules.subtitle_exts,
            audio_exts: &rules.audio_exts,
            media_exts: &rules.media_exts,
            cleanup: Some(&cleanup),
        };
        let foreground = self
            .deps
            .followup
            .as_deref()
            .filter(|_| task.task.manual == Some(true) && task.task.background != Some(true))
            .map(ForegroundManual);
        let followup = match &foreground {
            Some(foreground) => Some(foreground as &dyn TransferFollowup),
            None => self.deps.followup.as_deref(),
        };
        let executor = TaskExecutor {
            repository: &self.execution,
            env: &handler_env,
            retry: self.policy(env),
            fault: None,
            effects: self.deps.effects.as_deref(),
            followup,
            transfer_batch_id: task.transfer_batch_id.as_deref(),
        };
        let outcome = executor.execute(&task_id, &token).await;
        let info = outcome.settled.as_ref().map(|s| s.transferinfo.clone());
        if let Some(settled) = &outcome.settled {
            task.terminal_settled = true;
            if settled.transferinfo.success {
                self.jobs.finish_task(&task.job_ref());
                self.record_scrape_target(task, &settled.transferinfo).await;
            } else {
                self.jobs.fail_task(&task.job_ref());
            }
            if let Some(job) = self.job_summary(task, &settled.transferinfo) {
                let files = job.target_files.clone();
                // 前台手动整理的结果由页面直接给出，不发通知（`task.background or not task.manual`）。
                if let (None, Some(followup)) = (&foreground, &self.deps.followup) {
                    followup.job_finished(settled, job).await;
                }
                if task.transfer_batch_id.is_none() {
                    self.send_job_scrape(task, &settled.transferinfo, &files)
                        .await;
                }
            }
            if !task.preview() {
                self.downloader_settled(
                    env,
                    &task.job_ref(),
                    settled.transferinfo.transfer_type.as_deref(),
                    settled.settlement.history_id,
                )
                .await;
            }
        } else if outcome.error.is_some() {
            self.jobs.fail_unfinished_task(&task.task.fileitem);
            self.jobs.try_remove_job(&task.job_ref());
        }
        Ok(Performed {
            status: outcome.status,
            message: outcome.message,
            info,
        })
    }

    /// 登记本次成功整理的目标文件；任务所属作业全部到达终态时返回作业汇总。
    ///
    /// 没有大小的源文件（目录）按 0 计，汇总为 0 时由通知方改用整理结果累计的字节数；Python 会统计本地源目录，
    /// 移动整理后同样为 0。
    fn job_summary(&self, task: &FlowTask, info: &TransferInfo) -> Option<JobSummary> {
        let job = task.job_ref();
        let id = crate::jobs::job_id(&job);
        let files = info.file_list_new.clone().unwrap_or_default();
        let mut pending = self
            .target_files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if info.success && !files.is_empty() {
            pending.entry(id.clone()).or_default().extend(files.clone());
        }
        let season = job.meta?.begin_season;
        if !self.jobs.is_finished(&job) {
            return None;
        }
        let mut target_files = pending.remove(&id).unwrap_or(files);
        drop(pending);
        let mut seen = std::collections::HashSet::new();
        target_files.retain(|file| seen.insert(file.clone()));
        let done = self.jobs.success_tasks(job.media, season);
        Some(JobSummary {
            count: done.len(),
            size: done.iter().filter_map(|task| task.fileitem.size).sum(),
            episodes: self.jobs.season_episodes(job.media, season),
            target_files,
        })
    }

    /// 把确定性规划拒绝冻结并结算（`__checkpoint_planning_rejection`）。
    async fn reject(
        &self,
        env: &FlowEnv,
        task: &mut FlowTask,
        error: &str,
    ) -> FlowResult<Performed> {
        if task.preview() {
            let info = TransferInfo {
                fail_list: Some(path_text(&task.task.fileitem).into_iter().collect()),
                ..TransferInfo::failure(
                    error,
                    &task.task.fileitem,
                    task.task.transfer_type.as_deref().unwrap_or_default(),
                    false,
                )
            };
            return Ok(Performed {
                status: false,
                message: error.to_owned(),
                info: Some(info),
            });
        }
        let sources = LocalSources(self.deps.storage.clone());
        self.planner(env, &sources)
            .checkpoint_rejection(&mut task.task, error)
            .await?;
        self.execute_planned(env, task).await
    }

    /// `_recognize_task_meta`。
    async fn recognize_task_meta(&self, task: &mut FlowTask) -> Option<MediaInfo> {
        let query = MetaQuery {
            mtype: task.task.mtype,
            media_source: task.task.media_source.clone(),
            media_id: task
                .task
                .media_source
                .as_ref()
                .and(task.task.media_id.clone()),
            episode_group: None,
        };
        let meta = task.task.meta.as_mut()?;
        let info = self.deps.recognizer.recognize_by_meta(meta, query).await?;
        Some(match &task.download_history {
            Some(history) => apply_history_classification(&info, history),
            None => info,
        })
    }

    /// 识别任务的媒体：下载记录带编号时按编号，否则按文件名元数据。
    async fn identify(&self, task: &mut FlowTask) -> Option<MediaInfo> {
        let mut media;
        let mut need_images = false;
        if let Some(history) = task.download_history.clone() {
            let conflict = task.task.meta.as_ref().is_some_and(|meta| {
                crate::files::is_movie_year_conflict(
                    meta,
                    history.year.clone().map(Value::String).as_ref(),
                    Some(history.media_type.as_str()),
                )
            });
            let has_identity = history
                .media_source
                .as_deref()
                .is_some_and(|s| !s.is_empty())
                && history.media_id.as_deref().is_some_and(|s| !s.is_empty());
            if has_identity && !conflict {
                media = self
                    .deps
                    .recognizer
                    .recognize_media(IdQuery {
                        mtype: history_media_type(&history.media_type, task.task.mtype),
                        media_source: history.media_source.clone().unwrap_or_default(),
                        media_id: history.media_id.clone().unwrap_or_default(),
                        episode_group: history.episode_group.clone(),
                    })
                    .await;
                need_images = true;
                media = media.map(|m| apply_history_classification(&m, &history));
            } else {
                if conflict {
                    tracing::info!(
                        "{} 文件年份 {} 与下载记录年份 {} 不一致，按文件名重新识别",
                        task.name(),
                        task.task
                            .meta
                            .as_ref()
                            .and_then(|m| m.year.clone())
                            .unwrap_or_else(|| "None".into()),
                        history.year.clone().unwrap_or_else(|| "None".into())
                    );
                }
                media = self.recognize_task_meta(task).await;
            }
        } else {
            media = self.recognize_task_meta(task).await;
        }
        if need_images && let Some(found) = media.take() {
            media = Some(self.deps.recognizer.obtain_images(found).await);
        }
        if let (Some(found), Some(source)) = (media.as_mut(), task.task.media_source.clone()) {
            found.set("scrape_source", Value::String(source));
        }
        media
    }

    /// 数据源连不上时把任务留到稍后重试，不记失败：否则断网期间下完的文件失败几次后就停掉自动整理了。
    async fn defer_offline(&self, task: &FlowTask) -> FlowError {
        if let Some(task_id) = task.task.admission_task_id() {
            self.leases.postpone(task_id);
        }
        self.leases
            .release_task(&task.task, Some(SOURCE_OFFLINE_MESSAGE))
            .await;
        FlowError::SourceOffline
    }

    /// `__perform_transfer`：执行冻结计划，或识别、规划并执行新任务。
    #[allow(clippy::too_many_lines)]
    async fn perform_transfer(&self, env: &FlowEnv, task: &mut FlowTask) -> FlowResult<Performed> {
        let result = self.perform_inner(env, task).await;
        self.jobs.try_remove_job(&task.job_ref());
        self.finish_batch_task(task);
        result
    }

    #[allow(clippy::too_many_lines)]
    async fn perform_inner(&self, env: &FlowEnv, task: &mut FlowTask) -> FlowResult<Performed> {
        // 用户归属与识别路径无关：下载器轮询可能已预载媒体信息，入库通知仍要回到发起下载的用户。
        if task.task.username.as_deref().is_none_or(str::is_empty)
            && let Some(history) = &task.download_history
        {
            task.task.username.clone_from(&history.username);
        }
        if task.task.plan_checkpoint().is_some() && !task.preview() {
            return self.execute_planned(env, task).await;
        }
        if task.task.meta.is_none() {
            return self
                .reject(
                    env,
                    task,
                    "整理规划输入缺少文件名元数据，请重新预览并确认季集信息后重新整理",
                )
                .await;
        }
        let mut media = task.task.mediainfo.clone();
        let mut changed = false;
        if media.is_none() {
            let (found, offline) = mp_media::outage::watch(self.identify(task)).await;
            media = found;
            if media.is_none() {
                if task.preview() {
                    return Ok(Performed::plain(false, "未识别到媒体信息"));
                }
                if offline {
                    return Err(self.defer_offline(task).await);
                }
                return self.reject(env, task, "未识别到媒体信息").await;
            }
            changed = true;
        }
        let mut media = media.unwrap_or_default();
        if !task.task.planning_context_restored()
            && let Some(meta) = task.task.meta.clone()
        {
            media = self
                .deps
                .recognizer
                .supplement_tmdb_info(media, &meta)
                .await;
        }
        task.task.mediainfo = Some(media.clone());
        if !env.scrape_follow_tmdb && media.media_source() == Some("themoviedb") {
            let mut conn = self.deps.pool.acquire().await?;
            let kind = media
                .media_type()
                .map(MediaType::as_str)
                .unwrap_or_default();
            let history = transfer_history::get_by_media_identity(
                &mut conn,
                "themoviedb",
                media.media_id().unwrap_or_default(),
                Some(kind),
            )
            .await?;
            if let Some(history) = history {
                let current = media.get("title").cloned().unwrap_or(Value::Null);
                let title = history.title.map_or(Value::Null, Value::String);
                if current != title {
                    media.set("title", title);
                    changed = true;
                }
            }
        }
        if changed {
            task.task.mediainfo = Some(media.clone());
            if !self.jobs.migrate_task(&task.job_ref()) {
                tracing::info!("{} 已存在整理任务，跳过重复处理", task.name());
                return Ok(Performed::plain(
                    false,
                    format!("{} 已在整理队列中", task.name()),
                ));
            }
        }
        let tmdb_id = media
            .get("tmdb_id")
            .and_then(Value::as_i64)
            .filter(|id| *id != 0);
        if media.media_type() == Some(MediaType::Tv)
            && let Some(tmdb_id) = tmdb_id
            && task.task.episodes_info.as_ref().is_none_or(Vec::is_empty)
            && !task.task.planning_context_restored()
        {
            let season = if let Some(season) = media.season().and_then(Value::as_i64) {
                season
            } else {
                let seq = task
                    .task
                    .meta
                    .as_ref()
                    .map(MetaInfo::season_seq)
                    .unwrap_or_default();
                if !seq.is_empty() && seq.chars().all(|c| c.is_ascii_digit()) {
                    seq.parse().unwrap_or(1)
                } else {
                    1
                }
            };
            let group = media
                .get("episode_group")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let episodes = self
                .deps
                .recognizer
                .tmdb_episodes(tmdb_id, season, group.as_deref())
                .await;
            task.task.episodes_info = Some(
                episodes
                    .into_iter()
                    .filter_map(|e| match e {
                        Value::Object(map) => Some(map),
                        _ => None,
                    })
                    .collect(),
            );
        }
        if task.task.target_directory.is_none() {
            let src_path = path_text(&task.task.fileitem).unwrap_or_default();
            let query = match task.task.target_path.as_deref() {
                Some(dest) => DirQuery {
                    include_unsorted: false,
                    storage: None,
                    src_path: None,
                    target_storage: task.task.target_storage.as_deref(),
                    dest_path: Some(dest),
                },
                None => DirQuery {
                    include_unsorted: false,
                    storage: task.task.fileitem.storage.as_deref(),
                    src_path: Some(&src_path),
                    target_storage: task.task.target_storage.as_deref(),
                    dest_path: None,
                },
            };
            let found = env
                .directories
                .get_dir(Some(&media), &query)
                .and_then(|d| env.directory_payload(d));
            task.task.target_directory = found.map(|mut payload| {
                if let Some(snapshot) = task.task.storage_snapshot() {
                    bind_directory(snapshot, &mut payload);
                }
                payload
            });
        }
        if task
            .task
            .target_storage
            .as_deref()
            .is_none_or(str::is_empty)
            && let Some(directory) = &task.task.target_directory
        {
            task.task.target_storage = directory
                .get("library_storage")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        if let Some(error) = validation_error(&task.task) {
            tracing::error!("{} {error}", task.name());
            if task.preview() {
                return Ok(Performed::plain(false, error));
            }
            return self.reject(env, task, &error).await;
        }
        self.jobs.running_task(&task.job_ref());
        let sources = LocalSources(self.deps.storage.clone());
        let checkpoint = self
            .planner(env, &sources)
            .plan_and_checkpoint(&mut task.task)
            .await?;
        if task.preview() {
            let payload = Value::Object(checkpoint.to_payload());
            let plan = mp_transfer_exec::plan::PlanView::parse(&payload)
                .map_err(|()| FlowError::Runtime("整理计划检查点无效".into()))?;
            let info = mp_transfer_exec::handler::frozen_result(&plan)
                .map_err(|error| FlowError::Runtime(error.to_string()))?
                .ok_or_else(|| FlowError::Runtime("预览计划没有返回结果".into()))?;
            return Ok(Performed {
                status: info.success,
                message: info.message.clone().unwrap_or_default(),
                info: Some(info),
            });
        }
        self.execute_planned(env, task).await
    }
}

/// `posix` 的再导出（供队列模块规范路径）。
#[must_use]
pub(crate) fn normalized(path: &str) -> String {
    posix(path)
}
