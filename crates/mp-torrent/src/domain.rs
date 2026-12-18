//! `app/domain/torrent.py` 的选集与已有任务受理规则，以及 `app/schemas/download.py` 的两个枚举。
//!
//! 文件名只取最后一级（`Path(name).name`），后缀按 Python 3.14 的 `PurePath.suffix` 计算；
//! 集号解析走 `mp-meta`（与 Python `MetaInfo` 对拍过的同一实现），解析选项由调用方注入。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use mp_meta::{MetaInfo, ParseOptions, parse_metainfo};
use serde_json::{Map, Value, json};

/// 下载器文件索引（qBittorrent 等下载器内的非负整数索引）。
pub type FileIndex = u64;

/// `DOWNLOAD_TASK_ALREADY_EXISTS`。
pub const DOWNLOAD_TASK_ALREADY_EXISTS: &str = "下载任务已存在";
/// `DOWNLOAD_TASK_FILES_APPENDED`。
pub const DOWNLOAD_TASK_FILES_APPENDED: &str = "下载任务已存在，已追加选择本次目标文件";
/// `DOWNLOAD_TASK_RESUMED`。
pub const DOWNLOAD_TASK_RESUMED: &str = "下载任务已存在，已恢复下载";

/// `DownloadTaskAction`：下载器受理一次提交时对任务实际做了什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DownloadTaskAction {
    /// 新建下载任务
    Created,
    /// 已有任务追加选择了本次目标文件
    Appended,
    /// 已有任务的目标文件此前已选中，恢复了暂停的任务
    Resumed,
    /// 已有任务原样复用
    Reused,
}

impl DownloadTaskAction {
    /// 枚举值（`created` 等）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Appended => "appended",
            Self::Resumed => "resumed",
            Self::Reused => "reused",
        }
    }

    /// `from_downloader_message`：按下载器返回的说明识别动作。
    #[must_use]
    pub fn from_downloader_message(message: Option<&str>) -> Self {
        match message.unwrap_or("") {
            DOWNLOAD_TASK_FILES_APPENDED => Self::Appended,
            DOWNLOAD_TASK_RESUMED => Self::Resumed,
            DOWNLOAD_TASK_ALREADY_EXISTS => Self::Reused,
            _ => Self::Created,
        }
    }

    /// `is_existing_task`。
    #[must_use]
    pub fn is_existing_task(self) -> bool {
        self != Self::Created
    }
}

/// `ExistingTaskRejection`：同一 hash 已在下载器中、但不能受理本次请求的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExistingTaskRejection {
    /// 读取不到文件列表
    FilesUnavailable,
    /// 文件列表里找不到能完整覆盖目标集的视频
    EpisodesNotFound,
    /// 目标主文件曾经 MP 确认选中、现在被取消
    FilesCancelled,
    /// 任务已暂停且目标尚未下载完成
    Paused,
    /// 下载器报告任务出错
    TaskError,
    /// 读取任务状态失败
    StateUnavailable,
    /// 追加选择等修改后未能确认
    NotConfirmed,
}

impl ExistingTaskRejection {
    /// 全部原因，顺序同 Python 枚举定义（`from_message` 按此顺序匹配）。
    pub const ALL: [Self; 7] = [
        Self::FilesUnavailable,
        Self::EpisodesNotFound,
        Self::FilesCancelled,
        Self::Paused,
        Self::TaskError,
        Self::StateUnavailable,
        Self::NotConfirmed,
    ];

    /// 枚举值，同时是失败说明的固定开头。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FilesUnavailable => "已有任务的文件列表暂时无法读取",
            Self::EpisodesNotFound => "已有任务中未找到目标集数",
            Self::FilesCancelled => "已有任务的目标文件已被取消选择",
            Self::Paused => "已有任务已暂停",
            Self::TaskError => "已有任务处于错误状态",
            Self::StateUnavailable => "已有任务的状态暂时无法读取",
            Self::NotConfirmed => "已有任务的修改未能确认",
        }
    }

    /// `is_resource_level`：同一原因的通知静默期较长（24 小时）。
    #[must_use]
    pub fn is_resource_level(self) -> bool {
        matches!(
            self,
            Self::EpisodesNotFound | Self::FilesCancelled | Self::TaskError
        )
    }

    /// `is_target_specific`：只针对本次请求的目标集。
    #[must_use]
    pub fn is_target_specific(self) -> bool {
        matches!(self, Self::EpisodesNotFound | Self::FilesCancelled)
    }

    /// `from_message`：说明以某个原因开头时返回该原因。
    #[must_use]
    pub fn from_message(message: Option<&str>) -> Option<Self> {
        let text = message.unwrap_or("");
        Self::ALL
            .into_iter()
            .find(|item| text.starts_with(item.as_str()))
    }

    /// `describe`：生成以原因开头的失败说明。
    #[must_use]
    pub fn describe(self, torrent_hash: &str, detail: &str) -> String {
        format!("{}（任务 {torrent_hash}）：{detail}", self.as_str())
    }
}

