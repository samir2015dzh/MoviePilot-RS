//! 下载编排（P5 工单 #55）：`QbittorrentModule.download()`（临时标签定位新任务、按哈希兜底定位、选集、
//! 元数据等待）、下载器基类的已有任务受理（追加选文件、恢复、标签刷新）与 `confirm_pending_download`
//! （按哈希核对已受理但未确认的任务并完成选集或受理）。
//!
//! 对应 Python `app/modules/qbittorrent/__init__.py` 的 `download` 至 `_select_download_files`，
//! `app/modules/_base/downloader.py` 的 `_discard_failed_selection`、`_accept_existing_task` 至
//! `_refresh_accepted_task_tags`、`confirm_pending_download`、`_finalize_pending_task`、`_get_torrent_info`。
//! 选集与已有任务决策的纯规则在 [`mp_torrent::domain`]。
//!
//! 本模块不加锁：调用方（下载链）在整个提交与结算期间持有下载器任务锁（Python 在
//! `app/chain/download/submission.py` 与 `pending.py` 里持 `downloader_task_locks`；Rust 见
//! `mp_download::DownloaderRuntime::download`）。
//!
//! 异常：Python 中读取内容布局（`app/preferences`）失败、种子结构异常时读取 `.name` 失败会抛出，由模块调度器
//! 记录后返回 `None`；这里同样返回 `None`，临时标签按 Python `finally` 的时机清理。

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use mp_meta::ParseOptions;
use mp_torrent::TorrentFileCache;
use mp_torrent::bencode::{Decoded, PyVal, decode_lenient};
use mp_torrent::domain::{
    ConfirmedSelection, DOWNLOAD_TASK_ALREADY_EXISTS, DOWNLOAD_TASK_FILES_APPENDED,
    DOWNLOAD_TASK_RESUMED, DownloadTaskAction, EpisodeSelection, ExistingTaskDecision,
    ExistingTaskFile, ExistingTaskRejection, ExistingTaskSnapshot, ExistingTaskState, FileIndex,
    SelectionRules, decide_existing_task, select_torrent_files,
};
use mp_torrent::{download_hashes, is_magnet_link};
use serde_json::Value;

use super::client::{AddTorrent, Qbittorrent, TextOrList, TorrentContent};
use super::error::ApiError;
use super::module::{MODULE_NAME, QbittorrentModule, TRANSFERRED_TAG};
use crate::model::{DownloadResult, PendingDownloadCheckResult, PendingDownloadCheckStatus};
use crate::pyfmt::{py_str, truthy};

/// 已有任务受理时按"暂停"处理的 qBittorrent 原始状态。
const PAUSED_STATES: [&str; 5] = ["paused", "pauseddl", "pausedup", "stoppeddl", "stoppedup"];
/// 任务出错（数据文件缺失等）：已有任务受理时按"错误"处理，不当成可继续下载。
const ERROR_STATES: [&str; 2] = ["error", "missingfiles"];
/// 新任务文件索引最多查询 5 次，确认可选文件后才恢复下载。
const FILES_RETRY_TIMES: i64 = 5;
/// 文件索引查询之间的等待秒数。
const FILES_RETRY_INTERVAL: f64 = 1.0;
/// 暂停磁力取元数据时最多等待 10 秒（每秒查询一次），仍无文件列表则恢复暂停并报错。
const METADATA_RETRY_TIMES: i64 = 10;
/// 取元数据时文件索引查询之间的等待秒数。
const METADATA_RETRY_INTERVAL: f64 = 1.0;
/// 临时标签长度。
const TEMPORARY_TAG_LENGTH: usize = 10;

/// 读取内容布局失败等需要整体放弃本次调用的错误（Python 抛出的异常）。
type Step<T> = Result<T, ApiError>;

/// 待提交的种子内容（Python `Union[Path, str, bytes]`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadContent {
    /// 本地种子路径：存在时读取文件，不存在时查本地种子缓存（`torrents` 区域，键为路径的 POSIX 文本）
    Path(PathBuf),
    /// 文本内容，通常是磁力链接；普通 URL 不会被下载
    Text(String),
    /// 种子文件字节
    Bytes(Vec<u8>),
}

/// 选集与已有任务受理共用的参数（与 Python 关键字参数一一对应）。
#[derive(Debug, Clone, Default)]
pub struct SelectionContext {
    /// 目标集号；非空时新任务暂停添加并选集，已有任务只追加这些集；为空表示整个种子
    pub episodes: Option<BTreeSet<i64>>,
    /// 来源识别词，按行参与文件名识别
    pub custom_words: Option<String>,
    /// 目标季与已确认的季集对应关系
    pub episode_selection: Option<EpisodeSelection>,
    /// 下载链从下载历史读出的 MP 此前在同一种子上确认选中过的文件；`None` 表示没有该哈希的下载历史
    pub confirmed_selection: Option<ConfirmedSelection>,
    /// 用户明确指定了这个种子（重新选中被取消的目标，暂停且目标未下完时恢复任务）
    pub user_specified: bool,
}

impl SelectionContext {
    fn target_episodes(&self) -> Option<&BTreeSet<i64>> {
        self.episodes.as_ref().filter(|e| !e.is_empty())
    }
}

/// `download()` 的参数。
#[derive(Debug, Clone)]
pub struct SubmitRequest {
    /// 种子内容
    pub content: DownloadContent,
    /// MoviePilot 侧的下载目录（按路径映射转换为下载器路径）
    pub download_dir: String,
    /// 传给下载器的站点 Cookie
    pub cookie: Option<String>,
    /// 下载器任务分类（仅在启用自动管理时传给客户端）
    pub category: Option<String>,
    /// 逗号分隔的任务标签；省略时使用系统种子标签 `TORRENT_TAG`
    pub label: Option<String>,
    /// 下载器配置名称；省略时使用默认实例
    pub downloader: Option<String>,
    /// 选集参数
    pub selection: SelectionContext,
    /// 本地种子缓存（[`DownloadContent::Path`] 指向的文件不存在时查询；没有时视为未命中）
    pub torrent_cache: Option<Arc<TorrentFileCache>>,
}

impl SubmitRequest {
    /// 只指定内容与下载目录，其余取默认值。
    #[must_use]
    pub fn new(content: DownloadContent, download_dir: impl Into<String>) -> Self {
        Self {
            content,
            download_dir: download_dir.into(),
            cookie: None,
            category: None,
            label: None,
            downloader: None,
            selection: SelectionContext::default(),
            torrent_cache: None,
        }
    }
}

