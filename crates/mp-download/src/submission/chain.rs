//! `download_single` 全流程（Python `DownloadSubmissionOwner`、`DownloadHistoryOwner`、
//! `DownloadDirectoryOwner`、`DownloadProcessingOwner` 与失败、待确认记录的写入部分）。

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use jiff::tz::TimeZone;
use mp_downloader::DownloadResult;
use mp_downloader::qbittorrent::{DownloadContent, SelectionContext, SubmitRequest};
use mp_history::clock::local_text_at;
use mp_history::download_history::{DownloadFileWrite, DownloadHistoryWrite};
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_naming::{DirectoryHelper, pypath};
use mp_outbox::OutboxStore;
use mp_recognize::MediaInfo;
use mp_runtime::clock::Clock;
use mp_torrent::domain::{
    self as torrent_rules, ConfirmedSelection, DownloadTaskAction, EpisodeSelection, FileIndex,
    SelectionRules,
};
use mp_torrent::{ResourceFetcher, TorrentContent, TorrentFileCache, TorrentSource};
use serde_json::{Map, Value};
use sqlx::PgPool;
use tracing::{error, info, warn};

use super::context::{
    DownloadContext, TorrentInfo, backdrop_image, media_text, media_title_year, message_image,
    poster_image, record_media, record_meta,
};
use super::message::{
    CTYPE_DOWNLOAD_ADDED, MTYPE_DOWNLOAD, MTYPE_MANUAL, NotificationMessage, non_empty,
};
use super::{
    BoxFuture, DirectorySource, DownloadMessenger, NotificationContext, ResourceDownloadEvent,
    ResourceSubmitEvent, SubmissionHooks, SubmissionRecognizer, SubscriptionGovernance,
    subscription_download_label,
};
use crate::locks::DOWNLOADER_TASK_LOCKS;
use crate::records::failure::{
    ExistingTaskRejection, FailureContext, FailureRecordInput, build_duplicate_backoff,
    build_existing_task_fingerprint, build_failure_record,
};
use crate::records::pending::{
    PendingPayloadInput, UnconfirmedDownload, build_pending_write, serialize_pending_payload,
};
use crate::records::settlement::{
    DownloadAddedEvent, DownloadAddedSettlement, Occurrence, commit_download_added,
};
use crate::records::{RecordMedia, RecordMeta, RecordTorrent, download_scope, format_ranges};
use crate::runtime::DownloaderRuntime;

/// `DOWNLOAD_TASK_UNCONFIRMED_PREFIX`。
pub const DOWNLOAD_TASK_UNCONFIRMED_PREFIX: &str = "下载任务添加成功，但获取";

/// `is_unconfirmed_download_message`：下载器已受理但任务信息尚未确认。
#[must_use]
pub fn is_unconfirmed_download_message(message: Option<&str>) -> bool {
    message.is_some_and(|m| m.starts_with(DOWNLOAD_TASK_UNCONFIRMED_PREFIX))
}

/// 写日志用的失败原因：磁力链接只留开头。
///
/// 磁力任务没有种子名称，下载器会把原文拼进失败原因，其中的 tracker 地址可能带有 passkey。
fn loggable(reason: &str) -> Cow<'_, str> {
    match reason.split_once("magnet:") {
        Some((before, _)) => format!("{before}magnet:（链接已隐藏）").into(),
        None => reason.into(),
    }
}

/// 提交链错误：成功结算写库失败（Python 抛出异常）。
#[derive(Debug, thiserror::Error)]
pub enum SubmissionError {
    /// 下载历史与 Outbox 意图写入失败。
    #[error("下载成功结算失败：{0}")]
    Settlement(#[from] crate::records::settlement::SettlementError),
}

/// `download_single` 的参数。
#[derive(Debug, Clone, Default)]
pub struct SubmitArgs {
    /// 本地种子文件（存在时读取，否则查本地种子缓存）。
    pub torrent_file: Option<PathBuf>,
    /// 已获取的种子内容或磁力链接。
    pub torrent_content: Option<TorrentContent>,
    /// 目标集号。
    pub episodes: Option<BTreeSet<i64>>,
    /// 通知渠道取值。
    pub channel: Option<String>,
    /// 下载来源（`Manual`、`Subscribe|{...}` 等）。
    pub source: Option<String>,
    /// 指定下载器。
    pub downloader: Option<String>,
    /// 保存目录（`<storage>:<path>`、本地路径或下载目录名称）。
    pub save_path: Option<String>,
    /// 用户 ID（字符串或整数）。
    pub userid: Value,
    /// 用户名。
    pub username: Option<String>,
    /// 下载任务标签。
    pub label: Option<String>,
    /// 来源识别词。
    pub custom_words: Option<String>,
    /// 用户明确指定了这个种子。
    pub user_specified: bool,
}

/// `download_single(..., return_detail=True)` 的结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SubmitOutcome {
    /// 下载器任务哈希；失败为 `None`。
    pub hash: Option<String>,
    /// 失败或说明文本。
    pub error: Option<String>,
}

impl SubmitOutcome {
    fn failed(error: impl Into<String>) -> Self {
        Self {
            hash: None,
            error: Some(error.into()),
        }
    }
}

/// 提交链的运行配置（`ChainRuntimeConfig` 的相关字段）。
#[derive(Debug, Clone)]
pub struct SubmissionSettings {
    /// `media_extensions`：视频、下载临时、字幕与音轨后缀（小写，含点）。
    pub media_extensions: Vec<String>,
    /// `video_extensions`：视频后缀（`RMT_MEDIAEXT`）。
    pub video_extensions: Vec<String>,
    /// 标题识别选项（自定义识别词等）。
    pub parse_options: Arc<ParseOptions>,
    /// 正在下载页面地址（`MP_DOMAIN("#/downloading")`）。
    pub downloading_url: Option<String>,
    /// 本地种子缓存（`torrents` 区域）。
    pub torrent_cache: Option<Arc<TorrentFileCache>>,
}

/// 下载器调用前已校验并规范化的本地提交事实（`_PreparedDownload`）。
#[derive(Debug, Clone)]
struct Prepared {
    torrent: TorrentInfo,
    media: MediaInfo,
    meta: MetaInfo,
    content: TorrentContent,
    folder_name: String,
    file_list: Vec<String>,
    /// 最终下载保存地址（`Path(download_uri).as_posix()`）。
    download_dir: String,
    download_episodes: Option<String>,
    site_downloader: Option<String>,
}

/// 成功结算的输入（`_settle_download_success` 的参数中与本次提交相关的部分）：首次提交由 [`Prepared`] 与
/// [`SubmitArgs`] 组成，待确认转正由记录快照重建（工单 #57）。
pub(crate) struct SettleArgs<'a> {
    /// 种子信息。
    pub(crate) torrent: &'a TorrentInfo,
    /// 媒体信息。
    pub(crate) media: &'a MediaInfo,
    /// 标题元数据。
    pub(crate) meta: &'a MetaInfo,
    /// 种子内容（待确认转正为空字节）。
    pub(crate) content: &'a TorrentContent,
    /// 种子顶层目录。
    pub(crate) folder_name: &'a str,
    /// 种子文件清单。
    pub(crate) file_list: &'a [String],
    /// 实际保存目录（调用方经 `actual_download_dir` 按下载器中的任务目录确定）。
    pub(crate) download_dir: &'a str,
    /// 下载集数文本。
    pub(crate) download_episodes: Option<String>,
    /// 目标集号。
    pub(crate) episodes: Option<BTreeSet<i64>>,
    /// 通知渠道。
    pub(crate) channel: Option<String>,
    /// 下载来源。
    pub(crate) source: Option<String>,
    /// 用户 ID。
    pub(crate) userid: Value,
    /// 用户名。
    pub(crate) username: Option<String>,
    /// 来源识别词。
    pub(crate) custom_words: Option<String>,
    /// 请求指向的下载器范围（重复提交退避按它记录）。
    pub(crate) downloader_scope: String,
}

