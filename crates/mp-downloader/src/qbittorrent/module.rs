//! `app/modules/qbittorrent/__init__.py` 的 `QbittorrentModule`（及其下载器基类）：按系统配置
//! `Downloaders` 创建实例、路由到默认或指定实例，并把任务投影为统一模型。
//!
//! 下载编排（`download()`：临时标签定位新任务、文件选择、已有任务受理）见 [`super::download`]。

use std::sync::{Arc, PoisonError, RwLock};

use mp_meta::{ParseOptions, parse_metainfo};
use serde::Serialize;
use serde_json::Value;

use super::client::{ClientDeps, InitError, Qbittorrent, TextOrList};
use crate::config::{
    DownloaderConf, normalize_path, normalize_return_path, parse_downloader_configs,
};
use crate::model::{
    DownloadTaskState, DownloaderFile, DownloaderInfo, DownloaderTorrent, TorrentQueryStatus,
};
use crate::pyfmt::{
    SizeInput, as_number, format_compact_size, format_duration, or_zero, py_str, truthy,
};
use crate::pypath::{posix_join_relative, posix_normalize};

/// 服务类型名（`Qbittorrent.__name__.lower()`）。
pub const SERVICE_NAME: &str = "qbittorrent";
/// 模块名称。
pub const MODULE_NAME: &str = "Qbittorrent";
/// 整理完成标签。
pub const TRANSFERRED_TAG: &str = "已整理";

const DOWNLOADING_STATES: [&str; 7] = [
    "allocating",
    "checkingdl",
    "downloading",
    "forceddl",
    "metadl",
    "queueddl",
    "stalleddl",
];
const PAUSED_STATES: [&str; 5] = ["paused", "pauseddl", "pausedup", "stoppeddl", "stoppedup"];

/// 读取系统配置 `Downloaders` 原始值。
pub type ConfigReader = Arc<dyn Fn() -> Value + Send + Sync>;
/// 读取运行时设置 `TORRENT_TAG`。
pub type TagReader = Arc<dyn Fn() -> String + Send + Sync>;
/// 生成指定长度的随机字符串（`text_tools.random_string`），用于添加任务时的临时标签。
pub type RandomString = Arc<dyn Fn(usize) -> String + Send + Sync>;

/// `random_string` 的字符表（照搬 Python，`I`/`i` 位置上是 `G`/`g` 的历史拼写）。
const RANDOM_ALPHABET: &[u8] = b"ABCDEFGHIGKLMNOPQRSTUVWXYZabcdefghigklmnopqrstuvwxyz0123456789";

/// 默认的随机字符串生成器：按字符表均匀取字符（拒绝采样；系统随机源不可用时退回固定字符）。
#[must_use]
pub fn default_random_string() -> RandomString {
    Arc::new(|length| {
        // 62 × 4 = 248：只接受小于它的字节，避免取模偏差。
        const LIMIT: u8 = 248;
        let mut out = String::with_capacity(length);
        let mut buf = [0_u8; 64];
        while out.len() < length {
            if getrandom::fill(&mut buf).is_err() {
                buf = [0; 64];
            }
            for byte in buf.into_iter().filter(|b| *b < LIMIT) {
                out.push(char::from(
                    RANDOM_ALPHABET[usize::from(byte) % RANDOM_ALPHABET.len()],
                ));
                if out.len() == length {
                    break;
                }
            }
        }
        out
    })
}

/// 模块依赖。
#[derive(Clone)]
pub struct ModuleDeps {
    /// 系统配置 `Downloaders` 读取器（每次解析默认下载器时实时读取）
    pub config_reader: ConfigReader,
    /// `TORRENT_TAG` 读取器
    pub torrent_tag: TagReader,
    /// 标题识别选项的初值（选集也用其中的视频后缀 `RMT_MEDIAEXT`）
    pub meta_options: Arc<ParseOptions>,
    /// 客户端依赖
    pub client: ClientDeps,
    /// 临时标签的随机字符串生成器（默认 [`default_random_string`]）
    pub random_string: RandomString,
}

impl std::fmt::Debug for ModuleDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModuleDeps")
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