/// `confirm_pending_download()` 的参数。
#[derive(Debug, Clone, Default)]
pub struct PendingCheckRequest {
    /// 由种子内容解析出的已知 v1/v2 哈希
    pub hashes: Vec<String>,
    /// 受理或请求指向的下载器名称；省略时核对默认实例
    pub downloader: Option<String>,
    /// 选集参数（与首次提交保持一致）
    pub selection: SelectionContext,
}

/// 临时标签的清理状态（Python `download()` 中 `finally` 读取的 `torrent_hash` 与 `temporary_tag_cleaned`）。
#[derive(Debug, Default)]
struct TagState {
    hash: Option<String>,
    cleaned: bool,
}

/// 读取后的种子内容。
#[derive(Debug, Clone)]
enum Loaded {
    Text(String),
    Bytes(Vec<u8>),
}

impl Loaded {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Bytes(bytes) => bytes,
        }
    }

    fn is_empty(&self) -> bool {
        self.bytes().is_empty()
    }

    fn is_magnet(&self) -> bool {
        is_magnet_link(self.bytes())
    }

    /// `str(torrent_content)`（只在磁力链接时使用；字节内容为 Python 的 `b'…'` 表示）。
    fn describe(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Bytes(bytes) => py_bytes_repr(bytes),
        }
    }

    fn hashes(&self) -> BTreeSet<String> {
        match self {
            Self::Text(text) => mp_torrent::parse::download_hashes_text(text),
            Self::Bytes(bytes) => download_hashes(bytes),
        }
    }

    fn to_torrent_content(&self) -> TorrentContent {
        match self {
            Self::Text(text) => TorrentContent::Url(text.clone()),
            Self::Bytes(bytes) => TorrentContent::File(bytes.clone()),
        }
    }
}

/// `Torrent.from_string(...).name` 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
enum TorrentName {
    /// 正常读出（`None` 表示没有名称）
    Name(Option<String>),
    /// 顶层不是字典等结构异常，Python 读取 `.name` 时抛出 `AttributeError`
    Broken,
}

/// `_get_torrent_info` 的结果：解析出的种子（磁力链接与读取失败时为 `None`）与原始内容。
#[derive(Debug, Clone)]
struct TorrentInfo {
    torrent: Option<TorrentName>,
    content: Option<Loaded>,
}

/// Python `bytes.__repr__`（`b'…'`，单引号优先）。
fn py_bytes_repr(bytes: &[u8]) -> String {
    let quote = if bytes.contains(&b'\'') && !bytes.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from("b");
    out.push(quote);
    for &b in bytes {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            _ if char::from(b) == quote => {
                out.push('\\');
                out.push(quote);
            }
            0x20..=0x7e => out.push(char::from(b)),
            _ => {
                let _ = write!(out, "\\x{b:02x}");
            }
        }
    }
    out.push(quote);
    out
}

/// Python 整数列表的 `repr`（如 `[1, 2]`）。
fn int_list_repr<'a>(items: impl IntoIterator<Item = &'a i64>) -> String {
    let parts: Vec<String> = items.into_iter().map(ToString::to_string).collect();
    format!("[{}]", parts.join(", "))
}

/// 种子名的 `str()`：文本原样、整数为十进制，其余结构按空名处理（见 crate 文档的差异说明）。
fn torrent_name_text(value: &PyVal) -> Option<String> {
    match value {
        PyVal::Str(text) | PyVal::Int(text) => Some(text.clone()),
        _ => None,
    }
}

/// `Torrent.from_string(content).name`：`torrentool` 宽松解码，`dict_struct or {'info': {}}`，
/// `_struct.get('info', {}).get('name', None)`。解码失败为 `Err`。
fn parse_torrent_name(content: &[u8]) -> Result<TorrentName, ()> {
    let structure = match decode_lenient(content).map_err(|_| ())? {
        Decoded::One(value) if value.truthy() => value,
        Decoded::One(_) | Decoded::Stack { empty: true } => return Ok(TorrentName::Name(None)),
        Decoded::Stack { empty: false } => return Ok(TorrentName::Broken),
    };
    if !matches!(structure, PyVal::Dict(_)) {
        return Ok(TorrentName::Broken);
    }
    match structure.get("info") {
        None => Ok(TorrentName::Name(None)),
        Some(info @ PyVal::Dict(_)) => Ok(TorrentName::Name(
            info.get("name").and_then(torrent_name_text),
        )),
        Some(_) => Ok(TorrentName::Broken),
    }
}

/// `_get_torrent_info`：读取种子内容并解析元信息，磁力链接保持原样；读取或解析失败时两项均为空。
fn read_torrent_info(content: &DownloadContent, cache: Option<&TorrentFileCache>) -> TorrentInfo {
    let failed = TorrentInfo {
        torrent: None,
        content: None,
    };
    let loaded = match content {
        DownloadContent::Path(path) => {
            let result = if path.exists() {
                std::fs::read(path).map(Some)
            } else {
                cache.map_or(Ok(None), |cache| {
                    cache.get(&path.to_string_lossy().replace('\\', "/"))
                })
            };
            match result {
                Ok(bytes) => bytes.map(Loaded::Bytes),
                Err(err) => {
                    tracing::error!("获取种子名称失败：{err}");
                    return failed;
                }
            }
        }
        DownloadContent::Text(text) => Some(Loaded::Text(text.clone())),
        DownloadContent::Bytes(bytes) => Some(Loaded::Bytes(bytes.clone())),
    };
    let loaded = match loaded {
        Some(loaded) if !loaded.is_empty() => loaded,
        other => {
            return TorrentInfo {
                torrent: None,
                content: other,
            };
        }
    };
    if loaded.is_magnet() {
        return TorrentInfo {
            torrent: None,
            content: Some(loaded),
        };
    }
    if let Ok(name) = parse_torrent_name(loaded.bytes()) {
        TorrentInfo {
            torrent: Some(name),
            content: Some(loaded),
        }
    } else {
        tracing::error!("获取种子名称失败：无法解析种子内容");
        failed
    }
}