// ---------------------------------------------------------------------------
// 路径与文本小工具（Python 语义）
// ---------------------------------------------------------------------------

/// `PurePosixPath(text).name`。
#[must_use]
pub fn path_name(text: &str) -> &str {
    let trimmed = text.trim_end_matches('/');
    let last = trimmed.rsplit('/').find(|p| !p.is_empty() && *p != ".");
    // 根路径与空路径没有名称
    last.unwrap_or("")
}

/// `PurePosixPath(text).suffix`（Python 3.14：`name.lstrip('.')` 中最后一个点起的部分）。
#[must_use]
pub fn path_suffix(text: &str) -> &str {
    let name = path_name(text).trim_start_matches('.');
    name.rfind('.').map_or("", |i| &name[i..])
}

/// `str.splitlines()`。
#[must_use]
pub fn py_splitlines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut current));
            }
            '\n' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => lines.push(std::mem::take(&mut current)),
            other => current.push(other),
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Python `repr(sorted(ints))`。
fn int_list_repr<'a>(items: impl IntoIterator<Item = &'a i64>) -> String {
    let mut out = String::from("[");
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{item}");
    }
    out.push(']');
    out
}

// ---------------------------------------------------------------------------
// 选集
// ---------------------------------------------------------------------------

/// `EpisodeSelection`：下载目标季与识别阶段已经确认的季集对应关系。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EpisodeSelection {
    /// 目标季号，0 表示特别篇
    pub season: i64,
    /// 种子标题识别修正前的季号；`None` 表示未标季
    pub source_season: Option<i64>,
    /// 标题原集号与目标集号的对应项
    pub episode_map: Vec<(i64, i64)>,
}

/// `episode_selection_for_context`：从单季候选冻结季集依据。
///
/// `meta` 为候选的识别结果；`torrent` 为种子（标题, 副标题），没有种子信息时为 `None`。
#[must_use]
pub fn episode_selection_for_context(
    meta: Option<&MetaInfo>,
    torrent: Option<(&str, Option<&str>)>,
    options: &ParseOptions,
) -> Option<EpisodeSelection> {
    let meta = meta?;
    let seasons = meta.season_list();
    if seasons.len() != 1 {
        return None;
    }
    let season = seasons[0];
    let original =
        torrent.map(|(title, description)| parse_metainfo(title, description, None, options));
    let source_season = original.as_ref().and_then(|o| o.begin_season);
    let source_episodes = original
        .as_ref()
        .map(MetaInfo::episode_list)
        .unwrap_or_default();
    let target_episodes = meta.episode_list();
    let mut mapping = Vec::new();
    if let Some(original) = original.as_ref()
        && original.season_list().len() == 1
        && !source_episodes.is_empty()
        && source_episodes.len() == target_episodes.len()
        && (source_season != Some(season) || source_episodes != target_episodes)
    {
        mapping = source_episodes
            .iter()
            .copied()
            .zip(target_episodes.iter().copied())
            .collect();
    }
    Some(EpisodeSelection {
        season,
        source_season,
        episode_map: mapping,
    })
}

