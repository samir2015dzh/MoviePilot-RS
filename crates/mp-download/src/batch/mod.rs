//! 批量下载与缺集记账（工单 #58；Python `app/chain/download/batch.py`、`app/chain/download/selection.py`
//! 的候选准备与电影阶段、`app/application/download/selection.py`）。
//!
//! [`batch_download`] 按缺集字典在候选中组合择优下载：
//!
//! 1. 准备：排除待人工确认的候选，`ResourceSelection` 钩子可替换候选，排序，订阅来源读取失败冷却台账；
//! 2. 本批集数限制与候选自身限制取交集（钩子替换候选后仍生效）；
//! 3. 按本批关联目标核对待确认提交（#57）：同源刚确认的任务计入已下载并扣减缺集，其余转正与仍待确认的
//!    范围建立本批防重保护；
//! 4. 电影、整季、完整集、拆包四个阶段依次提交（#56 的 `download_single`），只在成功提交后扣减缺集；
//!    受理未确认封锁对应季、集，明确拒绝写本批冷却，只针对目标集的拒绝只封锁“候选 + 这几集”。
//!
//! # 端口
//!
//! [`BatchPort`] 是批量阶段用到的全部边界：资源选择钩子、排序、失败冷却台账、待确认核对、单资源提交、
//! 种子获取、失败记录与系统停止状态。生产实现 [`SubmitterBatch`] 由 [`crate::submission::DownloadSubmitter`]
//! 与宿主的 [`BatchHooks`]（插件的资源选择事件、排序配置、停止状态）组成。
//!
//! # 与 Python 的有意差异
//!
//! - 剩余缺集按升序记账（Python 用集合差，顺序取决于散列；小集号时同为升序）。
//! - 不兼容插件替换的旧签名下载入口（`_accepts_keyword`）：Rust 的下载入口固定为 `download_single`。
//! - 单资源提交的结算写库失败返回错误并中断本批（Python 抛出异常，同样中断）。

mod cooldown;
mod run;
pub mod selection;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use mp_history::download_failure::DownloadFailureSnapshot;
use mp_meta::ParseOptions;
use mp_torrent::FetchOutcome;
use mp_torrent::domain::{self as torrent_rules, EpisodeSelection};
use serde_json::Value;

pub use cooldown::candidate_cooldowns;
pub use selection::{NoExists, NotExistMediaInfo};

use crate::pending::PendingReconciliationResult;
use crate::records::failure::{FailureContext, FailureRecordInput, build_failure_record};
use crate::submission::chain::record_parts;
use crate::submission::{
    BoxFuture, DownloadContext, DownloadSubmitter, SubmissionError, SubmitArgs, SubmitOutcome,
    SubscriptionGovernance, TorrentInfo,
};

/// 各阶段原样传给单资源下载的调用参数（Python `_BatchDownloadOptions`，治理边界单独传）。
#[derive(Debug, Clone, Default)]
pub struct BatchOptions {
    /// 保存路径（`<storage>:<path>`、本地路径或下载目录名称）。
    pub save_path: Option<String>,
    /// 通知渠道。
    pub channel: Option<String>,
    /// 下载来源（`Subscribe|{...}`、消息入口等）。
    pub source: Option<String>,
    /// 用户 ID。
    pub userid: Value,
    /// 用户名或插件名。
    pub username: Option<String>,
    /// 指定下载器。
    pub downloader: Option<String>,
    /// 下载来源自定义识别词（多行文本）。
    pub custom_words: Option<String>,
}

/// 批量下载用到的全部边界。
pub trait BatchPort: Send + Sync {
    /// `ResourceSelection` 链式事件：插件替换候选时返回新列表。
    fn resource_selection<'a>(
        &'a self,
        contexts: &'a [DownloadContext],
        downloader: Option<&'a str>,
        origin: Option<&'a str>,
    ) -> BoxFuture<'a, Option<Vec<DownloadContext>>>;

    /// `TorrentHelper().sort_torrents(contexts)`。
    fn sort_contexts(&self, contexts: Vec<DownloadContext>) -> BoxFuture<'_, Vec<DownloadContext>>;

    /// 失败冷却台账中仍有效的记录（`get_active_by_fingerprints(fingerprints, now_time)`）。
    fn active_failures<'a>(
        &'a self,
        fingerprints: &'a [String],
    ) -> BoxFuture<'a, Result<HashMap<String, DownloadFailureSnapshot>, String>>;

    /// `reconcile_pending_downloads(target_keys=...)`（#57）。
    fn reconcile_pending<'a>(
        &'a self,
        target_keys: &'a [String],
    ) -> BoxFuture<'a, Result<PendingReconciliationResult, SubmissionError>>;

    /// `download_single(..., return_detail=True)`（#56）。
    fn download_single<'a>(
        &'a self,
        context: &'a mut DownloadContext,
        args: &'a SubmitArgs,
        governance: Option<&'a dyn SubscriptionGovernance>,
    ) -> BoxFuture<'a, Result<SubmitOutcome, SubmissionError>>;

    /// `download_torrent(torrent, on_failure=..., retry=False, notify=False)`：只读取种子核对集数。
    fn fetch_torrent<'a>(&'a self, torrent: &'a TorrentInfo) -> BoxFuture<'a, FetchOutcome>;

    /// `_record_download_failure(context, error_msg, downloader, source, ttl_seconds=...)`。
    fn record_failure<'a>(
        &'a self,
        context: &'a DownloadContext,
        error_msg: &'a str,
        downloader: Option<&'a str>,
        source: Option<&'a str>,
        ttl_seconds: i64,
    ) -> BoxFuture<'a, ()>;

    /// 标题识别选项（自定义识别词等）。
    fn parse_options(&self) -> &ParseOptions;

    /// 视频后缀（`RMT_MEDIAEXT`，小写含点）。
    fn video_extensions(&self) -> &[String];

    /// 系统是否正在停止（`runtime_stop_state.is_system_stopped`）。
    fn is_stopped(&self) -> bool;
}

