//! `app/modules/qbittorrent/qbittorrent.py` 的 `Qbittorrent`：连接、任务查询与管理操作的封装。
//!
//! 返回值约定照搬 Python：未连接或请求失败时返回 `false`/`None`/空列表而不是错误，只有
//! [`Qbittorrent::get_content_layout`] 会把请求错误交给调用方。

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use serde_json::{Map, Value};

use super::api::{AddResponse, ApiOptions, QbApi, TorrentsAddParams, TorrentsInfoQuery};
use super::cookie;
use super::error::ApiError;
use super::version;
use crate::config::parse_address;
use crate::pyfmt::{as_number, or_zero, py_str, truthy};
use crate::sleep::{Sleeper, TokioSleeper};

/// 临时标签清理最多确认次数。
pub const TORRENT_TAG_CLEANUP_RETRY_TIMES: usize = 10;
/// 标签清理确认之间的等待秒数。
pub const TORRENT_TAG_CLEANUP_RETRY_INTERVAL: f64 = 1.0;
/// 建连超时。
pub const DOWNLOADER_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
type CookieKey = (Value, Value, Value);

/// 读取超时。
pub const DOWNLOADER_READ_TIMEOUT: Duration = Duration::from_mins(1);

/// 已完成筛选排除的原始状态（小写）。
const NOT_COMPLETED_STATES: [&str; 12] = [
    "allocating",
    "checkingdl",
    "checkingup",
    "downloading",
    "error",
    "forceddl",
    "missingfiles",
    "metadl",
    "moving",
    "queueddl",
    "stalleddl",
    "unknown",
];

/// 字符串或字符串列表（哈希、标签参数；Python `Union[str, list[str]]`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextOrList {
    /// 单个字符串（哈希以 `|`、标签以 `,` 分隔）
    Text(String),
    /// 列表
    List(Vec<String>),
}

impl TextOrList {
    /// Python 真值（非空）。
    #[must_use]
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Text(s) => !s.is_empty(),
            Self::List(items) => !items.is_empty(),
        }
    }

    /// 转为 JSON 值（库按 `_list2string` 连接列表）。
    #[must_use]
    pub fn to_value(&self) -> Value {
        match self {
            Self::Text(s) => Value::String(s.clone()),
            Self::List(items) => Value::Array(items.iter().cloned().map(Value::String).collect()),
        }
    }

    /// 由 JSON 值构造：字符串或字符串列表（列表中的非字符串按 `str()`）。
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::String(s) => Some(Self::Text(s.clone())),
            Value::Array(items) => Some(Self::List(items.iter().map(py_str).collect())),
            _ => None,
        }
    }
}

impl From<&str> for TextOrList {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for TextOrList {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<Vec<String>> for TextOrList {
    fn from(value: Vec<String>) -> Self {
        Self::List(value)
    }
}

/// 待添加内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TorrentContent {
    /// 种子链接或磁力链接
    Url(String),
    /// 种子文件内容
    File(Vec<u8>),
}

impl TorrentContent {
    fn is_empty(&self) -> bool {
        match self {
            Self::Url(s) => s.is_empty(),
            Self::File(b) => b.is_empty(),
        }
    }
}

/// `add_torrent` 的参数。
#[derive(Debug, Clone)]
pub struct AddTorrent {
    /// 链接或种子文件
    pub content: TorrentContent,
    /// 是否以暂停状态添加（Python 默认 `False`，原值透传）
    pub is_paused: Value,
    /// 保存目录
    pub download_dir: Option<String>,
    /// 标签
    pub tag: Option<TextOrList>,
    /// 分类
    pub category: Option<String>,
    /// 站点 Cookie
    pub cookie: Option<String>,
    /// 是否忽略分类检查（`None` 为默认的 `True`）
    pub ignore_category_check: Option<Value>,
    /// 其余关键字参数（Python 名，如 `is_skip_checking`、`upload_limit`、`seedMode`），按顺序传给库
    pub kwargs: Vec<(String, Value)>,
}

impl AddTorrent {
    /// 只指定内容，其余取默认值。
    #[must_use]
    pub fn new(content: TorrentContent) -> Self {
        Self {
            content,
            is_paused: Value::Bool(false),
            download_dir: None,
            tag: None,
            category: None,
            cookie: None,
            ignore_category_check: None,
            kwargs: Vec::new(),
        }
    }
}

/// 构造客户端失败（Python 构造函数抛出的异常）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct InitError {
    /// Python 异常类名（`ValueError`、`AttributeError`、`TypeError`）
    pub class: &'static str,
    /// `str(err)`
    pub message: String,
}

/// 客户端运行依赖。
#[derive(Debug, Clone)]
pub struct ClientDeps {
    /// 等待实现
    pub sleeper: Arc<dyn Sleeper>,
    /// 是否读取代理环境变量（requests 默认读取）
    pub trust_env: bool,
}