/// `_file_episode_coordinates`：（目标季中的集号，冲突为 `None`；是否带集号）。
fn file_episode_coordinates(
    name: &str,
    custom_words: Option<&[String]>,
    selection: Option<&EpisodeSelection>,
    options: &ParseOptions,
) -> (Option<BTreeSet<i64>>, bool) {
    let file_name = path_name(name);
    let original = parse_metainfo(file_name, None, None, options);
    let corrected_meta = custom_words
        .filter(|words| !words.is_empty())
        .map(|words| parse_metainfo(file_name, None, Some(words), options));
    let meta = corrected_meta.as_ref().unwrap_or(&original);
    let meta_episodes = meta.episode_list();
    let episodes: BTreeSet<i64> = meta_episodes.iter().copied().collect();
    let numbered = !episodes.is_empty();
    let Some(selection) = selection else {
        return (Some(episodes), numbered);
    };
    let corrected =
        (meta.begin_season, &meta_episodes) != (original.begin_season, &original.episode_list());
    if !corrected
        && !selection.episode_map.is_empty()
        && (original.begin_season.is_none() || original.begin_season == selection.source_season)
    {
        let mapping: HashMap<i64, i64> = selection.episode_map.iter().copied().collect();
        let mapped: BTreeSet<i64> = episodes
            .iter()
            .filter_map(|episode| mapping.get(episode).copied())
            .collect();
        return (
            if mapped.is_empty() {
                None
            } else {
                Some(mapped)
            },
            numbered,
        );
    }
    if meta.begin_season.is_some() && meta.season_list() != [selection.season] {
        return (None, numbered);
    }
    (Some(episodes), numbered)
}

/// `torrent_file_episodes`：文件在目标季中的已确认集号；冲突不贡献集数。
#[must_use]
pub fn torrent_file_episodes(
    name: &str,
    custom_words: Option<&[String]>,
    episode_selection: Option<&EpisodeSelection>,
    options: &ParseOptions,
) -> BTreeSet<i64> {
    file_episode_coordinates(name, custom_words, episode_selection, options)
        .0
        .unwrap_or_default()
}

/// 选集结果：需要下载的索引、不下载的索引、已选视频覆盖的目标集号。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileSelection {
    /// 需要下载的文件索引（输入顺序；唯一视频兜底的文件追加在末尾）
    pub wanted: Vec<FileIndex>,
    /// 不下载的文件索引
    pub unwanted: Vec<FileIndex>,
    /// 已选视频覆盖的集号
    pub matched: BTreeSet<i64>,
}

/// 选集的通用参数（与 Python 的关键字参数对应）。
#[derive(Debug, Clone, Copy)]
pub struct SelectionRules<'a> {
    /// 视频后缀（带点，大小写不敏感）
    pub media_extensions: &'a [String],
    /// 来源临时识别词（多行文本）
    pub custom_words: Option<&'a str>,
    /// 冻结的目标季与映射
    pub episode_selection: Option<&'a EpisodeSelection>,
    /// 识别选项
    pub options: &'a ParseOptions,
}

impl SelectionRules<'_> {
    fn extensions(&self) -> BTreeSet<String> {
        self.media_extensions
            .iter()
            .map(|e| e.to_lowercase())
            .collect()
    }

    fn words(&self) -> Option<Vec<String>> {
        self.custom_words
            .filter(|w| !w.is_empty())
            .map(py_splitlines)
    }
}

/// `select_torrent_files`：按目标季和已确认映射选择真实文件。
#[must_use]
pub fn select_torrent_files(
    files: &[(FileIndex, String)],
    episodes: &BTreeSet<i64>,
    rules: &SelectionRules<'_>,
    allow_single_fallback: bool,
) -> FileSelection {
    let extensions = rules.extensions();
    let words = rules.words();
    let mut entries = Vec::with_capacity(files.len());
    let mut excluded = BTreeSet::new();
    for (file_id, name) in files {
        let is_video = extensions.contains(&path_suffix(name).to_lowercase());
        let (mapped, numbered) = file_episode_coordinates(
            name,
            words.as_deref(),
            rules.episode_selection,
            rules.options,
        );
        if mapped.is_none() && (is_video || numbered) {
            excluded.insert(*file_id);
        }
        entries.push((*file_id, mapped.unwrap_or_default(), is_video));
    }
    select_episode_files(&entries, episodes, Some(&excluded), allow_single_fallback)
}