/// `_DownloaderModuleBase._existing_task_files` 的文件状态。
#[derive(Debug, Clone, PartialEq)]
pub struct ExistingTaskFile {
    /// 文件索引原值
    pub file_id: Value,
    /// 任务内相对路径
    pub name: String,
    /// 是否已选中（优先级大于 0）
    pub wanted: bool,
    /// 是否已完成（进度为 1，或空文件）
    pub completed: bool,
}

/// `update_torrent` 各项的执行结果；未提供的项为 `None`（不出现在序列化结果中）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UpdateTorrentResult {
    /// 限速与做种策略
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limits: Option<bool>,
    /// Tracker
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trackers: Option<bool>,
    /// 保存目录
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save_path: Option<bool>,
    /// 分类
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<bool>,
}

/// `update_torrent` 的参数。
#[derive(Debug, Clone, Default)]
pub struct UpdateTorrent {
    /// 下载限速（KB/s）
    pub download_limit: Option<f64>,
    /// 上传限速（KB/s）
    pub upload_limit: Option<f64>,
    /// 追加的 Tracker
    pub tracker_list: Option<Vec<String>>,
    /// 新保存目录（存储路径，按路径映射转换）
    pub save_path: Option<String>,
    /// 分类
    pub category: Option<String>,
    /// 分享率限制
    pub ratio_limit: Option<f64>,
    /// 做种时间限制（分钟）
    pub seeding_time_limit: Option<i64>,
}

type Named<T> = Vec<(Option<String>, T)>;

#[derive(Default)]
struct ModuleState {
    configs: Option<Named<DownloaderConf>>,
    instances: Option<Named<Arc<Qbittorrent>>>,
    init_errors: Named<String>,
}

fn named_get<'a, T>(items: &'a Named<T>, name: Option<&str>) -> Option<&'a T> {
    items
        .iter()
        .find(|(n, _)| n.as_deref() == name)
        .map(|(_, v)| v)
}

fn named_put<T>(items: &mut Named<T>, name: Option<String>, value: T) {
    match items.iter_mut().find(|(n, _)| *n == name) {
        Some(slot) => slot.1 = value,
        None => items.push((name, value)),
    }
}

/// qBittorrent 下载器模块。
pub struct QbittorrentModule {
    deps: ModuleDeps,
    /// 当前的标题识别选项；初值取自依赖，配置变更时替换
    meta_options: RwLock<Arc<ParseOptions>>,
    state: RwLock<ModuleState>,
}

impl std::fmt::Debug for QbittorrentModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QbittorrentModule")
            .field("deps", &self.deps)
            .finish_non_exhaustive()
    }
}

/// `__normalize_torrent_state`：qBittorrent 原始状态归一为统一状态值。
#[must_use]
pub fn normalize_torrent_state(state: Option<&Value>) -> &'static str {
    let text = state
        .filter(|s| truthy(s))
        .map(py_str)
        .map(|s| mp_config::py_strip(&s).to_lowercase())
        .unwrap_or_default();
    if PAUSED_STATES.contains(&text.as_str()) {
        DownloadTaskState::Paused.as_str()
    } else if DOWNLOADING_STATES.contains(&text.as_str()) {
        DownloadTaskState::Downloading.as_str()
    } else {
        DownloadTaskState::Completed.as_str()
    }
}

/// `_content_relative_paths`：文件名换算为相对任务内容路径的路径；缺路径或不在内容路径下为 `None`。
///
/// 平铺种子由 qBittorrent 按种子名建任务目录，文件名却可能不带这个目录：内容路径就在保存目录下一级时，改按内容路径拼接。
/// 同一任务的文件名只按一种方式解释。
#[must_use]
pub fn content_relative_paths(
    names: &[String],
    save_path: Option<&str>,
    content_path: Option<&str>,
) -> Option<Vec<String>> {
    if names.is_empty() {
        return Some(Vec::new());
    }
    let (Some(save_path), Some(content_path)) = (
        save_path.filter(|s| !s.is_empty()),
        content_path.filter(|s| !s.is_empty()),
    ) else {
        return None;
    };
    let root = content_path.replace('\\', "/");
    let base = save_path.replace('\\', "/");
    let relative_to = |anchor: &str| -> Option<Vec<String>> {
        names
            .iter()
            .map(|name| {
                let name = name.replace('\\', "/");
                posix_join_relative(anchor, name.trim_start_matches('/'), &root)
            })
            .collect()
    };
    relative_to(&base).or_else(|| {
        let root = posix_normalize(&root);
        let (parent, _) = root.rsplit_once('/')?;
        let parent = if parent.is_empty() { "/" } else { parent };
        (parent == posix_normalize(&base))
            .then(|| relative_to(&root))
            .flatten()
    })
}