/// 下载器受理结果中结算用到的部分（`DownloadResult` 或待确认核对结果）。
pub(crate) struct Accepted<'a> {
    /// 实际下载器。
    pub(crate) downloader: Option<&'a str>,
    /// 内容布局。
    pub(crate) layout: Option<&'a str>,
    /// 下载器说明（识别任务动作）。
    pub(crate) message: &'a str,
}

type Publish =
    Arc<dyn Fn(Map<String, Value>) -> BoxFuture<'static, mp_outbox::EffectResult> + Send + Sync>;

/// 单个下载提交服务（`DownloadChain.download_single` 及其结算）。
#[derive(Clone)]
pub struct DownloadSubmitter {
    pub(crate) runtime: DownloaderRuntime,
    pub(crate) fetcher: ResourceFetcher,
    pub(crate) pool: PgPool,
    outbox: Arc<OutboxStore>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) tz: TimeZone,
    occurrence: Arc<dyn Occurrence>,
    recognizer: Arc<dyn SubmissionRecognizer>,
    hooks: Arc<dyn SubmissionHooks>,
    messenger: Arc<dyn DownloadMessenger>,
    directories: Arc<dyn DirectorySource>,
    publish: Publish,
    settings: SubmissionSettings,
}

impl std::fmt::Debug for DownloadSubmitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloadSubmitter").finish_non_exhaustive()
    }
}

/// [`DownloadSubmitter`] 的依赖。
pub struct SubmitterDeps {
    /// 已装配的下载器。
    pub runtime: DownloaderRuntime,
    /// 资源种子获取。
    pub fetcher: ResourceFetcher,
    /// 数据库连接池。
    pub pool: PgPool,
    /// Outbox 存储。
    pub outbox: Arc<OutboxStore>,
    /// 时钟。
    pub clock: Arc<dyn Clock>,
    /// 宿主本地时区（历史与台账时间文本）。
    pub tz: TimeZone,
    /// 下载事实标识来源。
    pub occurrence: Arc<dyn Occurrence>,
    /// 媒体补全与身份转换。
    pub recognizer: Arc<dyn SubmissionRecognizer>,
    /// 提交前钩子。
    pub hooks: Arc<dyn SubmissionHooks>,
    /// 消息发送。
    pub messenger: Arc<dyn DownloadMessenger>,
    /// 下载目录配置。
    pub directories: Arc<dyn DirectorySource>,
    /// 提交后立即投递 `DownloadAdded` 事件（返回 `Ok(true)` 表示已确认）。
    pub publish: Publish,
    /// 运行配置。
    pub settings: SubmissionSettings,
}

fn py_repr(value: Option<&str>) -> String {
    value.map_or_else(|| "None".to_owned(), str::to_owned)
}

fn content_hashes(content: &TorrentContent) -> BTreeSet<String> {
    match content {
        TorrentContent::Bytes(bytes) => mp_torrent::download_hashes(bytes),
        TorrentContent::Magnet(text) => mp_torrent::parse::download_hashes_text(text),
    }
}

fn content_fileinfo(content: &TorrentContent) -> (String, Vec<String>) {
    let bytes = match content {
        TorrentContent::Bytes(bytes) => bytes.as_slice(),
        TorrentContent::Magnet(text) => text.as_bytes(),
    };
    if bytes.is_empty() || mp_torrent::is_magnet_link(bytes) {
        return (String::new(), Vec::new());
    }
    mp_torrent::torrent_file_info(bytes)
}

fn content_is_empty(content: &TorrentContent) -> bool {
    match content {
        TorrentContent::Bytes(bytes) => bytes.is_empty(),
        TorrentContent::Magnet(text) => text.is_empty(),
    }
}

/// `Path(text).is_absolute()`（POSIX）。
fn is_absolute(path: &str) -> bool {
    path.starts_with('/')
}