/// `select_episode_files`：按视频覆盖集数选择文件，保留无集号的非视频附属文件。
#[must_use]
pub fn select_episode_files(
    files: &[(FileIndex, BTreeSet<i64>, bool)],
    episodes: &BTreeSet<i64>,
    excluded: Option<&BTreeSet<FileIndex>>,
    allow_single_fallback: bool,
) -> FileSelection {
    let mut wanted = Vec::new();
    let mut unwanted = Vec::new();
    let mut matched = BTreeSet::new();
    let mut media_files: Vec<(FileIndex, &BTreeSet<i64>)> = Vec::new();
    let is_excluded = |id: FileIndex| excluded.is_some_and(|set| set.contains(&id));
    for (file_id, file_episodes, is_video) in files {
        if *is_video {
            media_files.push((*file_id, file_episodes));
        }
        if is_excluded(*file_id) {
            unwanted.push(*file_id);
        } else if !file_episodes.is_disjoint(episodes) {
            wanted.push(*file_id);
            if *is_video {
                matched.extend(file_episodes.iter().copied());
            }
        } else if file_episodes.is_empty() && !is_video {
            wanted.push(*file_id);
        } else {
            unwanted.push(*file_id);
        }
    }
    if allow_single_fallback
        && !episodes.is_subset(&matched)
        && episodes.len() == 1
        && media_files.len() == 1
    {
        let (file_id, file_episodes) = media_files[0];
        // 无交集的多集视频不能用唯一视频规则冒充目标单集。
        if file_episodes.len() <= 1 && !is_excluded(file_id) {
            if let Some(pos) = unwanted.iter().position(|id| *id == file_id) {
                unwanted.remove(pos);
            }
            wanted.push(file_id);
            matched.extend(episodes.iter().copied());
        }
    }
    FileSelection {
        wanted,
        unwanted,
        matched,
    }
}

// ---------------------------------------------------------------------------
// 已确认选集记录
// ---------------------------------------------------------------------------

/// `CONFIRMED_SELECTION_NOTE_KEY`。
pub const CONFIRMED_SELECTION_NOTE_KEY: &str = "confirmed_selection";
const CONFIRMED_SELECTION_VERSION: i64 = 3;
const CONFIRMED_SELECTION_MAX_FILES: u128 = 1 << 20;

/// `_index_ranges`：把文件索引压缩成升序、互不相邻的闭区间列表。
#[must_use]
pub fn index_ranges(indexes: &BTreeSet<FileIndex>) -> Vec<[FileIndex; 2]> {
    let mut ranges: Vec<[FileIndex; 2]> = Vec::new();
    for &index in indexes {
        match ranges.last_mut() {
            Some(last) if last[1].checked_add(1) == Some(index) => last[1] = index,
            _ => ranges.push([index, index]),
        }
    }
    ranges
}

/// `_indexes_from_ranges`：格式不符或展开后超过上限时为 `None`。
///
/// 超出 `u64` 的整数按格式不符处理（Python 能表示任意大整数；实际记录只由本规则写入）。
#[must_use]
pub fn indexes_from_ranges(ranges: &Value) -> Option<BTreeSet<FileIndex>> {
    let Value::Array(items) = ranges else {
        return None;
    };
    let mut indexes = BTreeSet::new();
    for item in items {
        let Value::Array(pair) = item else {
            return None;
        };
        if pair.len() != 2 {
            return None;
        }
        let first = pair[0].as_u64()?;
        let last = pair[1].as_u64()?;
        if first > last
            || indexes.len() as u128 + u128::from(last - first) + 1 > CONFIRMED_SELECTION_MAX_FILES
        {
            return None;
        }
        indexes.extend(first..=last);
    }
    Some(indexes)
}

/// `ConfirmedSelection`：MP 在同一种子各台下载器任务上确认选中过的文件索引。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConfirmedSelection {
    /// 下载器配置名称到确认文件索引（按名称排序）
    pub downloaders: BTreeMap<String, BTreeSet<FileIndex>>,
}

impl ConfirmedSelection {
    /// `files_for`：没有记录时为空集合。
    #[must_use]
    pub fn files_for(&self, downloader: &str) -> BTreeSet<FileIndex> {
        self.downloaders
            .get(downloader)
            .cloned()
            .unwrap_or_default()
    }

    /// `record`：记录某台下载器上本次确认选中的文件。
    #[must_use]
    pub fn record(&self, downloader: &str, files: &BTreeSet<FileIndex>, replace: bool) -> Self {
        let mut merged = if replace {
            BTreeSet::new()
        } else {
            self.files_for(downloader)
        };
        merged.extend(files.iter().copied());
        let mut downloaders = self.downloaders.clone();
        downloaders.insert(downloader.to_owned(), merged);
        Self { downloaders }
    }

    /// `to_note`：写入下载历史 note 的 JSON 值。
    #[must_use]
    pub fn to_note(&self) -> Value {
        let mut map = Map::new();
        for (name, files) in &self.downloaders {
            map.insert(name.clone(), json!(index_ranges(files)));
        }
        json!({"version": CONFIRMED_SELECTION_VERSION, "downloaders": Value::Object(map)})
    }