/// `get_torrent_episodes(files, custom_words, episode_selection_for_context(context))`：种子文件清单中
/// 视频文件在目标季中的全部集号（冲突文件不贡献集数）。
fn torrent_episodes(
    port: &dyn BatchPort,
    context: &DownloadContext,
    files: &[String],
    custom_words: Option<&[String]>,
) -> BTreeSet<i64> {
    let options = port.parse_options();
    let selection: Option<EpisodeSelection> = match (&context.meta, &context.torrent) {
        (Some(meta), torrent) => {
            let title = torrent.as_ref().map(|t| t.title().unwrap_or_default());
            let description = torrent.as_ref().and_then(TorrentInfo::description);
            torrent_rules::episode_selection_for_context(
                Some(meta),
                title
                    .as_deref()
                    .map(|title| (title, description.as_deref())),
                options,
            )
        }
        (None, _) => None,
    };
    let extensions: Vec<String> = port
        .video_extensions()
        .iter()
        .map(|ext| ext.to_lowercase())
        .collect();
    let mut episodes = BTreeSet::new();
    for file in files {
        if file.is_empty() {
            continue;
        }
        let suffix = torrent_rules::path_suffix(file).to_lowercase();
        if suffix.is_empty() || !extensions.contains(&suffix) {
            continue;
        }
        episodes.extend(torrent_rules::torrent_file_episodes(
            torrent_rules::path_name(file),
            custom_words,
            selection.as_ref(),
            options,
        ));
    }
    episodes
}

/// [`batch_download`] 的结果。
#[derive(Debug, Clone)]
pub struct BatchOutcome {
    /// 已下载的上下文（按下载顺序，含本批刚确认转正的同源待确认任务）。
    pub downloaded: Vec<DownloadContext>,
    /// 剩余缺集；传入 `None` 时为 `None`（Python 原样返回 `None`）。
    pub no_exists: Option<NoExists>,
    /// 准备后的全部候选的最终状态（Python 中调用方持有的同一批对象会被就地修改，如按种子文件写入的识别集数）。
    pub contexts: Vec<DownloadContext>,
}

/// `batch_download`：按缺集范围在候选中组合择优下载。
///`allowed_episodes` 限制本批电视剧集数（`None` 不限制，空集合拒绝全部），
/// 在资源选择钩子之后与候选自身限制取交集。
///
/// # Errors
///
/// 待确认转正或单资源提交的结算写库失败。
pub async fn batch_download(
    port: &dyn BatchPort,
    contexts: Vec<DownloadContext>,
    no_exists: Option<NoExists>,
    options: &BatchOptions,
    governance: Option<&dyn SubscriptionGovernance>,
    allowed_episodes: Option<BTreeSet<i64>>,
) -> Result<BatchOutcome, SubmissionError> {
    let had_missing = no_exists.is_some();
    let mut run = run::BatchRun::new(
        port,
        contexts,
        no_exists.unwrap_or_default(),
        options,
        governance,
        allowed_episodes,
    );
    run.run().await?;
    let downloaded = run.downloaded();
    Ok(BatchOutcome {
        downloaded,
        no_exists: had_missing.then_some(run.no_exists),
        contexts: run.contexts,
    })
}

/// 宿主提供的批量下载钩子：插件的资源选择事件、排序配置与系统停止状态。
pub trait BatchHooks: Send + Sync {
    /// `ResourceSelection` 链式事件；默认不替换。
    fn resource_selection<'a>(
        &'a self,
        contexts: &'a [DownloadContext],
        downloader: Option<&'a str>,
        origin: Option<&'a str>,
    ) -> BoxFuture<'a, Option<Vec<DownloadContext>>> {
        let _ = (contexts, downloader, origin);
        Box::pin(async { None })
    }

    /// 按当前排序配置（`TorrentsPriority`、站点上传量等）排序候选。
    fn sort_contexts(&self, contexts: Vec<DownloadContext>) -> BoxFuture<'_, Vec<DownloadContext>>;

    /// 系统是否正在停止。
    fn is_stopped(&self) -> bool {
        false
    }
}