/// 本地 Windows 盘符路径（`^[A-Za-z]:/`）。
fn windows_drive_slash(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

/// `^[A-Za-z]:[\\/]`。
fn windows_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

/// `specified_download_save_path`：空白视为未指定。
fn specified_save_path(save_path: Option<&str>) -> Option<String> {
    save_path
        .filter(|path| !mp_media::text::py_strip(path).is_empty())
        .map(str::to_owned)
}

fn to_selection(selection: &EpisodeSelection) -> crate::records::EpisodeSelection {
    crate::records::EpisodeSelection {
        season: selection.season,
        source_season: selection.source_season,
        episode_map: selection.episode_map.clone(),
    }
}

impl DownloadSubmitter {
    /// 由依赖装配。
    #[must_use]
    pub fn new(deps: SubmitterDeps) -> Self {
        Self {
            runtime: deps.runtime,
            fetcher: deps.fetcher,
            pool: deps.pool,
            outbox: deps.outbox,
            clock: deps.clock,
            tz: deps.tz,
            occurrence: deps.occurrence,
            recognizer: deps.recognizer,
            hooks: deps.hooks,
            messenger: deps.messenger,
            directories: deps.directories,
            publish: deps.publish,
            settings: deps.settings,
        }
    }

    /// 媒体补全与身份转换端口。
    #[must_use]
    pub fn recognizer(&self) -> &Arc<dyn SubmissionRecognizer> {
        &self.recognizer
    }

    /// 运行配置。
    #[must_use]
    pub fn settings(&self) -> &SubmissionSettings {
        &self.settings
    }

    pub(crate) fn now_text(&self) -> String {
        local_text_at(self.clock.now(), &self.tz)
    }

    /// 候选的季集依据（有目标集时由元数据与种子标题冻结）。
    pub(crate) fn selection_for(
        &self,
        context: &DownloadContext,
        episodes: Option<&BTreeSet<i64>>,
    ) -> Option<EpisodeSelection> {
        if episodes.is_none_or(BTreeSet::is_empty) {
            return None;
        }
        let meta = context.meta.as_ref()?;
        let torrent = context.torrent.as_ref()?;
        let title = torrent.title().unwrap_or_default();
        let description = torrent.description();
        torrent_rules::episode_selection_for_context(
            Some(meta),
            Some((title.as_str(), description.as_deref())),
            &self.settings.parse_options,
        )
    }

    /// `download_single(..., return_detail=True)`：下载单个资源并发送结果通知。
    ///
    /// # Errors
    ///
    /// 受理成功后结算写库失败。
    pub async fn download_single(
        &self,
        context: &mut DownloadContext,
        args: &SubmitArgs,
        governance: Option<&dyn SubscriptionGovernance>,
    ) -> Result<SubmitOutcome, SubmissionError> {
        let prepared = match self.prepare(context, args).await {
            Ok(prepared) => prepared,
            Err(error) => {
                if let Some(governance) = governance {
                    governance.report(
                        context,
                        "rejected",
                        Some("资源准备失败或未满足下载提交条件"),
                    );
                }
                return Ok(SubmitOutcome::failed(error));
            }
        };
        let task_hashes = content_hashes(&prepared.content);
        if let Some(reason) = self
            .apply_submit_event(&prepared, context, &task_hashes, args)
            .await
        {
            if let Some(governance) = governance {
                governance.report(context, "rejected", Some(&reason));
            }
            return Ok(SubmitOutcome::failed("下载被事件取消"));
        }
        let outcome =
            Box::pin(self.submit_prepared(&prepared, context, args, governance, &task_hashes))
                .await?;
        if let Some(governance) = governance {
            if outcome.hash.is_some() {
                governance.report(context, "submitted", None);
            } else if is_unconfirmed_download_message(outcome.error.as_deref()) {
                governance.report(
                    context,
                    "failed",
                    Some("下载器已受理但暂未确认任务信息，已保留待确认状态并暂停同目标换源"),
                );
            } else {
                governance.report(context, "failed", Some("下载器未接受该资源，未提交成功"));
            }
        }
        Ok(outcome)
    }

    /// `_apply_resource_download_event`：应用资源下载事件覆盖，并校验保存目录。
    async fn apply_download_event(
        &self,
        context: &mut DownloadContext,
        args: &SubmitArgs,
        helper: &DirectoryHelper,
    ) -> (Option<String>, Option<String>) {
        let mut save_path = specified_save_path(args.save_path.as_deref());
        let episodes: Vec<i64> = match &args.episodes {
            Some(items) if !items.is_empty() => items.iter().copied().collect(),
            _ => context
                .meta
                .as_ref()
                .map(MetaInfo::episode_list)
                .unwrap_or_default(),
        };
        let event = ResourceDownloadEvent {
            episodes,
            channel: args.channel.clone(),
            origin: args.source.clone(),
            downloader: args.downloader.clone(),
            save_path: save_path.clone(),
            userid: args.userid.clone(),
            username: args.username.clone(),
            media_category: context
                .media
                .as_ref()
                .and_then(|media| media_text(media, "category")),
        };
        let decision = self.hooks.resource_download(context, &event).await;
        if let Some(reason) = decision.cancel {
            tracing::debug!("Resource download canceled by event: {reason}");
            return (save_path, Some("下载被事件取消".to_owned()));
        }
        if let Some(path) = decision.save_path {
            save_path = specified_save_path(path.as_deref());
        }
        let Some(path) = save_path else {
            return (None, None);
        };
        match helper.validate_download_save_path(&path) {
            Ok(validated) => (Some(validated), None),
            Err(error) => {
                warn!("{error}");
                (Some(path), Some(error))
            }
        }
    }

    /// `_prepare_download_single`：补全媒体、读取种子并解析出可信下载目录。
    #[allow(clippy::too_many_lines, reason = "按 Python 的准备步骤逐项对应")]
    async fn prepare(
        &self,
        context: &mut DownloadContext,
        args: &SubmitArgs,
    ) -> Result<Prepared, String> {
        let (Some(_), Some(media), Some(meta)) = (&context.torrent, &context.media, &context.meta)
        else {
            return Err("下载上下文缺少媒体、元数据或种子信息".to_owned());
        };
        let Some(media) = self
            .recognizer
            .supplement_tmdb_info(media.clone(), meta)
            .await
        else {
            return Err("媒体信息补全失败".to_owned());
        };
        context.media = Some(media);
        let helper = self.directories.directory_helper().await.map_err(|error| {
            error!("读取下载目录配置失败：{error}");
            "未找到下载目录".to_owned()
        })?;
        let (save_path, event_error) = self.apply_download_event(context, args, &helper).await;
        if let Some(error) = event_error {
            return Err(error);
        }
        let (Some(torrent), Some(media), Some(meta)) = (
            context.torrent.clone(),
            context.media.clone(),
            context.meta.clone(),
        ) else {
            return Err("下载上下文缺少媒体或元数据信息".to_owned());
        };
        let site_downloader = torrent.site_downloader();
        let download_episodes = args
            .episodes
            .as_ref()
            .filter(|items| !items.is_empty())
            .map(|items| format_ranges(&items.iter().copied().collect::<Vec<_>>()));
        context.selected_episodes = Some(if let Some(items) = &args.episodes {
            items.iter().copied().collect()
        } else {
            let mut list = meta.episode_list();
            list.sort_unstable();
            list.dedup();
            list
        });
        let mut download_error = "下载种子内容为空".to_owned();
        let fetched = if let Some(path) = &args.torrent_file {
            if let Ok(bytes) = std::fs::read(path) {
                Some(TorrentContent::Bytes(bytes))
            } else {
                let key = path.to_string_lossy().replace('\\', "/");
                self.settings
                    .torrent_cache
                    .as_ref()
                    .and_then(|cache| cache.get(&key).ok().flatten())
                    .map(TorrentContent::Bytes)
            }
        } else if let Some(content) = args
            .torrent_content
            .clone()
            .filter(|c| !content_is_empty(c))
        {
            Some(content)
        } else {
            self.download_torrent(&torrent, args, &mut download_error)
                .await
        };
        let Some(torrent_content) = fetched.filter(|c| !content_is_empty(c)) else {
            let downloader = args.downloader.clone().or_else(|| site_downloader.clone());
            self.record_download_failure(
                context,
                FailureArgs {
                    error_msg: &download_error,
                    downloader: downloader.as_deref(),
                    source: args.source.as_deref(),
                    episodes: args.episodes.as_ref(),
                    downloader_scope: None,
                },
            )
            .await;
            return Err(download_error);
        };
        let (folder_name, file_list) = content_fileinfo(&torrent_content);
        let (storage, download_dir) =
            match resolve_media_download_dir(&helper, &media, save_path.as_deref()) {
                Ok(found) => found,
                Err(error) => {
                    if error == "未找到下载目录" {
                        let kind = media.media_type().map_or("", MediaType::as_str);
                        let text = format!("{kind} {} 未找到下载目录！", media_title_year(&media));
                        self.messenger.system_message(&text, "下载失败").await;
                    }
                    return Err(if error.is_empty() {
                        "未找到下载目录".to_owned()
                    } else {
                        error
                    });
                }
            };
        let download_uri = mp_storage::fileitem::uri(Some(&storage), Some(&download_dir));
        Ok(Prepared {
            torrent,
            media,
            meta,
            content: torrent_content,
            folder_name,
            file_list,
            download_dir: pypath::normalize(&download_uri),
            download_episodes,
            site_downloader,
        })
    }

    /// `download_torrent`：下载种子文件（磁力链返回自身），失败时发送通知并交回原因。
    async fn download_torrent(
        &self,
        torrent: &TorrentInfo,
        args: &SubmitArgs,
        download_error: &mut String,
    ) -> Option<TorrentContent> {
        let enclosure = torrent.enclosure().unwrap_or_default();
        if enclosure.is_empty() {
            return None;
        }
        let source = TorrentSource {
            resource: mp_torrent::identity::ResourceRef {
                site: torrent.site(),
                site_name: torrent.site_name(),
                page_url: torrent.page_url(),
                enclosure: Some(enclosure.clone()),
                ..mp_torrent::identity::ResourceRef::default()
            },
            title: py_repr(torrent.title().as_deref()),
            site_cookie: torrent.site_cookie(),
            site_ua: torrent.site_ua(),
            site_proxy: torrent.site_proxy(),
        };
        let outcome = self.fetcher.download_torrent(&source, true).await;
        if let Some(content) = outcome.content {
            return Some(content);
        }
        let reason = outcome.failure?;
        download_error.clone_from(&reason);
        if reason == "种子已加入下载失败黑名单（24小时）" {
            return None;
        }
        self.messenger
            .post_message(NotificationMessage {
                channel: args.channel.clone(),
                source: args.channel.as_ref().and(args.source.clone()),
                mtype: Some(MTYPE_MANUAL.to_owned()),
                title: Some(format!(
                    "{} 种子下载失败！",
                    py_repr(torrent.title().as_deref())
                )),
                text: Some(format!(
                    "错误信息：{reason}\n站点：{}",
                    py_repr(torrent.site_name().as_deref())
                )),
                userid: args.userid.clone(),
                ..NotificationMessage::default()
            })
            .await;
        None
    }

    /// `_apply_resource_submit_event`：提交下载器前的链式取消检查。
    async fn apply_submit_event(
        &self,
        prepared: &Prepared,
        context: &DownloadContext,
        task_hashes: &BTreeSet<String>,
        args: &SubmitArgs,
    ) -> Option<String> {
        let episodes: Vec<i64> = match &args.episodes {
            Some(items) if !items.is_empty() => items.iter().copied().collect(),
            _ => prepared.meta.episode_list(),
        };
        let event = ResourceSubmitEvent {
            hashes: task_hashes.iter().cloned().collect(),
            episodes,
            channel: args.channel.clone(),
            origin: args.source.clone(),
            downloader: args
                .downloader
                .clone()
                .or_else(|| prepared.site_downloader.clone()),
            save_path: prepared.download_dir.clone(),
            folder_name: prepared.folder_name.clone(),
            file_list: prepared.file_list.clone(),
            user_specified: args.user_specified,
            userid: args.userid.clone(),
            username: args.username.clone(),
            media_category: media_text(&prepared.media, "category"),
            label: args.label.clone(),
        };
        let reason = self.hooks.resource_submit(context, &event).await?;
        tracing::debug!("Resource submit canceled by event: {reason}");
        Some(if reason.is_empty() {
            "下载提交被事件取消".to_owned()
        } else {
            reason
        })
    }

    /// `_submit_prepared_download`：在可取消边界后调用下载器，并分派成功或拒绝结算。
    #[allow(clippy::too_many_lines, reason = "按 Python 的锁内步骤逐项对应")]
    async fn submit_prepared(
        &self,
        prepared: &Prepared,
        context: &mut DownloadContext,
        args: &SubmitArgs,
        governance: Option<&dyn SubscriptionGovernance>,
        task_hashes: &BTreeSet<String>,
    ) -> Result<SubmitOutcome, SubmissionError> {
        if governance.is_some_and(SubscriptionGovernance::cancelled) {
            return Ok(SubmitOutcome::failed("订阅下载在提交前已取消"));
        }
        context.subscription_download = None;
        if let Some(governance) = governance {
            governance.prepare_submission(context);
        }
        if let Some(label) = subscription_download_label(context.subscription_download.as_ref()) {
            info!(
                "开始下载【{label}】{} ...",
                py_repr(prepared.torrent.title().as_deref())
            );
        }
        let keys: Vec<String> = task_hashes.iter().cloned().collect();
        let selection = self.selection_for(context, args.episodes.as_ref());
        let context_snapshot = context.clone();
        let locked = DOWNLOADER_TASK_LOCKS.hold(&keys, async {
            let (previous, result, missing) = match self.confirmed_selection(task_hashes).await {
                Err(error) => {
                    warn!("读取下载历史中的已确认选集失败：{error}");
                    (
                        None,
                        DownloadResult::failed(format!(
                            "读取下载历史失败，未提交下载器，稍后重试：{error}"
                        )),
                        false,
                    )
                }
                Ok(previous) => {
                    if governance.is_some_and(SubscriptionGovernance::cancelled) {
                        return Ok(None);
                    }
                    if let Some(governance) = governance {
                        if !governance.authorize().await {
                            return Ok(None);
                        }
                        governance.mark_started();
                    }
                    let request = SubmitRequest {
                        content: match &prepared.content {
                            TorrentContent::Bytes(bytes) => DownloadContent::Bytes(bytes.clone()),
                            TorrentContent::Magnet(text) => DownloadContent::Text(text.clone()),
                        },
                        download_dir: prepared.download_dir.clone(),
                        cookie: prepared.torrent.site_cookie(),
                        category: media_text(&prepared.media, "category"),
                        label: args.label.clone(),
                        downloader: args
                            .downloader
                            .clone()
                            .or_else(|| prepared.site_downloader.clone()),
                        selection: SelectionContext {
                            episodes: args.episodes.clone(),
                            custom_words: args.custom_words.clone(),
                            episode_selection: selection.clone(),
                            confirmed_selection: previous.clone(),
                            user_specified: args.user_specified,
                        },
                        torrent_cache: self.settings.torrent_cache.clone(),
                    };
                    match self.runtime.download(&request).await {
                        Some(result) => (previous, result, false),
                        None => (
                            previous,
                            DownloadResult::failed(missing_downloader_error(
                                args.downloader.as_deref(),
                                prepared,
                                args.user_specified,
                            )),
                            true,
                        ),
                    }
                }
            };
            if let Some(hash) = result.hash.clone().filter(|h| !h.is_empty()) {
                let files = self
                    .accepted_task_files(&hash, result.downloader.as_deref())
                    .await;
                let download_dir = self
                    .actual_download_dir(
                        result.downloader.as_deref(),
                        &hash,
                        &prepared.download_dir,
                    )
                    .await;
                let settle = SettleArgs {
                    torrent: &prepared.torrent,
                    media: &prepared.media,
                    meta: &prepared.meta,
                    content: &prepared.content,
                    folder_name: &prepared.folder_name,
                    file_list: &prepared.file_list,
                    download_dir: &download_dir,
                    download_episodes: prepared.download_episodes.clone(),
                    episodes: args.episodes.clone(),
                    channel: args.channel.clone(),
                    source: args.source.clone(),
                    userid: args.userid.clone(),
                    username: args.username.clone(),
                    custom_words: args.custom_words.clone(),
                    downloader_scope: download_scope(
                        args.downloader.as_deref(),
                        Some(&prepared.torrent.record()),
                    ),
                };
                let accepted = Accepted {
                    downloader: result.downloader.as_deref(),
                    layout: result.layout.as_deref(),
                    message: &result.message,
                };
                self.settle_accepted(
                    &settle,
                    &context_snapshot,
                    &accepted,
                    &hash,
                    previous.as_ref(),
                    files.as_deref(),
                    selection.as_ref(),
                )
                .await?;
            }
            Ok::<_, SubmissionError>(Some((result, missing)))
        });
        let Some((result, missing)) = Box::pin(locked).await? else {
            return Ok(SubmitOutcome::failed("订阅下载在提交前已取消"));
        };
        let hash = result.hash.clone().filter(|h| !h.is_empty());
        let message = Some(result.message.clone());
        if hash.is_none() {
            if is_unconfirmed_download_message(message.as_deref()) {
                self.record_unconfirmed(prepared, context, args, &result, selection.as_ref())
                    .await;
            } else {
                self.record_rejected(
                    prepared,
                    context,
                    args,
                    &result,
                    !missing,
                    selection.as_ref(),
                )
                .await;
            }
        }
        Ok(SubmitOutcome {
            hash,
            error: message,
        })
    }

    /// `_existing_task_confirmed_selection`：读取 MP 此前在同一种子上确认选中过的文件。
    pub(crate) async fn confirmed_selection(
        &self,
        task_hashes: &BTreeSet<String>,
    ) -> Result<Option<ConfirmedSelection>, String> {
        let candidates: Vec<String> = task_hashes
            .iter()
            .flat_map(|h| [h.to_lowercase(), h.to_uppercase()])
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if candidates.is_empty() {
            return Ok(None);
        }
        let mut conn = self.pool.acquire().await.map_err(|e| e.to_string())?;
        let rows = mp_history::download_history::get_by_hashes(&mut conn, &candidates, None)
            .await
            .map_err(|e| e.to_string())?;
        let latest = rows.into_iter().max_by(|a, b| {
            let left = (a.date.clone().unwrap_or_default(), a.id);
            let right = (b.date.clone().unwrap_or_default(), b.id);
            left.cmp(&right)
        });
        Ok(latest.map(|row| ConfirmedSelection::from_note(&row.note.unwrap_or(Value::Null))))
    }

    /// `_accepted_task_files`：受理后读取下载器中该任务的文件索引与相对路径。
    pub(crate) async fn accepted_task_files(
        &self,
        hash: &str,
        downloader: Option<&str>,
    ) -> Option<Vec<(FileIndex, String)>> {
        let files = self
            .runtime
            .qbittorrent()
            .torrent_files(hash, downloader)
            .await
            .unwrap_or_default();
        let mut entries = Vec::new();
        for item in files {
            let index = match &item.id {
                Some(Value::Number(n)) => n.as_u64(),
                Some(Value::String(s)) if mp_recognize::identity::is_ascii_digits(s) => {
                    s.parse().ok()
                }
                _ => None,
            };
            let Some(index) = index else {
                warn!("下载任务 {hash} 的文件索引无法识别，本次不记录已确认选集");
                return None;
            };
            entries.push((index, item.name.clone()));
        }
        if entries.is_empty() {
            warn!("未读取到下载任务 {hash} 的文件列表，本次不记录已确认选集");
            return None;
        }
        Some(entries)
    }

    /// `_resolve_actual_download_dir`：下载器中该任务的真实保存目录。
    pub(crate) async fn actual_download_dir(
        &self,
        downloader: Option<&str>,
        hash: &str,
        fallback: &str,
    ) -> String {
        if hash.is_empty() || !is_absolute(fallback) {
            return fallback.to_owned();
        }
        let torrents = self
            .runtime
            .list_torrents(None, Some(&[hash.to_owned()]), downloader, false)
            .await
            .unwrap_or_default();
        let Some(first) = torrents.first() else {
            return fallback.to_owned();
        };
        let torrent = torrents
            .iter()
            .find(|item| item.hash.as_deref() == Some(hash))
            .unwrap_or(first);
        let Some(save_path) = torrent.save_path.as_deref().filter(|p| !p.is_empty()) else {
            return fallback.to_owned();
        };
        let actual = pypath::normalize(save_path);
        if !is_absolute(&actual) {
            return fallback.to_owned();
        }
        if actual != fallback {
            warn!(
                "下载器中已存在该任务，实际保存目录 {actual} 与预期 {fallback} 不一致，按实际目录记录下载历史"
            );
        }
        actual
    }

    /// `_settle_accepted_download` 与 `_settle_download_success`：写下载历史、文件明细与 Outbox 意图。
    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "对应 Python 结算参数"
    )]
    pub(crate) async fn settle_accepted(
        &self,
        args: &SettleArgs<'_>,
        context: &DownloadContext,
        accepted: &Accepted<'_>,
        hash: &str,
        previous: Option<&ConfirmedSelection>,
        accepted_files: Option<&[(FileIndex, String)]>,
        selection: Option<&EpisodeSelection>,
    ) -> Result<(), SubmissionError> {
        let action = DownloadTaskAction::from_downloader_message(Some(accepted.message));
        if action.is_existing_task() {
            info!(
                "{} 下载器中已存在同一任务（{}），沿用该任务",
                py_repr(args.torrent.title().as_deref()),
                action.as_str()
            );
        }
        let downloader = accepted.downloader.map(str::to_owned);
        let download_dir = args.download_dir.to_owned();
        let media = args.media;
        let meta = args.meta;
        let torrent = args.torrent;
        let layout = accepted.layout;
        let folder = args.folder_name;
        let files = args.file_list;
        let no_subfolder = layout == Some("NoSubfolder") || folder.is_empty();
        let download_path = if no_subfolder {
            files.first().map_or_else(
                || download_dir.clone(),
                |file| pypath::join(&download_dir, file),
            )
        } else {
            pypath::join(&download_dir, folder)
        };
        let save_path = if no_subfolder {
            download_dir.clone()
        } else {
            download_path.clone()
        };
        let identity = media.identity();
        let classification = mp_transfer::classification::effective_snapshot(Some(media));
        let rules = SelectionRules {
            media_extensions: &self.settings.video_extensions,
            custom_words: args.custom_words.as_deref(),
            episode_selection: if args.episodes.as_ref().is_some_and(|e| !e.is_empty()) {
                selection
            } else {
                None
            },
            options: &self.settings.parse_options,
        };
        let current = torrent_rules::confirmed_target_files(
            accepted_files.unwrap_or_default(),
            args.episodes.as_ref(),
            &rules,
            !action.is_existing_task(),
        );
        let confirmed = previous.cloned().unwrap_or_default().record(
            downloader.as_deref().unwrap_or_default(),
            &current,
            !action.is_existing_task(),
        );
        let mut note = Map::new();
        note.insert(
            "source".into(),
            args.source.clone().map_or(Value::Null, Value::from),
        );
        if let Some(subscription) = context
            .subscription_download
            .as_ref()
            .filter(|m| !m.is_empty())
        {
            note.insert(
                "subscription_download".into(),
                Value::Object(subscription.clone()),
            );
        }
        if let Some(origin) = context.origin_media.as_ref().filter(|m| !m.is_empty()) {
            note.insert("origin_media".into(), Value::Object(origin.clone()));
        }
        note.insert(
            torrent_rules::CONFIRMED_SELECTION_NOTE_KEY.into(),
            confirmed.to_note(),
        );
        let history = DownloadHistoryWrite {
            path: download_path.clone(),
            media_type: media.media_type().map_or("", MediaType::as_str).to_owned(),
            title: super::context::media_title(media).unwrap_or_default(),
            year: super::context::media_year(media),
            media_source: identity.as_ref().map(|(s, _)| s.clone()),
            media_id: identity.as_ref().map(|(_, i)| i.clone()),
            seasons: Some(meta.season()),
            episodes: Some(
                args.download_episodes
                    .clone()
                    .filter(|e| !e.is_empty())
                    .unwrap_or_else(|| meta.episode()),
            ),
            image: Some(backdrop_image(media)),
            poster: Some(poster_image(media)),
            downloader: downloader.clone(),
            download_hash: Some(hash.to_owned()),
            torrent_name: torrent.title(),
            torrent_description: torrent.description(),
            torrent_site: torrent.site_name(),
            userid: match &args.userid {
                Value::Null => None,
                value => Some(mp_media::text::py_str(value)),
            },
            username: args.username.clone(),
            channel: args.channel.clone(),
            date: Some(self.now_text()),
            note: Some(Value::Object(note)),
            media_category_id: classification.category_id.clone(),
            media_category: classification.path(),
            classification_rule_id: classification.rule_id.clone(),
            classification_policy_revision: classification
                .policy_revision
                .and_then(|r| i32::try_from(r).ok()),
            classification_source: classification.source.clone(),
            episode_group: media_text(media, "episode_group"),
            custom_words: args.custom_words.clone(),
        };
        let extensions: BTreeSet<String> = self
            .settings
            .media_extensions
            .iter()
            .map(|e| e.to_lowercase())
            .collect();
        let mut files_to_add: Vec<DownloadFileWrite> = files
            .iter()
            .filter(|file| {
                let suffix = pypath::suffix(file);
                !suffix.is_empty() && extensions.contains(&suffix.to_lowercase())
            })
            .map(|file| DownloadFileWrite {
                downloader: downloader.clone(),
                download_hash: Some(hash.to_owned()),
                fullpath: Some(pypath::join(&save_path, file)),
                savepath: Some(save_path.clone()),
                filepath: Some(file.clone()),
                torrentname: meta.org_string.clone(),
                state: 1,
            })
            .collect();
        let media_file_count = files_to_add.len();
        let now = self.clock.now();
        if action.is_existing_task() {
            let retained = self.unrecorded_files(&files_to_add, hash).await;
            let selected_empty = context.selected_episodes.as_ref().is_none_or(Vec::is_empty);
            if action == DownloadTaskAction::Reused
                && selected_empty
                && !files_to_add.is_empty()
                && retained.is_empty()
            {
                let scope = args.downloader_scope.clone();
                let (rmedia, rmeta, rtorrent) = record_parts(context);
                let episodes: Option<Vec<i64>> =
                    args.episodes.as_ref().map(|e| e.iter().copied().collect());
                if let Some(record) = build_duplicate_backoff(
                    FailureContext {
                        media: rmedia.as_ref(),
                        meta: rmeta.as_ref(),
                        torrent: rtorrent.as_ref(),
                    },
                    downloader.as_deref(),
                    args.source.as_deref(),
                    episodes.as_deref(),
                    &scope,
                    now,
                    &self.tz,
                ) {
                    self.write_failure(&record.write).await;
                }
            }
            files_to_add = retained;
        }
        if let Some(episodes) = args.episodes.as_ref().filter(|e| !e.is_empty()) {
            let indexed: Vec<(FileIndex, String)> = files_to_add
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    (
                        index as FileIndex,
                        item.filepath.clone().unwrap_or_default(),
                    )
                })
                .collect();
            let selection_rules = SelectionRules {
                media_extensions: &self.settings.media_extensions,
                custom_words: args.custom_words.as_deref(),
                episode_selection: selection,
                options: &self.settings.parse_options,
            };
            let picked = torrent_rules::select_torrent_files(
                &indexed,
                episodes,
                &selection_rules,
                media_file_count == 1,
            );
            files_to_add = picked
                .wanted
                .iter()
                .filter_map(|index| usize::try_from(*index).ok())
                .filter_map(|index| files_to_add.get(index).cloned())
                .collect();
        }
        let episodes_payload: Vec<i64> = match args.episodes.as_ref().filter(|e| !e.is_empty()) {
            Some(items) => items.iter().copied().collect(),
            None => meta.episode_list(),
        };
        let event = DownloadAddedEvent {
            hash: Some(hash.to_owned()),
            context: Value::Object(context.to_dict(now, &self.tz)),
            username: args.username.clone(),
            downloader: downloader.clone(),
            episodes: episodes_payload,
            source: args.source.clone(),
            task_action: action.as_str().to_owned(),
        };
        let notify = matches!(
            action,
            DownloadTaskAction::Created
                | DownloadTaskAction::Appended
                | DownloadTaskAction::Resumed
        );
        let notification = if notify {
            let message = NotificationMessage {
                channel: args.channel.clone(),
                source: args.channel.as_ref().and(args.source.clone()),
                mtype: Some(MTYPE_DOWNLOAD.to_owned()),
                ctype: Some(CTYPE_DOWNLOAD_ADDED.to_owned()),
                image: Some(message_image(media)),
                poster: non_empty(poster_image(media)),
                link: self.settings.downloading_url.clone(),
                userid: args.userid.clone(),
                username: args.username.clone(),
                ..NotificationMessage::default()
            };
            let mut extra = Map::new();
            extra.insert(
                "download_episodes".into(),
                Value::from(args.download_episodes.as_deref()),
            );
            extra.insert("username".into(), Value::from(args.username.as_deref()));
            extra.insert("current_time".into(), Value::from(self.now_text()));
            let rendering = NotificationContext {
                meta: Some(meta.clone()),
                media: Some(media.clone()),
                torrent: Some(torrent.to_dict(now, &self.tz)),
                extra,
            };
            let snapshot = self.messenger.snapshot(message, rendering).await;
            let mut payload = Map::new();
            payload.insert("message".into(), Value::Object(snapshot));
            Some(payload)
        } else {
            None
        };
        let mut processing = Map::new();
        processing.insert(
            "context".into(),
            Value::Object(context.to_dict(now, &self.tz)),
        );
        processing.insert("download_dir".into(), Value::from(download_dir.as_str()));
        let mut content_snapshot = Map::new();
        match args.content {
            TorrentContent::Bytes(bytes) => {
                use base64::Engine as _;
                content_snapshot.insert("kind".into(), Value::from("bytes"));
                content_snapshot.insert(
                    "value".into(),
                    Value::from(base64::engine::general_purpose::STANDARD.encode(bytes)),
                );
            }
            TorrentContent::Magnet(text) => {
                content_snapshot.insert("kind".into(), Value::from("text"));
                content_snapshot.insert("value".into(), Value::from(text.as_str()));
            }
        }
        processing.insert("torrent_content".into(), Value::Object(content_snapshot));
        processing.insert("download_hash".into(), Value::from(hash));
        processing.insert(
            "downloader".into(),
            downloader.clone().map_or(Value::Null, Value::from),
        );
        let settlement = DownloadAddedSettlement {
            history,
            files: files_to_add,
            event,
            notification,
            processing,
        };
        let publish = Arc::clone(&self.publish);
        let report = commit_download_added(
            &self.pool,
            &self.outbox,
            self.clock.as_ref(),
            self.occurrence.as_ref(),
            &settlement,
            move |payload| publish(payload),
        )
        .await?;
        for error in report.errors {
            error!("下载事件投递失败，留待 Outbox 重试：{error}");
        }
        Ok(())
    }

    /// `_filter_unrecorded_download_files`：剔除同一任务哈希下已记录的有效文件明细。
    async fn unrecorded_files(
        &self,
        files: &[DownloadFileWrite],
        hash: &str,
    ) -> Vec<DownloadFileWrite> {
        if files.is_empty() {
            return Vec::new();
        }
        let recorded: BTreeSet<String> = match self.pool.acquire().await {
            Ok(mut conn) => {
                mp_history::download_history::get_files_by_hash(&mut conn, hash, Some(1))
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|row| row.fullpath.filter(|p| !p.is_empty()))
                    .collect()
            }
            Err(_) => BTreeSet::new(),
        };
        if recorded.is_empty() {
            return files.to_vec();
        }
        let retained: Vec<DownloadFileWrite> = files
            .iter()
            .filter(|item| !item.fullpath.as_ref().is_some_and(|p| recorded.contains(p)))
            .cloned()
            .collect();
        let skipped = files.len() - retained.len();
        if skipped > 0 {
            info!("下载任务 {hash} 的 {skipped} 条文件明细已记录，不再重复写入");
        }
        retained
    }

    pub(crate) async fn write_failure(
        &self,
        write: &mp_history::download_failure::DownloadFailureWrite,
    ) {
        let result = match self.pool.acquire().await {
            Ok(mut conn) => mp_history::download_failure::record_failure(&mut conn, write)
                .await
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(error) = result {
            error!("记录下载失败冷却失败：{error}");
        }
    }

    /// `_record_download_failure`：记录资源级冷却事实。
    async fn record_download_failure(&self, context: &DownloadContext, args: FailureArgs<'_>) {
        let (media, meta, torrent) = record_parts(context);
        let episodes: Option<Vec<i64>> = args.episodes.map(|e| e.iter().copied().collect());
        let selection = self
            .selection_for(context, args.episodes)
            .map(|s| to_selection(&s));
        let input = FailureRecordInput {
            context: FailureContext {
                media: media.as_ref(),
                meta: meta.as_ref(),
                torrent: torrent.as_ref(),
            },
            error_msg: Some(args.error_msg),
            downloader: args.downloader,
            source: args.source,
            episodes: episodes.as_deref(),
            ttl_seconds: None,
            resource_backoff: false,
            downloader_scope: args.downloader_scope,
            selection: selection.as_ref(),
        };
        if let Some(record) = build_failure_record(&input, self.clock.now(), &self.tz) {
            self.write_failure(&record.write).await;
        }
    }

    /// `_existing_task_rejection_noted`：同一原因在有效期内已记录时不重复通知。
    async fn rejection_noted(
        &self,
        context: &DownloadContext,
        rejection: ExistingTaskRejection,
        scope: &str,
        episodes: Option<&BTreeSet<i64>>,
    ) -> bool {
        let (media, meta, torrent) = record_parts(context);
        let items: Option<Vec<i64>> = episodes.map(|e| e.iter().copied().collect());
        let selection = self
            .selection_for(context, episodes)
            .map(|s| to_selection(&s));
        let Some(fingerprint) = build_existing_task_fingerprint(
            FailureContext {
                media: media.as_ref(),
                meta: meta.as_ref(),
                torrent: torrent.as_ref(),
            },
            scope,
            items.as_deref(),
            rejection.is_target_specific(),
            selection.as_ref(),
        ) else {
            return false;
        };
        let now = self.now_text();
        let result = match self.pool.acquire().await {
            Ok(mut conn) => mp_history::download_failure::get_active_by_fingerprints(
                &mut conn,
                std::slice::from_ref(&fingerprint),
                &now,
            )
            .await
            .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        match result {
            Ok(records) => records.get(&fingerprint).is_some_and(|record| {
                ExistingTaskRejection::from_message(record.error_message.as_deref())
                    == Some(rejection)
            }),
            Err(error) => {
                error!("查询已有任务拒绝记录失败：{error}");
                false
            }
        }
    }

    /// `_record_rejected_download`：记录下载器明确拒绝并通知原调用渠道。
    async fn record_rejected(
        &self,
        prepared: &Prepared,
        context: &DownloadContext,
        args: &SubmitArgs,
        result: &DownloadResult,
        record_failure: bool,
        _selection: Option<&EpisodeSelection>,
    ) {
        let error_msg = result.message.as_str();
        let rejection = ExistingTaskRejection::from_message(Some(error_msg));
        let scope = download_scope(args.downloader.as_deref(), Some(&prepared.torrent.record()));
        let title_year = media_title_year(&prepared.media);
        if let Some(rejection) = rejection
            && !args.user_specified
            && self
                .rejection_noted(context, rejection, &scope, args.episodes.as_ref())
                .await
        {
            info!(
                "{title_year} 下载器中的同一任务仍不能受理（与上次原因相同，不重复通知）：{}，{error_msg}",
                py_repr(prepared.torrent.title().as_deref())
            );
            return;
        }
        // Python 在这里写出下载地址，其中多数带有 passkey；这里改写站点名称。
        error!(
            "{title_year} 添加下载任务失败：{} - {}，{}",
            py_repr(prepared.torrent.site_name().as_deref()),
            py_repr(prepared.torrent.title().as_deref()),
            loggable(error_msg)
        );
        if record_failure {
            let downloader = result
                .downloader
                .clone()
                .filter(|d| !d.is_empty())
                .or_else(|| args.downloader.clone().filter(|d| !d.is_empty()))
                .or_else(|| prepared.site_downloader.clone());
            self.record_download_failure(
                context,
                FailureArgs {
                    error_msg,
                    downloader: downloader.as_deref(),
                    source: args.source.as_deref(),
                    episodes: args.episodes.as_ref(),
                    downloader_scope: Some(&scope),
                },
            )
            .await;
        }
        self.messenger
            .post_message(NotificationMessage {
                channel: args.channel.clone(),
                source: args.channel.as_ref().and(args.source.clone()),
                mtype: Some(MTYPE_MANUAL.to_owned()),
                title: Some(format!(
                    "添加下载任务失败：{title_year} {}",
                    prepared.meta.season_episode()
                )),
                text: Some(format!(
                    "站点：{}\n种子名称：{}\n错误信息：{error_msg}",
                    py_repr(prepared.torrent.site_name().as_deref()),
                    py_repr(prepared.meta.org_string.as_deref())
                )),
                image: Some(message_image(&prepared.media)),
                poster: non_empty(poster_image(&prepared.media)),
                userid: args.userid.clone(),
                ..NotificationMessage::default()
            })
            .await;
    }

    /// `_record_unconfirmed_download`：已受理但未确认的提交记入待确认状态。
    async fn record_unconfirmed(
        &self,
        prepared: &Prepared,
        context: &DownloadContext,
        args: &SubmitArgs,
        result: &DownloadResult,
        selection: Option<&EpisodeSelection>,
    ) {
        let media = record_media(&prepared.media);
        let meta = record_meta(&prepared.meta);
        let torrent = prepared.torrent.record();
        let episodes: Option<Vec<i64>> = args
            .episodes
            .as_ref()
            .filter(|e| !e.is_empty())
            .map(|e| e.iter().copied().collect());
        let selection = selection.map(to_selection);
        let backdrop = backdrop_image(&prepared.media);
        let poster = poster_image(&prepared.media);
        let category = media_text(&prepared.media, "category");
        let episode_group = media_text(&prepared.media, "episode_group");
        let selected = context.selected_episodes.clone().unwrap_or_default();
        let payload = serialize_pending_payload(&PendingPayloadInput {
            media: Some(&media),
            category: category.as_deref(),
            episode_group: episode_group.as_deref(),
            backdrop_path: Some(&backdrop),
            poster_path: Some(&poster),
            meta: Some(&meta),
            torrent: Some(&torrent),
            download_dir: &prepared.download_dir,
            folder_name: Some(&prepared.folder_name),
            file_list: &prepared.file_list,
            media_extensions: &self.settings.media_extensions,
            download_episodes: prepared.download_episodes.as_deref(),
            episodes: episodes.as_deref(),
            selection: selection.as_ref(),
            custom_words: args.custom_words.as_deref(),
            username: args.username.as_deref(),
            userid: args.userid.clone(),
            channel: args.channel.as_deref(),
            subscription_download: context.subscription_download.as_ref(),
            origin_media: context.origin_media.as_ref(),
            downloader: args.downloader.as_deref(),
            user_specified: args.user_specified,
            confirmed_full_coverage: context.confirmed_full_coverage,
            selected_episodes: &selected,
        });
        let hashes: Vec<String> = content_hashes(&prepared.content).into_iter().collect();
        let write = build_pending_write(
            UnconfirmedDownload {
                media: &media,
                meta: &meta,
                torrent: &torrent,
                episodes: episodes.as_deref(),
                task_hashes: &hashes,
                source: args.source.as_deref(),
                downloader: args.downloader.as_deref(),
                actual_downloader: result.downloader.as_deref(),
                site_downloader: prepared.site_downloader.as_deref(),
                payload,
            },
            self.clock.now(),
            &self.tz,
        );
        if let Some(write) = write {
            let stored = match self.pool.acquire().await {
                Ok(mut conn) => mp_history::download_pending::upsert(&mut conn, &write)
                    .await
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            if let Err(error) = stored {
                error!("保存待确认下载状态失败：{error}");
            }
        }
        let title_year = media_title_year(&prepared.media);
        let error_msg = result.message.as_str();
        warn!(
            "{title_year} 下载请求已被下载器受理，但暂未确认任务信息：{}（{}），已保留待确认状态并暂停同目标自动换源，后续将按种子标识重新核对",
            py_repr(prepared.torrent.title().as_deref()),
            loggable(error_msg)
        );
        self.messenger
            .post_message(NotificationMessage {
                channel: args.channel.clone(),
                source: args.channel.as_ref().and(args.source.clone()),
                mtype: Some(MTYPE_MANUAL.to_owned()),
                title: Some(format!(
                    "下载任务待确认：{title_year} {}",
                    prepared.meta.season_episode()
                )),
                text: Some(format!(
                    "站点：{}\n种子名称：{}\n状态说明：{error_msg}\n已保留待确认状态并暂停自动提交其他版本，系统将在后续自动核对下载器中的任务状态。",
                    py_repr(prepared.torrent.site_name().as_deref()),
                    py_repr(prepared.meta.org_string.as_deref())
                )),
                image: Some(message_image(&prepared.media)),
                poster: non_empty(poster_image(&prepared.media)),
                userid: args.userid.clone(),
                ..NotificationMessage::default()
            })
            .await;
    }
}

/// `_record_download_failure` 的参数。
struct FailureArgs<'a> {
    error_msg: &'a str,
    downloader: Option<&'a str>,
    source: Option<&'a str>,
    episodes: Option<&'a BTreeSet<i64>>,
    downloader_scope: Option<&'a str>,
}

pub(crate) fn record_parts(
    context: &DownloadContext,
) -> (
    Option<RecordMedia>,
    Option<RecordMeta>,
    Option<RecordTorrent>,
) {
    (
        context.media.as_ref().map(record_media),
        context.meta.as_ref().map(record_meta),
        context.torrent.as_ref().map(TorrentInfo::record),
    )
}

/// `_missing_downloader_error`：所有下载器模块均未匹配到可用实例时的说明（不带模块健康诊断）。
fn missing_downloader_error(
    downloader: Option<&str>,
    prepared: &Prepared,
    user_specified: bool,
) -> String {
    let site_downloader = prepared
        .site_downloader
        .as_deref()
        .filter(|d| !d.is_empty());
    let downloader = downloader.filter(|d| !d.is_empty());
    if downloader.is_some() || (site_downloader.is_some() && user_specified) {
        let target = downloader.or(site_downloader).unwrap_or_default();
        return format!(
            "未找到可用下载器实例：{target}，请检查下载器是否已启用、改名或删除，以及订阅或下载配置中的下载器设置"
        );
    }
    if let Some(site_downloader) = site_downloader {
        let site_name = prepared
            .torrent
            .site_name()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "当前站点".to_owned());
        return format!(
            "未找到站点 {site_name} 指定的下载器实例：{site_downloader}，请检查下载器是否已启用、改名或删除，以及站点下载器配置"
        );
    }
    "未找到可用的默认下载器实例，请检查下载器配置中是否存在已启用的下载器".to_owned()
}