fn opt_string(value: Option<&Value>) -> Option<String> {
    match value {
        None | Some(Value::Null) => None,
        Some(other) => Some(py_str(other)),
    }
}

fn opt_float(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::String(s)) => mp_config::parse_py_float(s),
        other => other.and_then(as_number),
    }
}

fn opt_int(value: Option<&Value>) -> Option<i64> {
    #[allow(clippy::cast_possible_truncation)]
    match value {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::String(s)) => mp_config::parse_py_int(s).and_then(|i| i64::try_from(i).ok()),
        _ => None,
    }
}

/// 任务内容路径（`__get_torrent_path`）：优先 `content_path`，否则保存目录拼名称。
fn torrent_path(torrent: &Value) -> String {
    if let Some(content) = torrent.get("content_path").filter(|v| truthy(v)) {
        return posix_normalize(&py_str(content));
    }
    let save = torrent.get("save_path").map(py_str).unwrap_or_default();
    let name = torrent.get("name").map(py_str).unwrap_or_default();
    if save.is_empty() || name.starts_with('/') {
        posix_normalize(&name)
    } else {
        posix_normalize(&format!("{save}/{name}"))
    }
}

/// 文件项转为统一模型（`DownloaderFile.model_validate`），无法转换的可选字段为 `None`。
fn downloader_file(item: &Value) -> DownloaderFile {
    let id = item.get("id").filter(|v| !v.is_null()).map(|v| match v {
        Value::Number(n) if n.as_i64().is_none() => opt_int(Some(v)).map_or(v.clone(), Value::from),
        other => other.clone(),
    });
    DownloaderFile {
        id,
        name: item.get("name").map(py_str).unwrap_or_default(),
        size: opt_int(item.get("size")),
        priority: opt_int(item.get("priority")),
        progress: opt_float(item.get("progress")),
    }
}

impl QbittorrentModule {
    /// 创建模块（尚未读取配置）。
    #[must_use]
    pub fn new(deps: ModuleDeps) -> Self {
        Self {
            meta_options: RwLock::new(Arc::clone(&deps.meta_options)),
            deps,
            state: RwLock::new(ModuleState::default()),
        }
    }

    /// 换成新的标题识别选项（自定义识别词或媒体扩展名变更后）。
    pub fn set_meta_options(&self, options: Arc<ParseOptions>) {
        *self
            .meta_options
            .write()
            .unwrap_or_else(PoisonError::into_inner) = options;
    }