/// 由提交链与宿主钩子组成的生产端口。
#[derive(Clone)]
pub struct SubmitterBatch {
    submitter: Arc<DownloadSubmitter>,
    hooks: Arc<dyn BatchHooks>,
}

impl std::fmt::Debug for SubmitterBatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubmitterBatch").finish_non_exhaustive()
    }
}

impl SubmitterBatch {
    /// 组装。
    #[must_use]
    pub fn new(submitter: impl Into<Arc<DownloadSubmitter>>, hooks: Arc<dyn BatchHooks>) -> Self {
        Self {
            submitter: submitter.into(),
            hooks,
        }
    }
}

impl BatchPort for SubmitterBatch {
    fn resource_selection<'a>(
        &'a self,
        contexts: &'a [DownloadContext],
        downloader: Option<&'a str>,
        origin: Option<&'a str>,
    ) -> BoxFuture<'a, Option<Vec<DownloadContext>>> {
        self.hooks.resource_selection(contexts, downloader, origin)
    }

    fn sort_contexts(&self, contexts: Vec<DownloadContext>) -> BoxFuture<'_, Vec<DownloadContext>> {
        self.hooks.sort_contexts(contexts)
    }

    fn active_failures<'a>(
        &'a self,
        fingerprints: &'a [String],
    ) -> BoxFuture<'a, Result<HashMap<String, DownloadFailureSnapshot>, String>> {
        Box::pin(async move {
            let now = self.submitter.now_text();
            let mut conn = self
                .submitter
                .pool
                .acquire()
                .await
                .map_err(|e| e.to_string())?;
            mp_history::download_failure::get_active_by_fingerprints(&mut conn, fingerprints, &now)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn reconcile_pending<'a>(
        &'a self,
        target_keys: &'a [String],
    ) -> BoxFuture<'a, Result<PendingReconciliationResult, SubmissionError>> {
        Box::pin(
            self.submitter
                .reconcile_pending_downloads(Some(target_keys), None),
        )
    }

    fn download_single<'a>(
        &'a self,
        context: &'a mut DownloadContext,
        args: &'a SubmitArgs,
        governance: Option<&'a dyn SubscriptionGovernance>,
    ) -> BoxFuture<'a, Result<SubmitOutcome, SubmissionError>> {
        Box::pin(self.submitter.download_single(context, args, governance))
    }

    fn fetch_torrent<'a>(&'a self, torrent: &'a TorrentInfo) -> BoxFuture<'a, FetchOutcome> {
        Box::pin(async move {
            let Some(enclosure) = torrent.enclosure().filter(|e| !e.is_empty()) else {
                return FetchOutcome::default();
            };
            let source = mp_torrent::TorrentSource {
                resource: mp_torrent::identity::ResourceRef {
                    site: torrent.site(),
                    site_name: torrent.site_name(),
                    page_url: torrent.page_url(),
                    enclosure: Some(enclosure),
                    ..mp_torrent::identity::ResourceRef::default()
                },
                title: torrent.title().unwrap_or_else(|| "None".to_owned()),
                site_cookie: torrent.site_cookie(),
                site_ua: torrent.site_ua(),
                site_proxy: torrent.site_proxy(),
            };
            self.submitter
                .fetcher
                .download_torrent(&source, false)
                .await
        })
    }

    fn record_failure<'a>(
        &'a self,
        context: &'a DownloadContext,
        error_msg: &'a str,
        downloader: Option<&'a str>,
        source: Option<&'a str>,
        ttl_seconds: i64,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let (media, meta, torrent) = record_parts(context);
            let input = FailureRecordInput {
                context: FailureContext {
                    media: media.as_ref(),
                    meta: meta.as_ref(),
                    torrent: torrent.as_ref(),
                },
                error_msg: Some(error_msg),
                downloader,
                source,
                episodes: None,
                ttl_seconds: Some(ttl_seconds),
                resource_backoff: false,
                downloader_scope: None,
                selection: None,
            };
            if let Some(record) =
                build_failure_record(&input, self.submitter.clock.now(), &self.submitter.tz)
            {
                self.submitter.write_failure(&record.write).await;
            }
        })
    }

    fn parse_options(&self) -> &ParseOptions {
        &self.submitter.settings().parse_options
    }

    fn video_extensions(&self) -> &[String] {
        &self.submitter.settings().video_extensions
    }

    fn is_stopped(&self) -> bool {
        self.hooks.is_stopped()
    }
}