/// `_resolve_media_download_dir`：显式路径沿用校验与分类规则，默认路径按配置优先级选择下载目录；返回存储与
/// 保存目录，失败为错误文本。
pub fn resolve_media_download_dir(
    helper: &DirectoryHelper,
    media: &MediaInfo,
    save_path: Option<&str>,
) -> Result<(String, String), String> {
    let mut storage = mp_storage::fileitem::LOCAL.to_owned();
    if let Some(save_path) = specified_save_path(save_path) {
        let validated = match helper.validate_download_save_path(&save_path) {
            Ok(validated) => validated,
            Err(error) => {
                warn!("{error}");
                return Err(error);
            }
        };
        let mut target = if windows_drive_slash(&validated) {
            pypath::normalize(&validated)
        } else {
            let (uri_storage, path) = mp_storage::fileitem::from_uri(&validated);
            if !uri_storage.is_empty() {
                storage = uri_storage;
            }
            if path.is_empty() {
                return Err("下载目录路径为空".to_owned());
            }
            path
        };
        if let Some(directory) = helper.get_download_dir_by_save_path(Some(media), &validated) {
            target = helper.build_media_download_path(&target, directory, media)?;
        }
        return Ok((storage, target));
    }
    let Some(directory) = helper.download_dir(Some(media)) else {
        let kind = media.media_type().map_or("", MediaType::as_str);
        error!("未找到下载目录：{kind} {}", media_title_year(media));
        return Err("未找到下载目录".to_owned());
    };
    if let Some(dir_storage) = directory.storage.as_deref().filter(|s| !s.is_empty()) {
        dir_storage.clone_into(&mut storage);
    }
    let Some(root) = directory.download_path.as_deref().filter(|p| !p.is_empty()) else {
        return Err("下载目录路径为空".to_owned());
    };
    let root = if storage == mp_storage::fileitem::LOCAL && windows_drive(root) {
        root.replace('\\', "/")
    } else {
        root.to_owned()
    };
    let target = helper.build_media_download_path(&root, directory, media)?;
    Ok((storage, target))
}

#[cfg(test)]
mod tests {
    use super::loggable;

    #[test]
    fn magnet_links_are_not_logged() {
        let magnet = "magnet:?xt=urn:btih:abc&tr=https://t.example/announce?passkey=secret";
        for (reason, shown) in [
            (
                format!("添加种子任务失败：{magnet}"),
                "添加种子任务失败：magnet:（链接已隐藏）",
            ),
            (
                format!("添加种子任务失败：b'{magnet}'"),
                "添加种子任务失败：b'magnet:（链接已隐藏）",
            ),
            (
                "添加种子任务失败：Show.S01".to_owned(),
                "添加种子任务失败：Show.S01",
            ),
        ] {
            assert_eq!(loggable(&reason), shown);
        }
    }
}