    /// `from_note`：从下载历史 note 读取确认记录。
    #[must_use]
    pub fn from_note(note: &Value) -> Self {
        let Some(Value::Object(payload)) = note.get(CONFIRMED_SELECTION_NOTE_KEY) else {
            return Self::default();
        };
        // Python 用 `!=` 比较：3 与 3.0 相等，布尔值不等于 3
        let version_ok = matches!(payload.get("version"), Some(Value::Number(n))
            if n.as_f64() == Some(3.0));
        if !version_ok {
            return Self::default();
        }
        let Some(Value::Object(downloaders)) = payload.get("downloaders") else {
            return Self::default();
        };
        let downloaders = downloaders
            .iter()
            .map(|(name, ranges)| {
                (
                    name.clone(),
                    indexes_from_ranges(ranges).unwrap_or_default(),
                )
            })
            .collect();
        Self { downloaders }
    }
}

// ---------------------------------------------------------------------------
// 已有任务受理决策
// ---------------------------------------------------------------------------

/// `ExistingTaskFile`：下载器中已有任务的单个文件当前状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingTaskFile {
    /// 下载器内的文件索引
    pub file_id: FileIndex,
    /// 种子内的相对路径
    pub name: String,
    /// 当前是否已设为需要下载
    pub wanted: bool,
    /// 文件数据是否已全部下载完成
    pub completed: bool,
}

/// `ExistingTaskState`：已有任务归一后的运行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExistingTaskState {
    /// 正在下载、排队、校验或做种
    Running,
    /// 已暂停或停止
    Paused,
    /// 下载器报告错误
    Error,
    /// 读取失败或无法识别
    Unknown,
}

impl ExistingTaskState {
    /// 枚举值（`running` 等）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Error => "error",
            Self::Unknown => "unknown",
        }
    }
}

/// `ExistingTaskSnapshot`：做受理决策所需的已有任务实时状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingTaskSnapshot {
    /// 实时文件列表；为空表示读取失败或尚无元数据
    pub files: Vec<ExistingTaskFile>,
    /// 归一后的运行状态
    pub state: ExistingTaskState,
}

/// `ExistingTaskDecision`：已有任务能否受理本次请求，以及受理时要做的最小改动。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExistingTaskDecision {
    /// 受理时下载器对任务的动作；拒绝时为 `None`
    pub action: Option<DownloadTaskAction>,
    /// 拒绝原因；受理时为 `None`
    pub rejection: Option<ExistingTaskRejection>,
    /// 拒绝时面向用户的细节与处理建议
    pub detail: String,
    /// 需要从不下载改为下载的文件索引
    pub enable: Vec<FileIndex>,
    /// 受理后必须处于选中状态的全部目标文件索引
    pub required: Vec<FileIndex>,
    /// 受理时是否需要恢复已暂停的任务
    pub resume: bool,
}

fn reject(rejection: ExistingTaskRejection, detail: String) -> ExistingTaskDecision {
    ExistingTaskDecision {
        rejection: Some(rejection),
        detail,
        ..ExistingTaskDecision::default()
    }
}

/// 以文件索引为键的文件表（Python `dict` 保留插入顺序，同索引后者覆盖值但保留首次位置）。
struct FileTable<'a> {
    order: Vec<FileIndex>,
    items: HashMap<FileIndex, &'a ExistingTaskFile>,
}

impl<'a> FileTable<'a> {
    fn new(files: impl IntoIterator<Item = &'a ExistingTaskFile>) -> Self {
        let mut order = Vec::new();
        let mut items = HashMap::new();
        for item in files {
            if items.insert(item.file_id, item).is_none() {
                order.push(item.file_id);
            }
        }
        Self { order, items }
    }

    fn get(&self, id: FileIndex) -> &'a ExistingTaskFile {
        self.items[&id]
    }

    fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
}

/// `_whole_torrent_targets`：全部视频文件；没有视频时为全部文件。
fn whole_torrent_targets(files: &FileTable<'_>, extensions: &BTreeSet<String>) -> Vec<FileIndex> {
    let media: Vec<FileIndex> = files
        .order
        .iter()
        .copied()
        .filter(|id| extensions.contains(&path_suffix(&files.get(*id).name).to_lowercase()))
        .collect();
    if media.is_empty() {
        files.order.clone()
    } else {
        media
    }
}