/// 任务记录的 `hash`/`infohash_v1`/`infohash_v2`（小写，空值记为空文本）。
fn candidate_hashes(torrent: &Value) -> BTreeSet<String> {
    ["hash", "infohash_v1", "infohash_v2"]
        .iter()
        .map(|key| {
            torrent
                .get(*key)
                .filter(|v| truthy(v))
                .map(py_str)
                .unwrap_or_default()
                .to_lowercase()
        })
        .collect()
}

/// `_match_torrent_by_hashes`：按 v1/v2 哈希匹配首个任务。
fn match_torrent_by_hashes<'a>(
    torrents: &'a [Value],
    expected: &BTreeSet<String>,
) -> Option<&'a Value> {
    torrents
        .iter()
        .find(|t| !candidate_hashes(t).is_disjoint(expected))
}

/// 任务的逗号分隔标签（去空白、去空项）。
fn torrent_tags(torrent: &Value) -> Vec<String> {
    let text = torrent
        .get("tags")
        .filter(|v| truthy(v))
        .map(py_str)
        .unwrap_or_default();
    text.split(',')
        .map(mp_config::py_strip)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

/// 内容布局原值转文本（未连接时为 `None`）。
fn layout_text(layout: Option<Value>) -> Option<String> {
    match layout {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text),
        Some(other) => Some(py_str(&other)),
    }
}

/// 种子内容布局（`Original` 原始、`Subfolder` 建子文件夹、`NoSubfolder` 不建）。
///
/// 任务已经在下载器里了，这时读不到布局也不能当作添加失败：那样会接着提交另一个资源，造成重复下载。读不到按
/// 下载器的默认布局处理。
async fn content_layout(server: &Qbittorrent) -> Option<String> {
    match server.get_content_layout().await {
        Ok(layout) => layout_text(layout),
        Err(error) => {
            tracing::warn!("读取下载器内容布局失败，按默认布局处理：{error}");
            None
        }
    }
}

fn text(value: &str) -> TextOrList {
    TextOrList::Text(value.to_owned())
}

/// 文件列表里各文件的优先级；有文件没给优先级时为 `None`（无法回读确认）。
fn file_priorities(files: &[Value]) -> Option<HashMap<FileIndex, i64>> {
    if !files.iter().all(|item| item.get("priority").is_some()) {
        return None;
    }
    Some(
        files
            .iter()
            .filter_map(|item| {
                let id = item.get("id").and_then(Value::as_u64)?;
                Some((
                    id,
                    item.get("priority").and_then(Value::as_i64).unwrap_or(0),
                ))
            })
            .collect(),
    )
}

fn index_values(ids: &[FileIndex]) -> Value {
    Value::Array(ids.iter().map(|id| Value::from(*id)).collect())
}

fn existing_message(action: Option<DownloadTaskAction>) -> &'static str {
    match action {
        Some(DownloadTaskAction::Appended) => DOWNLOAD_TASK_FILES_APPENDED,
        Some(DownloadTaskAction::Resumed) => DOWNLOAD_TASK_RESUMED,
        _ => DOWNLOAD_TASK_ALREADY_EXISTS,
    }
}

impl QbittorrentModule {
    /// `downloader or self.get_default_config_name()`。
    fn resolved_downloader(&self, downloader: Option<&str>) -> Option<String> {
        match downloader.filter(|d| !d.is_empty()) {
            Some(name) => Some(name.to_owned()),
            None => self.get_default_config_name(),
        }
    }