impl Default for ClientDeps {
    fn default() -> Self {
        Self {
            sleeper: Arc::new(TokioSleeper),
            trust_env: true,
        }
    }
}

/// qBittorrent 下载器客户端。
#[derive(Debug)]
pub struct Qbittorrent {
    host: Option<Value>,
    port: Option<Value>,
    username: Value,
    password: Value,
    apikey: Option<String>,
    category: Value,
    sequentail: Value,
    force_resume: Value,
    first_last_piece: Value,
    incomplete_files_ext: bool,
    deps: ClientDeps,
    qbc: RwLock<Option<Arc<QbApi>>>,
}

fn kw<'a>(config: &'a Map<String, Value>, key: &str) -> &'a Value {
    config.get(key).unwrap_or(&Value::Null)
}

fn python_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// 按 Python 语义比较两个 JSON 值作为字典键（数值 `1 == 1.0 == True`）。
fn py_key_eq(a: &Value, b: &Value) -> bool {
    match (as_number(a), as_number(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

/// `__parse_add_torrent_response`：兼容旧版 `Ok.` 文本与 5.x 的添加结果；`added_torrent_ids` 不可迭代时
/// 为 `TypeError`（`Err` 为其说明）。
pub fn parse_add_torrent_response(response: &Value) -> Result<(bool, Vec<String>), String> {
    if !truthy(response) {
        return Ok((false, Vec::new()));
    }
    if let Value::String(text) = response {
        return Ok((text.contains("Ok"), Vec::new()));
    }
    let get = |key: &str| match response {
        Value::Object(map) => map.get(key).cloned().unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let success_count = get("success_count");
    let pending_count = get("pending_count");
    let ids = get("added_torrent_ids");
    let ids: Vec<Value> = if truthy(&ids) {
        match ids {
            Value::Array(items) => items,
            Value::String(text) => text.chars().map(|c| Value::String(c.to_string())).collect(),
            Value::Object(map) => map.keys().cloned().map(Value::String).collect(),
            other => {
                return Err(format!("'{}' object is not iterable", python_type(&other)));
            }
        }
    } else {
        Vec::new()
    };
    let ids: Vec<String> = ids.iter().filter(|id| truthy(id)).map(py_str).collect();
    if !ids.is_empty() {
        return Ok((true, ids));
    }
    if truthy(&success_count) || truthy(&pending_count) {
        return Ok((true, Vec::new()));
    }
    Ok((crate::pyfmt::py_repr(response).contains("Ok"), Vec::new()))
}

/// 关键字参数与库调用已占用的参数同名时，Python 调用抛 `TypeError`。
const RESERVED_ADD_KWARGS: [&str; 16] = [
    "urls",
    "torrent_files",
    "save_path",
    "is_paused",
    "tags",
    "use_auto_torrent_management",
    "is_sequential_download",
    "is_first_last_piece_priority",
    "cookie",
    "category",
    "content",
    "download_dir",
    "tag",
    "ignore_category_check",
    "self",
    "kwargs",
];

impl Qbittorrent {
    /// 按构造参数（下载器配置的 `config`）创建并连接。
    ///
    /// 缺少 `host` 时保持未连接；`host` 中的端口无法转成整数时为 `ValueError`。连接或认证失败只记录日志，
    /// 客户端保持未连接，可用 [`Self::reconnect`] 重试。
    pub async fn new(config: &Map<String, Value>, deps: ClientDeps) -> Result<Self, InitError> {
        let host_value = kw(config, "host");
        let port_value = kw(config, "port");
        let (host, port) = if truthy(host_value) && truthy(port_value) {
            (Some(host_value.clone()), Some(port_value.clone()))
        } else if truthy(host_value) {
            let Value::String(text) = host_value else {
                return Err(InitError {
                    class: "AttributeError",
                    message: format!(
                        "'{}' object has no attribute 'rstrip'",
                        python_type(host_value)
                    ),
                });
            };
            let (host, port) = parse_address(text, true).map_err(|e| InitError {
                class: "ValueError",
                message: e.0,
            })?;
            (
                host.map(Value::String),
                port.map(|p| {
                    i64::try_from(p).map_or_else(|_| Value::String(p.to_string()), Value::from)
                }),
            )
        } else {
            tracing::error!("Qbittorrent配置不完整！");
            (None, None)
        };
        let apikey = config
            .get("apikey")
            .filter(|v| truthy(v))
            .map(py_str)
            .map(|s| mp_config::py_strip(&s).to_owned())
            .filter(|s| !s.is_empty());
        let client = Self {
            host,
            port,
            username: kw(config, "username").clone(),
            password: kw(config, "password").clone(),
            apikey,
            category: config
                .get("category")
                .cloned()
                .unwrap_or(Value::Bool(false)),
            sequentail: config
                .get("sequentail")
                .cloned()
                .unwrap_or(Value::Bool(false)),
            force_resume: config
                .get("force_resume")
                .cloned()
                .unwrap_or(Value::Bool(false)),
            first_last_piece: config
                .get("first_last_piece")
                .cloned()
                .unwrap_or(Value::Bool(false)),
            incomplete_files_ext: config.get("incomplete_files_ext").is_none_or(truthy),
            deps,
            qbc: RwLock::new(None),
        };
        if client.host.is_some() {
            let qbc = client.login().await;
            client.set_qbc(qbc);
        }
        Ok(client)
    }

    fn qbc(&self) -> Option<Arc<QbApi>> {
        self.qbc
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_qbc(&self, qbc: Option<Arc<QbApi>>) {
        *self.qbc.write().unwrap_or_else(PoisonError::into_inner) = qbc;
    }

    fn has_address(&self) -> bool {
        self.host.as_ref().is_some_and(truthy) && self.port.as_ref().is_some_and(truthy)
    }

    fn address_text(&self) -> String {
        format!(
            "{}:{}",
            self.host.as_ref().map_or_else(|| "None".to_owned(), py_str),
            self.port.as_ref().map_or_else(|| "None".to_owned(), py_str)
        )
    }

    /// 是否已连接。
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.qbc().is_some()
    }

    /// 底层 Web API 客户端（已连接时）。
    #[must_use]
    pub fn api(&self) -> Option<Arc<QbApi>> {
        self.qbc()
    }

    /// 连接配置存在但客户端未建立时为 `true`；缺少配置时为 `false`。
    #[must_use]
    pub fn is_inactive(&self) -> bool {
        if !self.has_address() {
            return false;
        }
        self.qbc().is_none()
    }

    /// 按当前连接配置重建客户端；失败时保持未连接。
    pub async fn reconnect(&self) {
        let qbc = self.login().await;
        self.set_qbc(qbc);
    }

    /// `__login_qbittorrent`。
    async fn login(&self) -> Option<Arc<QbApi>> {
        if !self.has_address() {
            return None;
        }
        tracing::info!("正在连接 qbittorrent：{}", self.address_text());
        let (Some(Value::String(host)), Some(port)) = (&self.host, &self.port) else {
            // 非字符串主机在库构造地址时出错（Python AttributeError，按连接失败处理）
            tracing::error!("qbittorrent 连接出错：主机地址不是字符串");
            return None;
        };
        let text_or_empty = |v: &Value| if truthy(v) { py_str(v) } else { String::new() };
        let mut extra_headers = Vec::new();
        if let Some(apikey) = &self.apikey {
            extra_headers.push(("Authorization".to_owned(), format!("Bearer {apikey}")));
        }
        let qbt = Arc::new(QbApi::new(ApiOptions {
            host: host.clone(),
            port: Some(py_str(port)),
            username: text_or_empty(&self.username),
            password: text_or_empty(&self.password),
            extra_headers,
            force_scheme_from_host: true,
            connect_timeout: DOWNLOADER_CONNECT_TIMEOUT,
            read_timeout: DOWNLOADER_READ_TIMEOUT,
            trust_env: self.deps.trust_env,
        }));
        let result = if self.apikey.is_some() {
            qbt.app_version().await.map(|_| ())
        } else {
            qbt.auth_log_in().await
        };
        if let Err(err) = result {
            if err.is_auth_failure() {
                let hint = if self.apikey.is_some() {
                    "请检查 API Key 是否正确"
                } else {
                    "请检查用户名和密码是否正确"
                };
                let message = err.to_string();
                tracing::error!(
                    "qbittorrent 登录失败：{}",
                    if message.trim().is_empty() {
                        hint
                    } else {
                        &message
                    }
                );
            } else {
                tracing::error!("qbittorrent 登录失败：{err}");
            }
            return None;
        }
        Self::sync_incomplete_file_suffix(&qbt, self.incomplete_files_ext).await;
        Some(qbt)
    }

    /// 同步未完成文件后缀开关；偏好已是目标值时不写入，失败只记录日志。
    async fn sync_incomplete_file_suffix(qbt: &QbApi, enabled: bool) {
        let result: Result<(), ApiError> = async {
            let preferences = qbt.app_preferences().await?;
            if matches!(preferences.get("incomplete_files_ext"), Some(Value::Bool(b)) if *b == enabled)
            {
                return Ok(());
            }
            let mut prefs = Map::new();
            prefs.insert("incomplete_files_ext".to_owned(), Value::Bool(enabled));
            qbt.app_set_preferences(&Value::Object(prefs)).await?;
            tracing::info!(
                "已{} qbittorrent 未完成文件追加 .!qB 后缀",
                if enabled { "开启" } else { "关闭" }
            );
            Ok(())
        }
        .await;
        if let Err(err) = result {
            tracing::warn!("同步 qbittorrent 未完成文件后缀失败：{err}");
        }
    }

    /// 查询任务并按哈希和标签筛选；未连接或失败时为（空, `true`）。
    pub async fn get_torrents(
        &self,
        ids: Option<&TextOrList>,
        status: Option<&str>,
        tags: Option<&TextOrList>,
    ) -> (Vec<Value>, bool) {
        let Some(qbc) = self.qbc() else {
            return (Vec::new(), true);
        };
        let query = TorrentsInfoQuery {
            status_filter: status.map(str::to_owned),
            torrent_hashes: ids.map_or(Value::Null, TextOrList::to_value),
            ..TorrentsInfoQuery::default()
        };
        let torrents = match qbc.torrents_info(&query).await {
            Ok(torrents) => torrents,
            Err(err) => {
                tracing::error!("获取种子列表出错：{err}");
                return (Vec::new(), true);
            }
        };
        let Some(tags) = tags.filter(|t| t.is_truthy()) else {
            return (torrents, false);
        };
        let wanted: Vec<String> = match tags {
            TextOrList::List(items) => items.clone(),
            TextOrList::Text(text) => text
                .split(',')
                .map(mp_config::py_strip)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .collect(),
        };
        let mut results = Vec::new();
        for torrent in torrents {
            let Some(Value::String(torrent_tags)) = torrent.get("tags") else {
                tracing::error!("获取种子列表出错：任务缺少标签字段");
                return (Vec::new(), true);
            };
            let torrent_tags: Vec<&str> =
                torrent_tags.split(',').map(mp_config::py_strip).collect();
            if wanted.iter().all(|t| torrent_tags.contains(&t.as_str())) {
                results.push(torrent);
            }
        }
        (results, false)
    }

    /// 已完成任务：进度完整、剩余为零且不在校验/移动/错误等状态；未连接或失败为 `None`。
    pub async fn get_completed_torrents(
        &self,
        ids: Option<&TextOrList>,
        tags: Option<&TextOrList>,
    ) -> Option<Vec<Value>> {
        self.qbc()?;
        let (torrents, error) = self.get_torrents(ids, Some("completed"), tags).await;
        if error {
            return None;
        }
        Some(
            torrents
                .into_iter()
                .filter(|torrent| {
                    let state_value = torrent.get("state").filter(|v| truthy(v));
                    let state = state_value
                        .map(py_str)
                        .map(|s| mp_config::py_strip(&s).to_lowercase())
                        .unwrap_or_default();
                    let progress = or_zero(torrent.get("progress"));
                    let amount_left = or_zero(torrent.get("amount_left"));
                    matches!((progress, amount_left), (Some(p), Some(a)) if p >= 1.0 && a <= 0.0)
                        && !NOT_COMPLETED_STATES.contains(&state.as_str())
                })
                .collect(),
        )
    }

    /// 下载中或等待下载的任务；未连接或失败为 `None`。
    pub async fn get_downloading_torrents(
        &self,
        ids: Option<&TextOrList>,
        tags: Option<&TextOrList>,
    ) -> Option<Vec<Value>> {
        self.qbc()?;
        let (torrents, error) = self.get_torrents(ids, Some("downloading"), tags).await;
        (!error).then_some(torrents)
    }

    /// 从任务移除标签并删除全局标签定义；给定哈希时最多确认 10 次（间隔 1 秒）标签已移除。
    pub async fn delete_torrents_tag(&self, ids: Option<&TextOrList>, tag: &TextOrList) -> bool {
        let Some(qbc) = self.qbc() else {
            return false;
        };
        let result: Result<bool, ApiError> = async {
            if let Some(ids) = ids.filter(|i| i.is_truthy()) {
                let expected_hashes: Vec<String> = match ids {
                    TextOrList::Text(text) => text
                        .split('|')
                        .map(mp_config::py_strip)
                        .filter(|h| !h.is_empty())
                        .map(str::to_lowercase)
                        .collect(),
                    TextOrList::List(items) => items
                        .iter()
                        .filter(|h| !h.is_empty())
                        .map(|h| mp_config::py_strip(h).to_lowercase())
                        .collect(),
                };
                let expected_tags: Vec<String> = match tag {
                    TextOrList::Text(text) => text
                        .split(',')
                        .map(mp_config::py_strip)
                        .filter(|t| !t.is_empty())
                        .map(str::to_owned)
                        .collect(),
                    TextOrList::List(items) => items
                        .iter()
                        .filter(|t| !t.is_empty())
                        .map(|t| mp_config::py_strip(t).to_owned())
                        .collect(),
                };
                let ids_value = ids.to_value();
                let tag_value = tag.to_value();
                let mut confirmed = false;
                for attempt in 0..TORRENT_TAG_CLEANUP_RETRY_TIMES {
                    qbc.torrents_remove_tags(&ids_value, &tag_value).await?;
                    let torrents = qbc
                        .torrents_info(&TorrentsInfoQuery {
                            torrent_hashes: ids_value.clone(),
                            ..TorrentsInfoQuery::default()
                        })
                        .await?;
                    let mut visible = Vec::new();
                    let mut tags_removed = true;
                    for torrent in &torrents {
                        let Value::Object(map) = torrent else {
                            return Err(ApiError::Parse("任务不是对象".to_owned()));
                        };
                        let hash = map
                            .get("hash")
                            .filter(|v| truthy(v))
                            .map(py_str)
                            .unwrap_or_default();
                        visible.push(mp_config::py_strip(&hash).to_lowercase());
                        let tags = map
                            .get("tags")
                            .filter(|v| truthy(v))
                            .map(py_str)
                            .unwrap_or_default();
                        if tags
                            .split(',')
                            .map(mp_config::py_strip)
                            .filter(|t| !t.is_empty())
                            .any(|t| expected_tags.iter().any(|e| e == t))
                        {
                            tags_removed = false;
                        }
                    }
                    if expected_hashes.iter().all(|h| visible.contains(h)) && tags_removed {
                        confirmed = true;
                        break;
                    }
                    if attempt < TORRENT_TAG_CLEANUP_RETRY_TIMES - 1 {
                        self.deps
                            .sleeper
                            .sleep(TORRENT_TAG_CLEANUP_RETRY_INTERVAL)
                            .await;
                    }
                }
                if !confirmed {
                    qbc.torrents_delete_tags(&tag_value).await?;
                    tracing::warn!(
                        "种子 {} 的临时Tag未能在重试期限内确认删除：{}",
                        py_str(&ids_value),
                        py_str(&tag_value)
                    );
                    return Ok(false);
                }
            }
            qbc.torrents_delete_tags(&tag.to_value()).await?;
            Ok(true)
        }
        .await;
        result.unwrap_or_else(|err| {
            tracing::error!("删除种子Tag出错：{err}");
            false
        })
    }

    /// 从任务移除标签，保留全局标签定义。
    pub async fn remove_torrents_tag(&self, ids: &TextOrList, tag: &TextOrList) -> bool {
        let Some(qbc) = self.qbc() else {
            return false;
        };
        match qbc
            .torrents_remove_tags(&ids.to_value(), &tag.to_value())
            .await
        {
            Ok(()) => true,
            Err(err) => {
                tracing::error!("移除种子Tag出错：{err}");
                false
            }
        }
    }

    /// 向任务追加标签。
    pub async fn set_torrents_tag(&self, ids: &TextOrList, tags: &[String]) -> bool {
        let Some(qbc) = self.qbc() else {
            return false;
        };
        let tags = Value::Array(tags.iter().cloned().map(Value::String).collect());
        match qbc.torrents_add_tags(&ids.to_value(), &tags).await {
            Ok(()) => true,
            Err(err) => {
                tracing::error!("设置种子Tag出错：{err}");
                false
            }
        }
    }

    /// 构造时的强制启动配置原值。
    #[must_use]
    pub fn is_force_resume(&self) -> &Value {
        &self.force_resume
    }

    /// 强制启动任务；未开启强制启动时为 `false`。
    pub async fn torrents_set_force_start(&self, ids: &TextOrList) -> bool {
        let Some(qbc) = self.qbc() else {
            return false;
        };
        if !truthy(&self.force_resume) {
            return false;
        }
        match qbc.torrents_set_force_start(&ids.to_value(), true).await {
            Ok(()) => true,
            Err(err) => {
                tracing::error!("设置强制作种出错：{err}");
                false
            }
        }
    }

    /// 按标签查找刚添加任务的哈希：最多查询 9 次，每次前等待 3 秒；找到后清理临时标签，
    /// 找不到时仍删除全局临时标签。
    pub async fn get_torrent_id_by_tag(
        &self,
        tags: &TextOrList,
        status: Option<&str>,
    ) -> Option<String> {
        let mut torrent_id = None;
        for _ in 1..10 {
            self.deps.sleeper.sleep(3.0).await;
            let (torrents, _) = self.get_torrents(None, status, Some(tags)).await;
            torrent_id = torrents
                .first()
                .and_then(|t| t.get("hash"))
                .filter(|h| !h.is_null())
                .map(py_str);
            if let Some(id) = &torrent_id {
                self.delete_torrents_tag(Some(&TextOrList::Text(id.clone())), tags)
                    .await;
                break;
            }
        }
        if torrent_id.is_none() {
            self.delete_torrents_tag(None, tags).await;
        }
        torrent_id
    }

    /// 检查 Web API 是否支持 Cookie 管理（2.11.3 起），查询失败按不支持处理。
    async fn supports_cookie_api(&self, qbc: &QbApi) -> bool {
        match qbc.app_web_api_version().await {
            Ok(version) => version::at_least(&version, "2.11.3").unwrap_or(false),
            Err(err) => {
                tracing::warn!("获取 qbittorrent Web API 版本失败，跳过 Cookie API 兼容：{err}");
                false
            }
        }
    }

    /// 合并已有 Cookie 与站点 Cookie（按域、路径、名称去重）后写回下载器。
    async fn sync_download_cookies(&self, qbc: &QbApi, url: &str, cookie_header: &str) -> bool {
        if url.is_empty() || cookie_header.is_empty() || !self.supports_cookie_api(qbc).await {
            return false;
        }
        let result: Result<bool, String> = async {
            let site_cookies =
                cookie::build_site_cookies(url, cookie_header).map_err(|e| e.to_string())?;
            if site_cookies.is_empty() {
                return Ok(false);
            }
            let mut merged: Vec<(CookieKey, Map<String, Value>)> = Vec::new();
            let mut put = |key: (Value, Value, Value), cookie: Map<String, Value>| {
                let found = merged.iter_mut().find(|(k, _)| {
                    py_key_eq(&k.0, &key.0) && py_key_eq(&k.1, &key.1) && py_key_eq(&k.2, &key.2)
                });
                match found {
                    Some(slot) => slot.1 = cookie,
                    None => merged.push((key, cookie)),
                }
            };
            let existing = qbc
                .app_cookies()
                .await
                .map_err(|e| e.to_string())?
                .unwrap_or_default();
            for item in &existing {
                let normalized = cookie::normalize_cookie(item);
                if let Some(key) = cookie::cookie_key(&normalized) {
                    put(key, normalized);
                }
            }
            for item in site_cookies {
                let Value::Object(map) = item else { continue };
                if let Some(key) = cookie::cookie_key(&map) {
                    put(key, map);
                }
            }
            let cookies: Vec<Value> = merged.into_iter().map(|(_, c)| Value::Object(c)).collect();
            qbc.app_set_cookies(&cookies)
                .await
                .map_err(|e| e.to_string())?;
            Ok(true)
        }
        .await;
        result.unwrap_or_else(|err| {
            tracing::error!("同步下载Cookie出错：{err}");
            false
        })
    }

    /// 添加任务，返回是否成功与响应中的任务标识（旧版成功响应没有标识）。
    pub async fn add_torrent(&self, request: AddTorrent) -> (bool, Vec<String>) {
        let Some(qbc) = self.qbc() else {
            return (false, Vec::new());
        };
        if request.content.is_empty() {
            return (false, Vec::new());
        }
        let (urls, torrent_files) = match &request.content {
            TorrentContent::Url(url) => (Some(url.clone()), Vec::new()),
            TorrentContent::File(bytes) => (None, vec![bytes.clone()]),
        };
        let save_path = request.download_dir.clone().filter(|d| !d.is_empty());
        let tags = request.tag.clone().filter(TextOrList::is_truthy);
        let mut category = request.category.clone();
        let ignore_category_check = request.ignore_category_check.as_ref().is_none_or(truthy);
        let is_auto = if ignore_category_check {
            self.category.clone()
        } else if category.as_deref().is_some_and(|c| !c.is_empty()) && truthy(&self.category) {
            Value::Bool(true)
        } else {
            category = None;
            Value::Bool(false)
        };
        let mut kwargs = request.kwargs.clone();
        if let Some(skip) = kwargs
            .iter()
            .find(|(k, _)| k == "is_skip_checking")
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_null())
            && !kwargs.iter().any(|(k, _)| k == "seedMode")
        {
            kwargs.push(("seedMode".to_owned(), skip));
        }
        let mut cookie_to_use = request.cookie.clone();
        if let (Some(url), Some(cookie)) = (&urls, &request.cookie)
            && !url.is_empty()
            && !cookie.is_empty()
            && !url.starts_with("magnet:")
            && self.sync_download_cookies(&qbc, url, cookie).await
        {
            cookie_to_use = None;
        }
        if let Some((name, _)) = kwargs
            .iter()
            .find(|(k, _)| RESERVED_ADD_KWARGS.contains(&k.as_str()))
        {
            tracing::error!(
                "添加种子出错：torrents_add() got multiple values for keyword argument '{name}'"
            );
            return (false, Vec::new());
        }
        let opt = |v: Option<String>| v.map_or(Value::Null, Value::String);
        let mut params = TorrentsAddParams {
            urls: opt(urls),
            torrent_files,
            save_path: opt(save_path),
            is_paused: request.is_paused.clone(),
            tags: tags.map_or(Value::Null, |t| t.to_value()),
            use_auto_torrent_management: is_auto,
            is_sequential_download: self.sequentail.clone(),
            is_first_last_piece_priority: self.first_last_piece.clone(),
            cookie: opt(cookie_to_use),
            category: opt(category),
            ..TorrentsAddParams::default()
        };
        for (name, value) in kwargs {
            if !params.set_named(&name, value.clone()) {
                params.extra.push((name, value));
            }
        }
        let response = match qbc.torrents_add(&params).await {
            Ok(response) => response,
            Err(err) => {
                tracing::error!("添加种子出错：{err}");
                return (false, Vec::new());
            }
        };
        let value = match &response {
            AddResponse::Text(text) => Value::String(text.clone()),
            AddResponse::Metadata(map) => Value::Object(map.clone()),
        };
        parse_add_torrent_response(&value).unwrap_or_else(|err| {
            tracing::error!("添加种子出错：{err}");
            (false, Vec::new())
        })
    }

    async fn command(
        &self,
        action: &str,
        f: impl AsyncFnOnce(Arc<QbApi>) -> Result<(), ApiError>,
    ) -> bool {
        let Some(qbc) = self.qbc() else {
            return false;
        };
        match f(qbc).await {
            Ok(()) => true,
            Err(err) => {
                tracing::error!("{action}出错：{err}");
                false
            }
        }
    }

    /// 启动任务（Web API 2.11.0 起为 `start`，之前为 `resume`）。
    pub async fn start_torrents(&self, ids: &TextOrList) -> bool {
        let ids = ids.to_value();
        self.command("启动种子", async |qbc| qbc.torrents_start(&ids).await)
            .await
    }

    /// 暂停任务（Web API 2.11.0 起为 `stop`，之前为 `pause`）。
    pub async fn stop_torrents(&self, ids: &TextOrList) -> bool {
        let ids = ids.to_value();
        self.command("暂停种子", async |qbc| qbc.torrents_stop(&ids).await)
            .await
    }

    /// 删除任务，按选项删除文件；哈希为空时为 `false`。
    pub async fn delete_torrents(&self, delete_file: Option<bool>, ids: &TextOrList) -> bool {
        if self.qbc().is_none() || !ids.is_truthy() {
            return false;
        }
        let ids = ids.to_value();
        self.command("删除种子", async |qbc| {
            qbc.torrents_delete(&ids, delete_file.unwrap_or(false))
                .await
        })
        .await
    }

    /// 读取文件清单：最多查询 `max(retry, 1)` 次，间隔 `interval` 秒；全部失败或为空时为 `None`。
    pub async fn get_files(&self, tid: &str, retry: i64, interval: f64) -> Option<Vec<Value>> {
        let qbc = self.qbc()?;
        let retry_times = retry.max(1);
        let mut last_error = None;
        for index in 0..retry_times {
            match qbc.torrents_files(tid).await {
                Ok(files) if !files.is_empty() => return Some(files),
                Ok(_) => {}
                Err(err) => last_error = Some(err),
            }
            if index < retry_times - 1 && interval != 0.0 {
                self.deps.sleeper.sleep(interval).await;
            }
        }
        if let Some(err) = last_error {
            tracing::error!("获取种子文件列表出错：{err}");
        }
        None
    }

    /// 按客户端注入的计时器等待若干秒。
    pub(crate) async fn sleep(&self, seconds: f64) {
        self.deps.sleeper.sleep(seconds).await;
    }

    /// 设置文件优先级；哈希或文件 ID 为空时为 `false`。
    pub async fn set_files(
        &self,
        torrent_hash: &Value,
        file_ids: &Value,
        priority: &Value,
    ) -> bool {
        if self.qbc().is_none() || !truthy(torrent_hash) || !truthy(file_ids) {
            return false;
        }
        self.command("设置种子文件状态", async |qbc| {
            qbc.torrents_file_priority(torrent_hash, file_ids, priority)
                .await
        })
        .await
    }

    /// 当前传输速度和累计传输量；未连接或失败为 `None`。
    pub async fn transfer_info(&self) -> Option<Map<String, Value>> {
        let qbc = self.qbc()?;
        match qbc.transfer_info().await {
            Ok(info) => Some(info),
            Err(err) => {
                tracing::error!("获取传输信息出错：{err}");
                None
            }
        }
    }

    /// 设置全局下载、上传限速（KB/s，0 或 `None` 为不限速），先上传后下载。
    pub async fn set_speed_limit(
        &self,
        download_limit: Option<f64>,
        upload_limit: Option<f64>,
    ) -> bool {
        let download = py_int(download_limit.unwrap_or(0.0) * 1024.0);
        let upload = py_int(upload_limit.unwrap_or(0.0) * 1024.0);
        self.command("设置速度限制", async |qbc| {
            qbc.transfer_set_upload_limit(&upload).await?;
            qbc.transfer_set_download_limit(&download).await
        })
        .await
    }

    /// 读取全局（下载, 上传）限速（KB/s）；读取失败的项保留 0，未连接为 `None`。
    pub async fn get_speed_limit(&self) -> Option<(f64, f64)> {
        let qbc = self.qbc()?;
        let mut download = 0_i128;
        let mut upload = 0_i128;
        let result: Result<(), ApiError> = async {
            download = qbc.transfer_download_limit().await?;
            upload = qbc.transfer_upload_limit().await?;
            Ok(())
        }
        .await;
        if let Err(err) = result {
            tracing::error!("获取速度限制出错：{err}");
        }
        #[allow(clippy::cast_precision_loss)]
        Some((download as f64 / 1024.0, upload as f64 / 1024.0))
    }

    /// 重新校验任务。
    pub async fn recheck_torrents(&self, ids: &TextOrList) -> bool {
        let ids = ids.to_value();
        self.command("重新校验种子", async |qbc| {
            qbc.torrents_recheck(&ids).await
        })
        .await
    }

    /// 修改单个任务的限速（KB/s）与做种策略；逐项发送，失败不回滚。仅修改做种时间时分享率发送 -2。
    pub async fn change_torrent(
        &self,
        hash_string: &str,
        upload_limit: Option<f64>,
        download_limit: Option<f64>,
        ratio_limit: Option<f64>,
        seeding_time_limit: Option<i64>,
    ) -> bool {
        if self.qbc().is_none() || hash_string.is_empty() {
            return false;
        }
        let hashes = Value::String(hash_string.to_owned());
        self.command("设置种子属性", async |qbc| {
            if let Some(limit) = upload_limit {
                qbc.torrents_set_upload_limit(&hashes, &py_int(limit * 1024.0))
                    .await?;
            }
            if let Some(limit) = download_limit {
                qbc.torrents_set_download_limit(&hashes, &py_int(limit * 1024.0))
                    .await?;
            }
            if let Some(ratio) = ratio_limit {
                let seeding = seeding_time_limit.filter(|s| *s != 0).unwrap_or(-1);
                qbc.torrents_set_share_limits(
                    &hashes,
                    &Value::from(crate::pyfmt::py_round(ratio, 2)),
                    &Value::from(seeding),
                    &Value::from(-1),
                )
                .await?;
            } else if let Some(seeding) = seeding_time_limit {
                qbc.torrents_set_share_limits(
                    &hashes,
                    &Value::from(-2),
                    &Value::from(seeding),
                    &Value::from(-1),
                )
                .await?;
            }
            Ok(())
        })
        .await
    }

    /// 修改保存目录；哈希或目录为空时为 `false`。
    pub async fn set_torrent_location(&self, hash_string: &str, location: &str) -> bool {
        if self.qbc().is_none() || hash_string.is_empty() || location.is_empty() {
            return false;
        }
        let hashes = Value::String(hash_string.to_owned());
        self.command("设置种子保存目录", async |qbc| {
            qbc.torrents_set_location(&hashes, location).await
        })
        .await
    }

    /// 修改分类（`None` 发送空分类）。
    pub async fn set_torrent_category(&self, hash_string: &str, category: Option<&str>) -> bool {
        if self.qbc().is_none() || hash_string.is_empty() {
            return false;
        }
        let hashes = Value::String(hash_string.to_owned());
        let category = category.unwrap_or_default();
        self.command("设置种子分类", async |qbc| {
            qbc.torrents_set_category(&hashes, category).await
        })
        .await
    }

    /// 追加 Tracker。
    pub async fn update_tracker(&self, hash_string: &str, tracker_list: &[String]) -> bool {
        let urls = Value::Array(tracker_list.iter().cloned().map(Value::String).collect());
        self.command("修改tracker", async |qbc| {
            qbc.torrents_add_trackers(hash_string, &urls).await
        })
        .await
    }

    /// Tracker 地址列表（跳过空地址）；未连接、哈希为空或失败为 `None`。
    pub async fn get_trackers(&self, hash_string: &str) -> Option<Vec<String>> {
        let qbc = self.qbc()?;
        if hash_string.is_empty() {
            return None;
        }
        let trackers = match qbc.torrents_trackers(hash_string).await {
            Ok(trackers) => trackers,
            Err(err) => {
                tracing::error!("获取tracker出错：{err}");
                return None;
            }
        };
        let mut urls = Vec::new();
        for tracker in &trackers {
            let Value::Object(map) = tracker else {
                tracing::error!("获取tracker出错：Tracker 项不是对象");
                return None;
            };
            if let Some(url) = map.get("url").filter(|u| truthy(u)) {
                urls.push(py_str(url));
            }
        }
        Some(urls)
    }

    /// 全局内容布局（缺省 `Original`）；未连接为 `Ok(None)`，请求失败返回错误（Python 不捕获）。
    pub async fn get_content_layout(&self) -> Result<Option<Value>, ApiError> {
        let Some(qbc) = self.qbc() else {
            return Ok(None);
        };
        let preferences = qbc.app_preferences().await?;
        Ok(Some(
            preferences
                .get("torrent_content_layout")
                .cloned()
                .unwrap_or_else(|| Value::String("Original".to_owned())),
        ))
    }
}

/// Python `int(x)`（向零截断）。
fn py_int(value: f64) -> Value {
    #[allow(clippy::cast_possible_truncation)]
    Value::from(value.trunc() as i64)
}