    /// 当前的标题识别选项。
    pub(crate) fn meta_options(&self) -> Arc<ParseOptions> {
        Arc::clone(
            &self
                .meta_options
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// 模块名称。
    #[must_use]
    pub fn get_name() -> &'static str {
        MODULE_NAME
    }

    /// 模块依赖（同 crate 的下载编排使用）。
    pub(crate) fn deps(&self) -> &ModuleDeps {
        &self.deps
    }

    fn read<T>(&self, f: impl FnOnce(&ModuleState) -> T) -> T {
        f(&self.state.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// 当前全部下载器配置（所有类型）。
    fn all_configs(&self) -> Vec<DownloaderConf> {
        parse_downloader_configs(&(self.deps.config_reader)())
    }

    /// `init_module`：按配置创建并登录本类型的已启用实例。单条配置失败记录到初始化错误；全部失败时
    /// 返回首个错误（状态仍已更新）。
    pub async fn init_module(&self) -> Result<(), InitError> {
        let mut configs: Named<DownloaderConf> = Vec::new();
        for conf in self.all_configs() {
            if conf.kind.as_deref() == Some(SERVICE_NAME) && conf.is_enabled() {
                named_put(&mut configs, conf.name.clone(), conf);
            }
        }
        let mut instances: Named<Arc<Qbittorrent>> = Vec::new();
        let mut init_errors: Named<String> = Vec::new();
        let mut first_error = None;
        for (name, conf) in &configs {
            let result = match &conf.config {
                None => Err(InitError {
                    class: "TypeError",
                    message: "'NoneType' object is not a mapping".to_owned(),
                }),
                Some(config) => Qbittorrent::new(config, self.deps.client.clone()).await,
            };
            match result {
                Ok(client) => named_put(&mut instances, name.clone(), Arc::new(client)),
                Err(err) => {
                    tracing::error!(
                        "初始化 {SERVICE_NAME} 服务实例 {} 失败：{err}",
                        name.as_deref().unwrap_or("<未命名>")
                    );
                    named_put(&mut init_errors, name.clone(), err.message.clone());
                    first_error.get_or_insert(err);
                }
            }
        }
        let fail = !configs.is_empty() && instances.is_empty();
        {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            state.configs = Some(configs);
            state.instances = Some(instances);
            state.init_errors = init_errors;
        }
        match first_error {
            Some(err) if fail => Err(err),
            _ => Ok(()),
        }
    }

    /// 最近一次初始化中失败的实例：（配置名, 错误说明）。
    #[must_use]
    pub fn get_init_errors(&self) -> Vec<(Option<String>, String)> {
        self.read(|state| state.init_errors.clone())
    }

    /// 全部实例：（配置名, 客户端）。
    #[must_use]
    pub fn get_instances(&self) -> Vec<(Option<String>, Arc<Qbittorrent>)> {
        self.read(|state| state.instances.clone().unwrap_or_default())
    }

    /// 默认下载器名称：已启用配置（所有类型）中标记默认的第一个，否则第一个已启用的。
    #[must_use]
    pub fn get_default_config_name(&self) -> Option<String> {
        let enabled: Vec<DownloaderConf> = self
            .all_configs()
            .into_iter()
            .filter(DownloaderConf::is_enabled)
            .collect();
        enabled
            .iter()
            .find(|c| c.is_default())
            .or_else(|| enabled.first())
            .and_then(|c| c.name.clone())
    }

    /// 指定名称（空为默认）的实例。
    #[must_use]
    pub fn get_instance(&self, name: Option<&str>) -> Option<Arc<Qbittorrent>> {
        let instances = self.read(|state| state.instances.clone().unwrap_or_default());
        if instances.is_empty() {
            return None;
        }
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            named_get(&instances, Some(name)).cloned()
        } else {
            let default = self.get_default_config_name()?;
            named_get(&instances, Some(&default)).cloned()
        }
    }

    /// 指定名称（空为默认）的配置。
    #[must_use]
    pub fn get_config(&self, name: Option<&str>) -> Option<DownloaderConf> {
        let configs = self.read(|state| state.configs.clone().unwrap_or_default());
        if configs.is_empty() {
            return None;
        }
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            named_get(&configs, Some(name)).cloned()
        } else {
            let default = self.get_default_config_name()?;
            named_get(&configs, Some(&default)).cloned()
        }
    }

    /// 存储路径转为下载器路径。
    #[must_use]
    pub fn normalize_path(&self, path: &str, downloader: Option<&str>) -> String {
        normalize_path(path, self.get_config(downloader).as_ref())
    }

    /// 下载器路径转为存储 URI。
    #[must_use]
    pub fn normalize_return_path(&self, path: &str, downloader: Option<&str>) -> String {
        normalize_return_path(path, self.get_config(downloader).as_ref())
    }

    fn servers(&self, downloader: Option<&str>) -> Option<Vec<(Option<String>, Arc<Qbittorrent>)>> {
        match downloader.filter(|d| !d.is_empty()) {
            Some(name) => {
                let server = self.get_instance(Some(name))?;
                Some(vec![(Some(name.to_owned()), server)])
            }
            None => Some(self.get_instances()),
        }
    }

    fn build_torrent(&self, downloader: Option<&str>, torrent: &Value) -> DownloaderTorrent {
        let title = torrent.get("name").map(py_str).unwrap_or_default();
        let meta = parse_metainfo(&title, None, None, &self.meta_options());
        let path = torrent_path(torrent);
        let dlspeed = torrent
            .get("dlspeed")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(Value::from(0));
        let dlspeed_number = as_number(&dlspeed).unwrap_or(0.0);
        let total_size = or_zero(torrent.get("total_size")).unwrap_or(0.0);
        let completed = or_zero(torrent.get("completed")).unwrap_or(0.0);
        let save_path = torrent
            .get("save_path")
            .filter(|v| truthy(v))
            .map(|save| self.normalize_return_path(&posix_normalize(&py_str(save)), downloader));
        DownloaderTorrent {
            downloader: downloader.map(str::to_owned),
            title: opt_string(torrent.get("name")),
            name: Some(meta.name()),
            year: meta.year.clone(),
            season_episode: Some(meta.season_episode()),
            path: Some(posix_normalize(
                &self.normalize_return_path(&path, downloader),
            )),
            save_path,
            content_path: Some(self.normalize_return_path(&path, downloader)),
            hash: opt_string(torrent.get("hash")),
            size: Some(total_size),
            selected_size: opt_float(torrent.get("size")),
            tags: opt_string(torrent.get("tags")),
            category: opt_string(torrent.get("category")),
            download_limit: Some(or_zero(torrent.get("dl_limit")).unwrap_or(0.0) / 1024.0),
            upload_limit: Some(or_zero(torrent.get("up_limit")).unwrap_or(0.0) / 1024.0),
            ratio_limit: opt_float(torrent.get("ratio_limit")),
            seeding_time_limit: opt_int(torrent.get("seeding_time_limit")),
            progress: Some(or_zero(torrent.get("progress")).unwrap_or(0.0) * 100.0),
            state: Some(normalize_torrent_state(torrent.get("state")).to_owned()),
            dlspeed: Some(format_compact_size(&SizeInput::from_value(Some(&dlspeed)))),
            upspeed: Some(format_compact_size(&SizeInput::from_value(
                torrent.get("upspeed"),
            ))),
            left_time: Some(if dlspeed_number > 0.0 {
                format_duration((total_size - completed) / dlspeed_number)
            } else {
                String::new()
            }),
            ..DownloaderTorrent::default()
        }
    }

    /// `_existing_task_files`：读取任务实时文件状态；读取失败或无文件时为 `None`。
    pub async fn existing_task_files(
        &self,
        server: &Qbittorrent,
        torrent_hash: &str,
    ) -> Option<Vec<ExistingTaskFile>> {
        let files = server.get_files(torrent_hash, 1, 0.0).await?;
        Some(
            files
                .iter()
                .map(|item| ExistingTaskFile {
                    file_id: item.get("id").cloned().unwrap_or(Value::Null),
                    name: item.get("name").map(py_str).unwrap_or_default(),
                    wanted: or_zero(item.get("priority")).is_some_and(|p| p > 0.0),
                    completed: or_zero(item.get("progress")).is_some_and(|p| p >= 1.0)
                        || item.get("size").and_then(as_number) == Some(0.0),
                })
                .collect(),
        )
    }

    /// `_admit_transfer_torrent`：只选中部分文件的已完成任务附上未下载完成的文件；读不到文件状态
    /// 或路径对不上时本轮不交给整理。
    async fn admit_transfer_torrent(
        &self,
        server: &Qbittorrent,
        mut torrent: DownloaderTorrent,
        save_path: Option<&str>,
        content_path: Option<&str>,
    ) -> Vec<DownloaderTorrent> {
        let (Some(selected), total) = (torrent.selected_size, torrent.size.unwrap_or(0.0)) else {
            return vec![torrent];
        };
        let Some(hash) = torrent.hash.clone().filter(|h| !h.is_empty()) else {
            return vec![torrent];
        };
        if total == 0.0 || selected >= total {
            return vec![torrent];
        }
        let files = self
            .existing_task_files(server, &hash)
            .await
            .filter(|f| !f.is_empty());
        let Some(files) = files else {
            tracing::warn!(
                "读取种子 {hash} 的文件状态失败，无法排除未下载完成的文件，本轮暂不整理"
            );
            return Vec::new();
        };
        let names: Vec<String> = files
            .into_iter()
            .filter(|f| !f.completed)
            .map(|f| f.name)
            .collect();
        let Some(incomplete) = content_relative_paths(&names, save_path, content_path) else {
            tracing::warn!(
                "种子 {hash} 的文件路径对应不到任务内容路径（下载器保存目录 {}，内容路径 {}），无法排除未下载完成的文件，本轮暂不整理",
                save_path.unwrap_or("None"),
                content_path.unwrap_or("None")
            );
            return Vec::new();
        };
        torrent.incomplete_files = Some(incomplete);
        vec![torrent]
    }

    /// 任务列表：按哈希、状态和系统标签筛选并投影为统一模型；指定实例不可用时为 `None`。
    pub async fn list_torrents(
        &self,
        status: Option<&str>,
        hashs: Option<&TextOrList>,
        downloader: Option<&str>,
        include_all_tags: bool,
    ) -> Option<Vec<DownloaderTorrent>> {
        let servers = self.servers(downloader)?;
        let query_status = TorrentQueryStatus::normalize(status);
        let query_tags = (!include_all_tags).then(|| TextOrList::Text((self.deps.torrent_tag)()));
        let tags = query_tags.as_ref();
        let mut result = Vec::new();
        if let Some(hashs) = hashs.filter(|h| h.is_truthy()) {
            for (name, server) in &servers {
                let (torrents, _) = server.get_torrents(Some(hashs), None, tags).await;
                result.extend(
                    torrents
                        .iter()
                        .map(|t| self.build_torrent(name.as_deref(), t)),
                );
            }
            return Some(result);
        }
        match query_status {
            TorrentQueryStatus::Transfer => {
                for (name, server) in &servers {
                    let torrents = server
                        .get_completed_torrents(None, tags)
                        .await
                        .unwrap_or_default();
                    for torrent in &torrents {
                        let transferred = match torrent.get("tags").filter(|v| truthy(v)) {
                            Some(Value::String(text)) => text.contains(TRANSFERRED_TAG),
                            Some(Value::Array(items)) => {
                                items.iter().any(|t| t.as_str() == Some(TRANSFERRED_TAG))
                            }
                            _ => false,
                        };
                        if transferred {
                            continue;
                        }
                        let built = self.build_torrent(name.as_deref(), torrent);
                        let save_path = torrent
                            .get("save_path")
                            .filter(|v| !v.is_null())
                            .map(py_str);
                        let content_path = torrent_path(torrent);
                        result.extend(
                            self.admit_transfer_torrent(
                                server,
                                built,
                                save_path.as_deref(),
                                Some(&content_path),
                            )
                            .await,
                        );
                    }
                }
            }
            TorrentQueryStatus::Downloading => {
                for (name, server) in &servers {
                    let torrents = server
                        .get_downloading_torrents(None, tags)
                        .await
                        .unwrap_or_default();
                    result.extend(
                        torrents
                            .iter()
                            .map(|t| self.build_torrent(name.as_deref(), t)),
                    );
                }
            }
            TorrentQueryStatus::All
            | TorrentQueryStatus::Completed
            | TorrentQueryStatus::Paused => {
                for (name, server) in &servers {
                    let (torrents, _) = server.get_torrents(None, None, tags).await;
                    for torrent in &torrents {
                        let state = normalize_torrent_state(torrent.get("state"));
                        if query_status != TorrentQueryStatus::All && state != query_status.as_str()
                        {
                            continue;
                        }
                        result.push(self.build_torrent(name.as_deref(), torrent));
                    }
                }
            }
        }
        Some(result)
    }

    /// 为整理完成的任务添加「已整理」标签；期间追加了待下载文件（或读不到文件状态）时撤回标签。
    pub async fn transfer_completed(&self, hashs: &str, downloader: Option<&str>) {
        let Some(server) = self.get_instance(downloader) else {
            return;
        };
        let ids = TextOrList::Text(hashs.to_owned());
        server
            .set_torrents_tag(&ids, &[TRANSFERRED_TAG.to_owned()])
            .await;
        let pending = match self.existing_task_files(&server, hashs).await {
            Some(files) if !files.is_empty() => files.iter().any(|f| f.wanted && !f.completed),
            _ => true,
        };
        if pending {
            tracing::info!("种子 {hashs} 在整理期间追加了新文件，撤回已整理标签");
            server
                .remove_torrents_tag(&ids, &TextOrList::List(vec![TRANSFERRED_TAG.to_owned()]))
                .await;
        }
    }

    /// 删除任务（Python 默认 `delete_file=True`，同时删除文件）；找不到实例时为 `None`。
    pub async fn remove_torrents(
        &self,
        hashs: &TextOrList,
        delete_file: bool,
        downloader: Option<&str>,
    ) -> Option<bool> {
        let server = self.get_instance(downloader)?;
        Some(server.delete_torrents(Some(delete_file), hashs).await)
    }

    /// 追加标签；找不到实例时为 `None`。
    pub async fn set_torrents_tag(
        &self,
        hashs: &TextOrList,
        tags: &[String],
        downloader: Option<&str>,
    ) -> Option<bool> {
        let server = self.get_instance(downloader)?;
        Some(server.set_torrents_tag(hashs, tags).await)
    }

    /// 修改任务属性，只执行提供了的项；找不到实例时为 `None`。
    pub async fn update_torrent(
        &self,
        hash_string: &str,
        downloader: Option<&str>,
        update: &UpdateTorrent,
    ) -> Option<UpdateTorrentResult> {
        let server = self.get_instance(downloader)?;
        let mut result = UpdateTorrentResult::default();
        if update.download_limit.is_some()
            || update.upload_limit.is_some()
            || update.ratio_limit.is_some()
            || update.seeding_time_limit.is_some()
        {
            result.limits = Some(
                server
                    .change_torrent(
                        hash_string,
                        update.upload_limit,
                        update.download_limit,
                        update.ratio_limit,
                        update.seeding_time_limit,
                    )
                    .await,
            );
        }
        if let Some(trackers) = &update.tracker_list {
            result.trackers = Some(server.update_tracker(hash_string, trackers).await);
        }
        if let Some(save_path) = &update.save_path {
            let location = self.normalize_path(save_path, downloader);
            result.save_path = Some(server.set_torrent_location(hash_string, &location).await);
        }
        if let Some(category) = &update.category {
            result.category = Some(
                server
                    .set_torrent_category(hash_string, Some(category))
                    .await,
            );
        }
        Some(result)
    }

    /// 各实例中任务的 Tracker：（实例名, 地址列表）；指定实例不可用时为 `None`，查询失败的实例跳过。
    pub async fn get_torrent_trackers(
        &self,
        hash_string: &str,
        downloader: Option<&str>,
    ) -> Option<Vec<(Option<String>, Vec<String>)>> {
        let servers = self.servers(downloader)?;
        let mut result = Vec::new();
        for (name, server) in servers {
            if let Some(trackers) = server.get_trackers(hash_string).await {
                named_put(&mut result, name, trackers);
            }
        }
        Some(result)
    }

    /// 启动任务；找不到实例时为 `None`。
    pub async fn start_torrents(
        &self,
        hashs: &TextOrList,
        downloader: Option<&str>,
    ) -> Option<bool> {
        let server = self.get_instance(downloader)?;
        Some(server.start_torrents(hashs).await)
    }

    /// 暂停任务；找不到实例时为 `None`。
    pub async fn stop_torrents(
        &self,
        hashs: &TextOrList,
        downloader: Option<&str>,
    ) -> Option<bool> {
        let server = self.get_instance(downloader)?;
        Some(server.stop_torrents(hashs).await)
    }

    /// 任务文件列表；找不到实例或没有文件清单时为 `None`。
    pub async fn torrent_files(
        &self,
        tid: &str,
        downloader: Option<&str>,
    ) -> Option<Vec<DownloaderFile>> {
        let server = self.get_instance(downloader)?;
        let files = server.get_files(tid, 1, 0.0).await?;
        Some(files.iter().map(downloader_file).collect())
    }

    /// 把任务里的文件设为不下载；找不到实例或设置失败时为 `false`。
    pub async fn skip_files(&self, tid: &str, ids: &[Value], downloader: Option<&str>) -> bool {
        let Some(server) = self.get_instance(downloader) else {
            return false;
        };
        server
            .set_files(&Value::from(tid), &Value::from(ids), &Value::from(0))
            .await
    }

    /// 各实例的速度与累计传输量；指定实例不可用时为 `None`，统计失败的实例跳过。
    pub async fn downloader_info(&self, downloader: Option<&str>) -> Option<Vec<DownloaderInfo>> {
        let servers = self.servers(downloader)?;
        let mut result = Vec::new();
        for (_, server) in servers {
            let Some(info) = server.transfer_info().await.filter(|i| !i.is_empty()) else {
                continue;
            };
            let get = |key: &str| opt_float(info.get(key));
            result.push(DownloaderInfo {
                download_speed: get("dl_info_speed"),
                upload_speed: get("up_info_speed"),
                download_size: get("dl_info_data"),
                upload_size: get("up_info_data"),
                free_space: Some(0.0),
            });
        }
        Some(result)
    }

    /// 检查全部实例连接（必要时先重连）：有初始化错误时优先报告；没有实例时为 `None`。
    pub async fn test(&self) -> Option<(bool, String)> {
        if let Some((name, error)) = self.get_init_errors().into_iter().next() {
            return Some((
                false,
                format!(
                    "初始化{MODULE_NAME}下载器失败：{}（{error}）",
                    name.filter(|n| !n.is_empty())
                        .as_deref()
                        .unwrap_or("未命名")
                ),
            ));
        }
        let instances = self.get_instances();
        if instances.is_empty() {
            return None;
        }
        for (name, server) in instances {
            if server.is_inactive() {
                server.reconnect().await;
            }
            if server.transfer_info().await.is_none_or(|i| i.is_empty()) {
                return Some((
                    false,
                    format!(
                        "无法连接{MODULE_NAME}下载器：{}",
                        name.unwrap_or_else(|| "None".to_owned())
                    ),
                ));
            }
        }
        Some((true, String::new()))
    }

    /// 巡检实例，对失活连接发起重连（Python 每十分钟调度一次）。
    pub async fn scheduler_job(&self) {
        for (name, server) in self.get_instances() {
            if server.is_inactive() {
                tracing::info!(
                    "{MODULE_NAME}下载器 {} 连接断开，尝试重连 ...",
                    name.as_deref().unwrap_or("None")
                );
                server.reconnect().await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::content_relative_paths;

    /// 官方版 `test_flat_torrent_names_map_onto_created_content_dir` 的例子：平铺季包的文件名可能不带任务目录。
    #[test]
    fn flat_names_map_onto_the_created_directory() {
        let paths = |names: &[&str], save: &str, content: &str| {
            let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
            content_relative_paths(&names, Some(save), Some(content))
        };
        let (save, content) = ("/downloads", "/downloads/Show.S01");
        let flat = Some(vec!["E05.mkv".to_owned(), "E06.mkv".to_owned()]);
        for names in [
            ["Show.S01/E05.mkv", "Show.S01/E06.mkv"],
            ["E05.mkv", "E06.mkv"],
            ["/E05.mkv", "/E06.mkv"],
        ] {
            assert_eq!(paths(&names, save, content), flat, "{names:?}");
            assert_eq!(paths(&names, "/downloads/", "/downloads/Show.S01/"), flat);
        }
        // 种子里有与任务同名的目录时，全部文件仍按同一种方式换算。
        assert_eq!(
            paths(&["E05.mkv", "Show.S01/E06.mkv"], save, content),
            Some(vec!["E05.mkv".to_owned(), "Show.S01/E06.mkv".to_owned()])
        );
        // 内容路径还在更深的临时目录里、或不在保存目录下：不猜。
        for content in ["/downloads/temp/Show.S01", "/elsewhere/Show.S01"] {
            assert_eq!(paths(&["E05.mkv"], save, content), None, "{content}");
        }
    }
}