    fn selection_rules<'a>(
        extensions: &'a [String],
        options: &'a ParseOptions,
        selection: &'a SelectionContext,
    ) -> SelectionRules<'a> {
        SelectionRules {
            media_extensions: extensions,
            custom_words: selection.custom_words.as_deref(),
            episode_selection: selection.episode_selection.as_ref(),
            options,
        }
    }

    /// 读取种子内容并添加下载任务，按需选择剧集文件（`download()`）。
    ///
    /// 同一哈希已存在时不新建任务，而是核验已有任务能否受理本次请求并做最小追加；只有确认受理才返回哈希。
    /// 无论添加或后续处理是否成功，都会尝试清理随机临时标签。
    ///
    /// 返回 `None`：没有适用的下载器实例，或读取内容布局等步骤出错（Python 抛出、由模块调度器吞掉）。
    pub async fn download(&self, request: &SubmitRequest) -> Option<DownloadResult> {
        let empty = match &request.content {
            DownloadContent::Path(_) => false,
            DownloadContent::Text(text) => text.is_empty(),
            DownloadContent::Bytes(bytes) => bytes.is_empty(),
        };
        if empty {
            return Some(DownloadResult::failed("下载内容为空"));
        }
        let info = read_torrent_info(&request.content, request.torrent_cache.as_deref());
        let content = info.content.filter(|c| !c.is_empty());
        let is_magnet = content.as_ref().is_some_and(Loaded::is_magnet);
        let (Some(content), true) = (content, info.torrent.is_some() || is_magnet) else {
            return Some(DownloadResult::failed("添加种子任务失败：无法读取种子文件"));
        };
        let expected_hashes = content.hashes();
        // 失败提示使用种子名称（磁力链接保留原文），不拼接种子文件的二进制内容
        let torrent_desc = match &info.torrent {
            Some(TorrentName::Name(name)) => name.clone().unwrap_or_else(|| "None".to_owned()),
            Some(TorrentName::Broken) => {
                tracing::error!(
                    "模块 {MODULE_NAME} 执行 download 出错：种子结构异常，无法读取种子名称"
                );
                return None;
            }
            None => content.describe(),
        };
        let downloader = request.downloader.as_deref();
        let server = self.get_instance(downloader)?;

        // 生成随机标签
        let tag = (self.deps().random_string)(TEMPORARY_TAG_LENGTH);
        let torrent_tag = (self.deps().torrent_tag)();
        let tags: Vec<String> = match request.label.as_deref().filter(|l| !l.is_empty()) {
            Some(label) => label
                .split(',')
                .map(str::to_owned)
                .chain([tag.clone()])
                .collect(),
            None if !torrent_tag.is_empty() => vec![tag.clone(), torrent_tag],
            None => vec![tag.clone()],
        };
        // 如果要选择文件则先暂停
        let is_paused = request.selection.target_episodes().is_some();
        let mut tag_state = TagState::default();
        let outcome: Step<DownloadResult> = async {
            let mut add = AddTorrent::new(content.to_torrent_content());
            add.is_paused = Value::Bool(is_paused);
            add.download_dir = Some(self.normalize_path(&request.download_dir, downloader));
            add.tag = Some(TextOrList::List(tags));
            add.cookie.clone_from(&request.cookie);
            add.category.clone_from(&request.category);
            add.ignore_category_check = Some(Value::Bool(false));
            let (state, added_ids) = server.add_torrent(add).await;
            if !state {
                return self
                    .finish_rejected_add(
                        &server,
                        &tag,
                        &expected_hashes,
                        &torrent_desc,
                        is_paused,
                        &request.selection,
                        downloader,
                        &mut tag_state,
                    )
                    .await;
            }
            let (result, hash, tag_cleaned) = self
                .finish_added_task(
                    &server,
                    &added_ids,
                    &tag,
                    &expected_hashes,
                    &torrent_desc,
                    is_paused,
                    &request.selection,
                    downloader,
                )
                .await?;
            tag_state.hash = hash;
            tag_state.cleaned = tag_cleaned;
            Ok(result)
        }
        .await;
        // qBittorrent 可能在添加或查询链路中途失败，仍需清理已注册的临时标签。
        if !tag_state.cleaned {
            let ids = tag_state.hash.as_deref().map(text);
            server.delete_torrents_tag(ids.as_ref(), &text(&tag)).await;
        }
        match outcome {
            Ok(result) => Some(result),
            Err(err) => {
                tracing::error!("模块 {MODULE_NAME} 执行 download 出错：{err}");
                None
            }
        }
    }

    /// `download()` 中 `torrents/add` 未受理的分支：查询全部任务，按哈希找到同一种子时清理临时标签并转已有任务
    /// 核验。`tag_state` 记录已定位的任务哈希与临时标签是否已清理（对应 Python `finally` 前的局部变量）。
    #[allow(clippy::too_many_arguments)]
    async fn finish_rejected_add(
        &self,
        server: &Qbittorrent,
        tag: &str,
        expected_hashes: &BTreeSet<String>,
        torrent_desc: &str,
        is_paused: bool,
        selection: &SelectionContext,
        downloader: Option<&str>,
        tag_state: &mut TagState,
    ) -> Step<DownloadResult> {
        let (torrents, error) = server.get_torrents(None, None, None).await;
        if error {
            return Ok(DownloadResult::failed("无法连接qbittorrent下载器"));
        }
        let Some(torrent) = match_torrent_by_hashes(&torrents, expected_hashes) else {
            return Ok(DownloadResult::failed(format!(
                "添加种子任务失败：{torrent_desc}"
            )));
        };
        tag_state.hash = torrent.get("hash").filter(|h| !h.is_null()).map(py_str);
        // 带着本次的随机标签：第一次请求其实已经受理、只是回应丢了，重发才被当成重复。这是刚建的任务，继续收尾。
        if torrent_tags(torrent).iter().any(|t| t == tag)
            && let Some(hash) = tag_state.hash.clone()
        {
            tracing::info!("下载器已受理本次添加，继续处理：{hash}");
            let (result, _, cleaned) = self
                .finish_added_task(
                    server,
                    &[hash],
                    tag,
                    expected_hashes,
                    torrent_desc,
                    is_paused,
                    selection,
                    downloader,
                )
                .await?;
            tag_state.cleaned = cleaned;
            return Ok(result);
        }
        let ids = tag_state.hash.as_deref().map(text);
        tag_state.cleaned = server.delete_torrents_tag(ids.as_ref(), &text(tag)).await;
        let hash = tag_state.hash.clone().unwrap_or_else(|| "None".to_owned());
        let name = torrent
            .get("name")
            .map_or_else(|| "None".to_owned(), py_str);
        tracing::warn!("下载器中已存在该种子任务：{hash} - {name}");
        self.finish_existing_task(server, &hash, selection, downloader)
            .await
    }

    /// `_finish_added_task`：受理添加后的定位、标签清理与选集/启动收尾。
    ///
    /// 优先使用响应返回的任务 ID，其次按临时标签轮询，超时后按已知哈希兜底区分本次新建与静默去重的已有任务；
    /// 仍未查到时返回"已受理但未确认"说明。返回（结果, 本次任务哈希, 临时标签是否已清理）。
    #[allow(clippy::too_many_arguments)]
    async fn finish_added_task(
        &self,
        server: &Qbittorrent,
        added_ids: &[String],
        tag: &str,
        expected_hashes: &BTreeSet<String>,
        torrent_desc: &str,
        is_paused: bool,
        selection: &SelectionContext,
        downloader: Option<&str>,
    ) -> Step<(DownloadResult, Option<String>, bool)> {
        let mut torrent_hash = added_ids.first().filter(|h| !h.is_empty()).cloned();
        if torrent_hash.is_none() {
            torrent_hash = server
                .get_torrent_id_by_tag(&text(tag), None)
                .await
                .filter(|h| !h.is_empty());
        }
        if torrent_hash.is_none() && !expected_hashes.is_empty() {
            let (created, existing) = self
                .locate_added_task_by_hashes(server, tag, expected_hashes)
                .await;
            if let Some(existing) = existing {
                tracing::warn!("下载器中已存在该种子任务：{existing} - {torrent_desc}");
                let result = self
                    .finish_existing_task(server, &existing, selection, downloader)
                    .await?;
                return Ok((result, None, false));
            }
            torrent_hash = created;
        }
        let Some(torrent_hash) = torrent_hash else {
            return Ok((
                DownloadResult::failed(format!(
                    "下载任务添加成功，但获取Qbittorrent任务信息失败：{torrent_desc}"
                )),
                None,
                false,
            ));
        };
        let cleaned = server
            .delete_torrents_tag(Some(&text(&torrent_hash)), &text(tag))
            .await;
        let layout = content_layout(server).await;
        if is_paused {
            let episodes = selection.episodes.clone().unwrap_or_default();
            let result = self
                .finish_selected_download(
                    server,
                    &torrent_hash,
                    &episodes,
                    selection,
                    downloader,
                    layout,
                )
                .await;
            return Ok((result, Some(torrent_hash), cleaned));
        }
        if truthy(server.is_force_resume()) {
            server.torrents_set_force_start(&text(&torrent_hash)).await;
        }
        Ok((
            DownloadResult {
                downloader: self.resolved_downloader(downloader),
                hash: Some(torrent_hash.clone()),
                layout,
                message: "添加下载成功".to_owned(),
            },
            Some(torrent_hash),
            cleaned,
        ))
    }

    /// `_locate_added_task_by_hashes`：临时标签轮询超时后按已知哈希兜底核对，区分本次新建任务与静默去重的
    /// 已有任务（qBittorrent 部分版本对已存在种子仍返回 `Ok.` 且不写入本次随机标签）。
    /// 返回（本次新建任务哈希, 已有任务哈希），至多一项非空。
    async fn locate_added_task_by_hashes(
        &self,
        server: &Qbittorrent,
        tag: &str,
        expected_hashes: &BTreeSet<String>,
    ) -> (Option<String>, Option<String>) {
        let ids = TextOrList::List(expected_hashes.iter().cloned().collect());
        let (torrents, error) = server.get_torrents(Some(&ids), None, None).await;
        if error || torrents.is_empty() {
            return (None, None);
        }
        let Some(matched) = match_torrent_by_hashes(&torrents, expected_hashes) else {
            return (None, None);
        };
        let Some(hash) = matched.get("hash").filter(|h| truthy(h)).map(py_str) else {
            return (None, None);
        };
        if torrent_tags(matched).iter().any(|t| t == tag) {
            (Some(hash), None)
        } else {
            (None, Some(hash))
        }
    }

    /// `_lookup_pending_task_hash`：按已知哈希严格查询任务；返回（命中的哈希, 查询是否失败）。
    async fn lookup_pending_task_hash(
        &self,
        server: &Qbittorrent,
        expected_hashes: &BTreeSet<String>,
    ) -> (Option<String>, bool) {
        let ids = TextOrList::List(expected_hashes.iter().cloned().collect());
        let (torrents, error) = server.get_torrents(Some(&ids), None, None).await;
        if error {
            return (None, true);
        }
        let hash = match_torrent_by_hashes(&torrents, expected_hashes)
            .and_then(|t| t.get("hash"))
            .filter(|h| truthy(h))
            .map(py_str);
        (hash, false)
    }

    /// `_finish_existing_task`：核验已有任务能否受理本次请求，受理后返回任务信息。
    ///
    /// 拒绝时不改动任务（包括标签），并且不返回哈希，下载链会按失败处理并保留缺集。
    async fn finish_existing_task(
        &self,
        server: &Qbittorrent,
        torrent_hash: &str,
        selection: &SelectionContext,
        downloader: Option<&str>,
    ) -> Step<DownloadResult> {
        let (accepted, message) = self
            .accept_existing_task(server, torrent_hash, selection, downloader)
            .await;
        if !accepted {
            return Ok(DownloadResult::failed(message));
        }
        let layout = content_layout(server).await;
        Ok(DownloadResult {
            downloader: self.resolved_downloader(downloader),
            hash: Some(torrent_hash.to_owned()),
            layout,
            message,
        })
    }

    /// `_existing_task_files` 转为领域模型；索引不是非负整数的文件不参与决策（qBittorrent 的索引都是）。
    async fn existing_files(
        &self,
        server: &Qbittorrent,
        torrent_hash: &str,
    ) -> Vec<ExistingTaskFile> {
        self.existing_task_files(server, torrent_hash)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|item| {
                Some(ExistingTaskFile {
                    file_id: item.file_id.as_u64()?,
                    name: item.name,
                    wanted: item.wanted,
                    completed: item.completed,
                })
            })
            .collect()
    }

    /// `_existing_task_state`：`paused*`/`stopped*` 为暂停，`error`/`missingFiles` 为错误，其余已知状态为运行。
    async fn existing_task_state(
        &self,
        server: &Qbittorrent,
        torrent_hash: &str,
    ) -> ExistingTaskState {
        let (torrents, error) = server
            .get_torrents(Some(&text(torrent_hash)), None, None)
            .await;
        let Some(first) = torrents.first().filter(|_| !error) else {
            return ExistingTaskState::Unknown;
        };
        let state = first
            .get("state")
            .filter(|v| truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let state = mp_config::py_strip(&state).to_lowercase();
        if PAUSED_STATES.contains(&state.as_str()) {
            ExistingTaskState::Paused
        } else if ERROR_STATES.contains(&state.as_str()) {
            ExistingTaskState::Error
        } else if state.is_empty() || state == "unknown" {
            ExistingTaskState::Unknown
        } else {
            // 下载、排队、校验、做种、移动中等状态都会让追加的文件自然开始下载。
            ExistingTaskState::Running
        }
    }

    /// `_task_tags`：读取任务标签；查询失败为 `None`。
    async fn task_tags(&self, server: &Qbittorrent, torrent_hash: &str) -> Option<Vec<String>> {
        let (torrents, error) = server
            .get_torrents(Some(&text(torrent_hash)), None, None)
            .await;
        if error {
            return None;
        }
        torrents.first().map(torrent_tags)
    }

    /// `_resume_existing_task`：开启强制继续时强制开始，否则普通开始（以请求完成为准）。
    async fn resume_task(&self, server: &Qbittorrent, torrent_hash: &str) -> bool {
        if truthy(server.is_force_resume()) {
            server.torrents_set_force_start(&text(torrent_hash)).await
        } else {
            server.start_torrents(&text(torrent_hash)).await
        }
    }

    /// `_accept_existing_task`：同一哈希已在下载器中时，核验已有任务能否受理本次请求，能受理就做最小改动，
    /// 只有确认受理才算成功。
    ///
    /// 原则是不推翻用户、插件或外部对已有任务的决定（规则见 [`decide_existing_task`]）：绝不暂停、绝不取消选择、
    /// 绝不删除、不改保存目录；只把目标中尚未选中、也不是被别人取消的文件改为下载，回读确认全部目标文件已选中；
    /// 受理后才移除"已整理"标签、补写系统种子标签，两者都回读确认。返回（是否受理, 说明）。
    async fn accept_existing_task(
        &self,
        server: &Qbittorrent,
        torrent_hash: &str,
        selection: &SelectionContext,
        downloader: Option<&str>,
    ) -> (bool, String) {
        let snapshot = ExistingTaskSnapshot {
            files: self.existing_files(server, torrent_hash).await,
            state: self.existing_task_state(server, torrent_hash).await,
        };
        let options = self.meta_options();
        let extensions = options.media_extensions();
        let confirmed = selection
            .confirmed_selection
            .as_ref()
            .map(|c| c.files_for(&self.resolved_downloader(downloader).unwrap_or_default()));
        let decision = decide_existing_task(
            &snapshot,
            selection.episodes.as_ref(),
            confirmed.as_ref(),
            &Self::selection_rules(&extensions, &options, selection),
            selection.user_specified,
        );
        if let Some(rejection) = decision.rejection {
            return (false, rejection.describe(torrent_hash, &decision.detail));
        }
        let mut failure = self
            .apply_existing_task_decision(server, torrent_hash, &decision)
            .await;
        if failure.is_none() {
            failure = self.refresh_accepted_task_tags(server, torrent_hash).await;
        }
        if let Some(failure) = failure {
            return (
                false,
                ExistingTaskRejection::NotConfirmed.describe(torrent_hash, &failure),
            );
        }
        (true, existing_message(decision.action).to_owned())
    }

    /// `_apply_existing_task_decision`：按受理决策追加选择文件，需要时恢复任务，每一步都确认；失败不回滚。
    async fn apply_existing_task_decision(
        &self,
        server: &Qbittorrent,
        torrent_hash: &str,
        decision: &ExistingTaskDecision,
    ) -> Option<String> {
        if !self
            .confirm_required_files_selected(
                server,
                torrent_hash,
                &decision.enable,
                &decision.required,
            )
            .await
        {
            return Some(if decision.enable.is_empty() {
                "目标文件未确认处于选中状态（可能刚在下载器中被取消选择），未记录成功".to_owned()
            } else {
                "追加选择目标文件未确认，请在下载器核实，未记录成功".to_owned()
            });
        }
        if decision.resume && !self.resume_task(server, torrent_hash).await {
            return Some("按手动指定恢复已暂停的任务未确认，请在下载器核实，未记录成功".to_owned());
        }
        None
    }

    /// `_confirm_required_files_selected`：按需追加选择文件，然后重新读取文件列表，确认全部目标文件都已选中。
    async fn confirm_required_files_selected(
        &self,
        server: &Qbittorrent,
        torrent_hash: &str,
        file_ids: &[FileIndex],
        required: &[FileIndex],
    ) -> bool {
        if !file_ids.is_empty()
            && !server
                .set_files(
                    &Value::String(torrent_hash.to_owned()),
                    &index_values(file_ids),
                    &Value::from(1),
                )
                .await
        {
            return false;
        }
        let selected: BTreeSet<FileIndex> = self
            .existing_files(server, torrent_hash)
            .await
            .into_iter()
            .filter(|f| f.wanted)
            .map(|f| f.file_id)
            .collect();
        file_ids
            .iter()
            .chain(required)
            .all(|id| selected.contains(id))
    }

    /// `_refresh_accepted_task_tags`：受理已有任务后移除"已整理"，并补上系统种子标签，两者都回读确认。
    async fn refresh_accepted_task_tags(
        &self,
        server: &Qbittorrent,
        torrent_hash: &str,
    ) -> Option<String> {
        let Some(mut current) = self.task_tags(server, torrent_hash).await else {
            return Some("已受理本次目标，但读取任务标签失败，无法确认\"已整理\"与系统种子标签，追加的文件下载完成后可能不会自动整理，请在下载器核实".to_owned());
        };
        if current.iter().any(|t| t == TRANSFERRED_TAG) {
            if !server
                .remove_torrents_tag(
                    &text(torrent_hash),
                    &TextOrList::List(vec![TRANSFERRED_TAG.to_owned()]),
                )
                .await
            {
                return Some("已受理本次目标，但移除\"已整理\"标签失败，追加的文件下载完成后可能不会自动整理，请在下载器核实".to_owned());
            }
            match self.task_tags(server, torrent_hash).await {
                Some(tags) if !tags.iter().any(|t| t == TRANSFERRED_TAG) => current = tags,
                _ => {
                    return Some("已受理本次目标，但移除\"已整理\"标签未确认，追加的文件下载完成后可能不会自动整理，请在下载器核实".to_owned());
                }
            }
        }
        // 与整理轮询同一口径：TORRENT_TAG 可配置多个逗号分隔的标签，任务必须全部带上才会被扫描。
        let setting = (self.deps().torrent_tag)();
        let required: Vec<String> = setting
            .split(',')
            .map(mp_config::py_strip)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect();
        let missing: Vec<String> = required
            .iter()
            .filter(|t| !current.contains(t))
            .cloned()
            .collect();
        if missing.is_empty() {
            return None;
        }
        let joined = missing.join("、");
        tracing::info!("给种子 {torrent_hash} 打上标签：{joined}");
        if server.set_torrents_tag(&text(torrent_hash), &missing).await
            && let Some(refreshed) = self.task_tags(server, torrent_hash).await
            && required.iter().all(|t| refreshed.contains(t))
        {
            return None;
        }
        Some(format!(
            "已受理本次目标，但补写系统种子标签 {joined} 未确认，下载器整理只扫描带全部系统种子标签的任务，追加的文件下载完成后可能不会自动整理，请在下载器核实"
        ))
    }

    /// `_finish_selected_download`：完成新任务选集，失败不返回成功哈希（并请求移除本次新增任务，保留文件）。
    async fn finish_selected_download(
        &self,
        server: &Qbittorrent,
        torrent_hash: &str,
        episodes: &BTreeSet<i64>,
        selection: &SelectionContext,
        downloader: Option<&str>,
        layout: Option<String>,
    ) -> DownloadResult {
        let (selected, message) = self
            .select_download_files(server, torrent_hash, episodes, selection)
            .await;
        if !selected {
            return DownloadResult::failed(
                Self::discard_failed_selection(server, torrent_hash, &message).await,
            );
        }
        DownloadResult {
            downloader: self.resolved_downloader(downloader),
            hash: Some(torrent_hash.to_owned()),
            layout,
            message,
        }
    }

    /// `_discard_failed_selection`：清理本次新增但选集失败的任务，保留文件。
    async fn discard_failed_selection(
        server: &Qbittorrent,
        torrent_hash: &str,
        message: &str,
    ) -> String {
        if server
            .delete_torrents(Some(false), &text(torrent_hash))
            .await
        {
            format!("{message}；已请求移除本次新增任务（保留文件），等待后续重试或换源")
        } else {
            format!("{message}；移除本次新增任务失败，请在下载器核实（保留文件）")
        }
    }

    /// `_fetch_files_with_metadata`：暂停磁力取元数据，先启动任务再轮询文件列表，拿到后重新暂停。
    /// 返回（文件列表, 是否确认暂停, 失败说明）。
    async fn fetch_files_with_metadata(
        server: &Qbittorrent,
        torrent_hash: &str,
        failure: &str,
    ) -> (Vec<Value>, bool, Option<String>) {
        let ids = text(torrent_hash);
        if !server.start_torrents(&ids).await {
            return (
                Vec::new(),
                true,
                Some(format!("{failure}：获取种子文件失败")),
            );
        }
        let Some(files) = server
            .get_files(torrent_hash, METADATA_RETRY_TIMES, METADATA_RETRY_INTERVAL)
            .await
        else {
            if !server.stop_torrents(&ids).await {
                return (
                    Vec::new(),
                    false,
                    Some(format!(
                        "选集失败，任务 {torrent_hash} 启动任务未确认，请在下载器核实，未记录成功"
                    )),
                );
            }
            return (
                Vec::new(),
                true,
                Some(format!("{failure}：获取种子文件失败")),
            );
        };
        let paused = server.stop_torrents(&ids).await;
        if !paused {
            tracing::warn!("种子 {torrent_hash} 获取元数据后无法重新暂停，继续选集");
        }
        (files, paused, None)
    }

    /// `_wait_for_file_priorities`：轮询文件列表，直到不需要的文件优先级为 0、目标文件已选中；一直没确认时为 `None`。
    async fn wait_for_priorities(
        server: &Qbittorrent,
        torrent_hash: &str,
        unwanted: &[FileIndex],
        wanted: &[FileIndex],
    ) -> Option<HashMap<FileIndex, i64>> {
        for attempt in 0..FILES_RETRY_TIMES {
            if let Some(files) = server.get_files(torrent_hash, 1, 0.0).await {
                let current = file_priorities(&files).unwrap_or_default();
                if unwanted.iter().all(|id| current.get(id) == Some(&0))
                    && wanted
                        .iter()
                        .all(|id| current.get(id).is_some_and(|priority| *priority > 0))
                {
                    return Some(current);
                }
            }
            if attempt + 1 < FILES_RETRY_TIMES {
                server.sleep(FILES_RETRY_INTERVAL).await;
            }
        }
        None
    }

    /// 取消不需要的文件、选上目标文件，并逐步回读确认；失败时给出原因。
    ///
    /// 下载器受理设置后不一定立刻生效，没确认就启动会下到不需要的文件。列表里没有优先级时无从确认，直接设置。
    async fn apply_priorities(
        server: &Qbittorrent,
        torrent_hash: &str,
        files: &[Value],
        wanted: &[FileIndex],
        unwanted: &[FileIndex],
    ) -> Result<(), &'static str> {
        let hash_value = Value::String(torrent_hash.to_owned());
        if !unwanted.is_empty()
            && !server
                .set_files(&hash_value, &index_values(unwanted), &Value::from(0))
                .await
        {
            return Err("文件优先级设置未确认");
        }
        let mut priorities = file_priorities(files);
        if priorities.is_some() && !unwanted.is_empty() {
            let settled = Self::wait_for_priorities(server, torrent_hash, unwanted, &[]).await;
            priorities = Some(settled.ok_or("取消不需要的文件优先级未确认")?);
        }
        let pending: Vec<FileIndex> = match &priorities {
            Some(current) => wanted
                .iter()
                .copied()
                .filter(|id| current.get(id).copied().unwrap_or(0) == 0)
                .collect(),
            None => wanted.to_vec(),
        };
        if pending.is_empty() {
            return Ok(());
        }
        if !server
            .set_files(&hash_value, &index_values(&pending), &Value::from(1))
            .await
        {
            return Err("目标文件优先级设置未确认");
        }
        if priorities.is_some()
            && Self::wait_for_priorities(server, torrent_hash, unwanted, wanted)
                .await
                .is_none()
        {
            return Err("启动前文件优先级状态未确认");
        }
        Ok(())
    }

    /// `_select_download_files`：验证全部目标集数及优先级后启动；失败不确认成功，并明确暂停或未知状态。
    async fn select_download_files(
        &self,
        server: &Qbittorrent,
        torrent_hash: &str,
        episodes: &BTreeSet<i64>,
        selection: &SelectionContext,
    ) -> (bool, String) {
        let failure = format!("选集失败，任务 {torrent_hash} 保持暂停，请在下载器检查");
        let mut paused = true;
        let files = if let Some(files) = server
            .get_files(torrent_hash, FILES_RETRY_TIMES, FILES_RETRY_INTERVAL)
            .await
        {
            files
        } else {
            let (files, confirmed, error) =
                Self::fetch_files_with_metadata(server, torrent_hash, &failure).await;
            if let Some(error) = error {
                return (false, error);
            }
            paused = confirmed;
            files
        };
        // 取元数据后无法重新暂停时任务仍在运行，后续失败不得再称"保持暂停"。
        let state_failure = if paused {
            failure.clone()
        } else {
            format!("选集失败，任务 {torrent_hash} 启动任务未确认，请在下载器核实，未记录成功")
        };
        let entries: Vec<(FileIndex, String)> = files
            .iter()
            .filter_map(|item| {
                let id = item.get("id").and_then(Value::as_u64)?;
                Some((id, item.get("name").map(py_str).unwrap_or_default()))
            })
            .collect();
        let options = self.meta_options();
        let extensions = options.media_extensions();
        let picked = select_torrent_files(
            &entries,
            episodes,
            &Self::selection_rules(&extensions, &options, selection),
            true,
        );
        if episodes.is_empty() || !episodes.is_subset(&picked.matched) {
            let missing: Vec<i64> = episodes.difference(&picked.matched).copied().collect();
            return (
                false,
                format!(
                    "{state_failure}：未找到目标集数 {}，请检查季集映射",
                    int_list_repr(&missing)
                ),
            );
        }
        if let Err(reason) = Self::apply_priorities(
            server,
            torrent_hash,
            &files,
            &picked.wanted,
            &picked.unwanted,
        )
        .await
        {
            return (false, format!("{state_failure}：{reason}"));
        }
        if !self.resume_task(server, torrent_hash).await {
            if server.stop_torrents(&text(torrent_hash)).await {
                return (false, format!("{failure}：启动任务未确认，未记录成功"));
            }
            return (
                false,
                format!("选集失败，任务 {torrent_hash} 启动任务未确认，请在下载器核实，未记录成功"),
            );
        }
        (
            true,
            format!(
                "添加下载成功，已选择集数：{}",
                int_list_repr(&picked.matched)
            ),
        )
    }

    /// 按已知种子哈希向当前下载器实例核对已受理但尚未确认的任务，并在出现后完成收尾
    /// （`confirm_pending_download`）。
    ///
    /// 找不到适用实例时返回 `None`（模块调度器据此继续路由到其他下载器类型）；读取内容布局出错时同样返回
    /// `None`（Python 抛出）。查询出错返回 [`PendingDownloadCheckStatus::QueryError`]，调用方据此保留待确认保护。
    pub async fn confirm_pending_download(
        &self,
        request: &PendingCheckRequest,
    ) -> Option<PendingDownloadCheckResult> {
        let downloader = request.downloader.as_deref();
        let server = self.get_instance(downloader)?;
        let actual = self.resolved_downloader(downloader);
        let expected: BTreeSet<String> = request
            .hashes
            .iter()
            .map(|h| mp_config::py_strip(h).to_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        if expected.is_empty() {
            return Some(PendingDownloadCheckResult::status(
                PendingDownloadCheckStatus::NotFound,
                actual,
            ));
        }
        let (torrent_hash, query_error) = self.lookup_pending_task_hash(&server, &expected).await;
        if query_error {
            return Some(PendingDownloadCheckResult {
                message: format!("无法连接{MODULE_NAME}下载器"),
                ..PendingDownloadCheckResult::status(PendingDownloadCheckStatus::QueryError, actual)
            });
        }
        let Some(torrent_hash) = torrent_hash else {
            return Some(PendingDownloadCheckResult::status(
                PendingDownloadCheckStatus::NotFound,
                actual,
            ));
        };
        match self
            .finalize_pending_task(
                &server,
                &torrent_hash,
                actual,
                &request.selection,
                downloader,
            )
            .await
        {
            Ok(result) => Some(result),
            Err(err) => {
                tracing::error!("模块 {MODULE_NAME} 执行 confirm_pending_download 出错：{err}");
                None
            }
        }
    }

    /// `_finalize_pending_task`：为已在下载器中找到的待确认任务执行选集或整包收尾，并投影为核对结果。
    async fn finalize_pending_task(
        &self,
        server: &Qbittorrent,
        torrent_hash: &str,
        actual: Option<String>,
        selection: &SelectionContext,
        downloader: Option<&str>,
    ) -> Step<PendingDownloadCheckResult> {
        let state = self.existing_task_state(server, torrent_hash).await;
        let result = if let Some(episodes) = selection.target_episodes() {
            if state == ExistingTaskState::Unknown {
                return Ok(PendingDownloadCheckResult {
                    message: format!("读取{MODULE_NAME}待确认任务状态失败"),
                    ..PendingDownloadCheckResult::status(
                        PendingDownloadCheckStatus::QueryError,
                        actual,
                    )
                });
            }
            let confirmed = selection
                .confirmed_selection
                .as_ref()
                .map(|c| c.files_for(actual.as_deref().unwrap_or_default()));
            if state == ExistingTaskState::Paused && confirmed.is_none_or(|c| c.is_empty()) {
                // 延迟落地的暂停新任务：补做选集并启动
                let layout = content_layout(server).await;
                self.finish_selected_download(
                    server,
                    torrent_hash,
                    episodes,
                    selection,
                    downloader,
                    layout,
                )
                .await
            } else {
                self.finish_existing_task(server, torrent_hash, selection, downloader)
                    .await?
            }
        } else if state == ExistingTaskState::Error {
            let whole = SelectionContext {
                episodes: None,
                ..selection.clone()
            };
            self.finish_existing_task(server, torrent_hash, &whole, downloader)
                .await?
        } else {
            // 无需选集：仅运行态且启用强制继续时补设强制开始
            let layout = content_layout(server).await;
            if state == ExistingTaskState::Running && truthy(server.is_force_resume()) {
                server.torrents_set_force_start(&text(torrent_hash)).await;
            }
            DownloadResult {
                downloader: self.resolved_downloader(downloader),
                hash: Some(torrent_hash.to_owned()),
                layout,
                message: "添加下载成功".to_owned(),
            }
        };
        Ok(match result.hash {
            Some(hash) => PendingDownloadCheckResult {
                status: PendingDownloadCheckStatus::Confirmed,
                downloader: result.downloader.or(actual),
                download_hash: Some(hash),
                layout: result.layout,
                message: result.message,
            },
            None => PendingDownloadCheckResult {
                message: result.message,
                ..PendingDownloadCheckResult::status(PendingDownloadCheckStatus::Rejected, actual)
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_repr_matches_python() {
        assert_eq!(py_bytes_repr(b"magnet:?xt=1"), "b'magnet:?xt=1'");
        assert_eq!(py_bytes_repr(b"a'b"), "b\"a'b\"");
        assert_eq!(py_bytes_repr(b"a'\"b"), "b'a\\'\"b'");
        assert_eq!(py_bytes_repr(b"\x00\t\xff\\"), "b'\\x00\\t\\xff\\\\'");
    }

    #[test]
    fn torrent_name_follows_torrentool() {
        let single = b"d4:infod6:lengthi5e4:name5:a.mkv6:pieces0:ee";
        assert_eq!(
            parse_torrent_name(single),
            Ok(TorrentName::Name(Some("a.mkv".to_owned())))
        );
        assert_eq!(parse_torrent_name(b"de"), Ok(TorrentName::Name(None)));
        assert_eq!(parse_torrent_name(b"d1:ai1ee"), Ok(TorrentName::Name(None)));
        assert_eq!(parse_torrent_name(b"li1ee"), Ok(TorrentName::Broken));
        assert_eq!(
            parse_torrent_name(b"d4:info3:abce"),
            Ok(TorrentName::Broken)
        );
        assert!(parse_torrent_name(b"<html>").is_err());
    }

    #[test]
    fn list_repr() {
        assert_eq!(int_list_repr(&[]), "[]");
        assert_eq!(int_list_repr(&[3, 10]), "[3, 10]");
    }
}