/// `_request_targets`：目标文件、被视频覆盖到的集号与主文件。
fn request_targets(
    files: &FileTable<'_>,
    episodes: Option<&BTreeSet<i64>>,
    rules: &SelectionRules<'_>,
) -> (Vec<FileIndex>, BTreeSet<i64>, BTreeSet<FileIndex>) {
    let extensions = rules.extensions();
    let primary: BTreeSet<FileIndex> = whole_torrent_targets(files, &extensions)
        .into_iter()
        .collect();
    if let Some(episodes) = episodes.filter(|e| !e.is_empty()) {
        let listing: Vec<(FileIndex, String)> = files
            .order
            .iter()
            .map(|id| (*id, files.get(*id).name.clone()))
            .collect();
        let selection = select_torrent_files(&listing, episodes, rules, true);
        return (selection.wanted, selection.matched, primary);
    }
    (primary.iter().copied().collect(), BTreeSet::new(), primary)
}

/// `confirmed_target_files`：从受理后读到的下载器文件列表算出本次确认选中的文件索引。
#[must_use]
pub fn confirmed_target_files(
    files: &[(FileIndex, String)],
    episodes: Option<&BTreeSet<i64>>,
    rules: &SelectionRules<'_>,
    new_task: bool,
) -> BTreeSet<FileIndex> {
    let owned: Vec<ExistingTaskFile> = files
        .iter()
        .map(|(id, name)| ExistingTaskFile {
            file_id: *id,
            name: name.clone(),
            wanted: true,
            completed: false,
        })
        .collect();
    let table = FileTable::new(&owned);
    if table.is_empty() {
        return BTreeSet::new();
    }
    let has_episodes = episodes.is_some_and(|e| !e.is_empty());
    if new_task && !has_episodes {
        return table.order.iter().copied().collect();
    }
    let (target, matched, _primary) = request_targets(&table, episodes, rules);
    if let Some(episodes) = episodes.filter(|e| !e.is_empty())
        && !episodes.is_subset(&matched)
    {
        return BTreeSet::new();
    }
    target.into_iter().collect()
}

/// `_decide_pending_task`：目标仍有未下载完成的文件时，按运行状态决定能否受理。
fn decide_pending_task(
    state: ExistingTaskState,
    enable: Vec<FileIndex>,
    required: Vec<FileIndex>,
    user_specified: bool,
) -> ExistingTaskDecision {
    match state {
        ExistingTaskState::Running => ExistingTaskDecision {
            action: Some(if enable.is_empty() {
                DownloadTaskAction::Reused
            } else {
                DownloadTaskAction::Appended
            }),
            enable,
            required,
            ..ExistingTaskDecision::default()
        },
        ExistingTaskState::Paused if user_specified => ExistingTaskDecision {
            action: Some(if enable.is_empty() {
                DownloadTaskAction::Resumed
            } else {
                DownloadTaskAction::Appended
            }),
            enable,
            required,
            resume: true,
            ..ExistingTaskDecision::default()
        },
        ExistingTaskState::Paused => reject(
            ExistingTaskRejection::Paused,
            "任务已暂停，目标文件尚未下载完成；MP 不恢复也不改动暂停的任务，本次改用其他资源。\
             如需继续使用该任务，请先在下载器或 MoviePilot 下载管理中恢复，或手动指定该种子下载"
                .to_owned(),
        ),
        _ => reject(
            ExistingTaskRejection::StateUnavailable,
            "读取任务运行状态失败，未改动该任务，稍后重试".to_owned(),
        ),
    }
}

/// `decide_existing_task`：同一 hash 已在下载器中时，判断能否受理本次请求。
///
/// `confirmed` 为 MP 此前在这台下载器的该任务上确认选中过的文件索引；`None` 表示没有该 hash 的下载历史。
#[must_use]
pub fn decide_existing_task(
    snapshot: &ExistingTaskSnapshot,
    episodes: Option<&BTreeSet<i64>>,
    confirmed: Option<&BTreeSet<FileIndex>>,
    rules: &SelectionRules<'_>,
    user_specified: bool,
) -> ExistingTaskDecision {
    let files = FileTable::new(&snapshot.files);
    if files.is_empty() {
        return reject(
            ExistingTaskRejection::FilesUnavailable,
            "读取文件列表失败（磁力任务可能尚未获取元数据），未改动该任务，稍后重试".to_owned(),
        );
    }
    if snapshot.state == ExistingTaskState::Error {
        return reject(
            ExistingTaskRejection::TaskError,
            "下载器报告该任务出错（例如数据文件缺失），未改动该任务，本次改用其他资源；请先在下载器中处理"
                .to_owned(),
        );
    }
    let (target, matched, primary) = request_targets(&files, episodes, rules);
    if let Some(episodes) = episodes.filter(|e| !e.is_empty())
        && !episodes.is_subset(&matched)
    {
        return reject(
            ExistingTaskRejection::EpisodesNotFound,
            format!(
                "未找到能覆盖目标集数 {} 的视频，未改动该任务，请检查季集映射",
                int_list_repr(episodes)
            ),
        );
    }
    let empty = BTreeSet::new();
    let previously_confirmed = if user_specified {
        &empty
    } else {
        confirmed.unwrap_or(&empty)
    };
    let cancelled: BTreeSet<FileIndex> = target
        .iter()
        .copied()
        .filter(|id| previously_confirmed.contains(id) && !files.get(*id).wanted)
        .collect();
    let mut cancelled_primary: Vec<&str> = cancelled
        .iter()
        .filter(|id| primary.contains(id))
        .map(|id| files.get(*id).name.as_str())
        .collect();
    cancelled_primary.sort_unstable();
    if !cancelled_primary.is_empty() {
        return reject(
            ExistingTaskRejection::FilesCancelled,
            format!(
                "目标文件 {} 曾由 MoviePilot 选中，现已在下载器中被取消选择，\
                 MP 不会重新选中，本次改用其他资源；如确实需要，请手动指定该种子下载",
                cancelled_primary.join("、")
            ),
        );
    }
    let required: Vec<FileIndex> = target
        .iter()
        .copied()
        .filter(|id| !cancelled.contains(id))
        .collect();
    let enable: Vec<FileIndex> = required
        .iter()
        .copied()
        .filter(|id| !files.get(*id).wanted)
        .collect();
    if required.iter().all(|id| files.get(*id).completed) {
        return ExistingTaskDecision {
            action: Some(if enable.is_empty() {
                DownloadTaskAction::Reused
            } else {
                DownloadTaskAction::Appended
            }),
            enable,
            required,
            ..ExistingTaskDecision::default()
        };
    }
    decide_pending_task(snapshot.state, enable, required, user_specified)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_helpers_follow_python() {
        for (text, name, suffix) in [
            ("a.", "a.", "."),
            (".a", ".a", ""),
            ("a..b", "a..b", ".b"),
            ("a/.", "a", ""),
            ("a/b/", "b", ""),
            ("/", "", ""),
            ("", "", ""),
            ("x/y.MKV", "y.MKV", ".MKV"),
            (".hidden.mp4", ".hidden.mp4", ".mp4"),
        ] {
            assert_eq!(path_name(text), name, "{text}");
            assert_eq!(path_suffix(text), suffix, "{text}");
        }
    }

    #[test]
    fn splitlines_matches_python() {
        assert_eq!(py_splitlines("a\r\nb\rc\n\nd\n"), ["a", "b", "c", "", "d"]);
        assert!(py_splitlines("").is_empty());
        assert_eq!(py_splitlines("\n"), [""]);
    }

    #[test]
    fn ranges_round_trip() {
        let set: BTreeSet<FileIndex> = [0, 1, 2, 5, 7, 8].into_iter().collect();
        let ranges = index_ranges(&set);
        assert_eq!(ranges, [[0, 2], [5, 5], [7, 8]]);
        assert_eq!(indexes_from_ranges(&json!(ranges)), Some(set));
        assert_eq!(indexes_from_ranges(&json!([[2, 1]])), None);
        assert_eq!(indexes_from_ranges(&json!([[0, 1 << 20]])), None);
        assert_eq!(indexes_from_ranges(&json!([[true, 1]])), None);
    }

    #[test]
    fn rejection_messages_round_trip() {
        let text = ExistingTaskRejection::Paused.describe("abc", "x");
        assert_eq!(text, "已有任务已暂停（任务 abc）：x");
        assert_eq!(
            ExistingTaskRejection::from_message(Some(&text)),
            Some(ExistingTaskRejection::Paused)
        );
        assert_eq!(
            DownloadTaskAction::from_downloader_message(Some(DOWNLOAD_TASK_RESUMED)),
            DownloadTaskAction::Resumed
        );
    }
}
