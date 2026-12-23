//! Emby 客户端（`app/modules/emby/emby.py` 的 `Emby`）。
//!
//! 每个方法对应 Python 同名方法：请求的地址、参数、请求头和顺序相同；Python 在 `try` 内吞掉的异常
//! 在这里同样记录日志后返回同样的缺省值，Python 让其向上传播的异常在这里以 [`PyErr`] 返回。

use std::collections::VecDeque;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use mp_http::Response;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::convert::{
    ITEMS_PAGE_SIZE, episode_numbers, format_emby_item, latest_watch_state, query_params,
};
use crate::config::standardize_base_url;
use crate::http::{Headers, Params, Request, json as res_json, ok};
use crate::identity::{from_provider_ids, is_compatible};
use crate::model::{
    MediaServerField, MediaServerItem, MediaServerLibrary, MediaServerPlayItem,
    MediaServerQueryOptions, MediaSource, MediaType, RefreshMediaItem, SeasonEpisodes, Statistic,
    StrOrInt, StrOrList,
};
use crate::pyval::{
    PyErr, PyResult, empty_dict, get, get_or, lax_float, lax_int, lax_str, lax_str_list, or_empty,
    py_contains, py_eq, py_int, py_iter, py_len, py_str, subscript, truthy, type_name,
};

/// 构造客户端时的 Python 类全名（出现在参数错误说明里）。
const CLASS_PATH: &str = "app.modules.emby.emby.Emby()";
/// 普通查询所用的条目字段。
const ITEM_FIELDS: &str = "ProviderIds,OriginalTitle,ProductionYear,Path,UserDataPlayCount,UserDataLastPlayedDate,ParentId";

/// 客户端初始化错误（Python 构造函数抛出的异常）。
pub type InitError = PyErr;

/// 客户端运行依赖。
#[derive(Debug, Clone)]
pub struct ClientDeps {
    /// 是否读取代理环境变量（requests 默认读取）
    pub trust_env: bool,
}

impl Default for ClientDeps {
    fn default() -> Self {
        Self { trust_env: true }
    }
}

/// 可变连接状态（`user`、`folders`、`serverid` 属性）。
#[derive(Debug, Clone, Default)]
struct State {
    /// 查询用户 ID（文本或整数；`None` 为 `Value::Null`）
    user: Value,
    /// 媒体库目录；`None` 表示配置不完整时属性不存在
    folders: Option<Vec<Value>>,
    /// 服务器 ID
    serverid: Option<String>,
}

/// Emby 媒体服务器客户端。
#[derive(Debug)]
pub struct Emby {
    host: Option<String>,
    playhost: Option<String>,
    apikey: Option<String>,
    username: Value,
    sync_libraries: Vec<String>,
    deps: ClientDeps,
    state: RwLock<State>,
}

/// `_user_id`：用户 ID 只接受文本或整数（含 `bool`）。
fn user_id(value: &Value) -> PyResult<Option<Value>> {
    match value {
        Value::Null => Ok(None),
        Value::String(_) | Value::Bool(_) => Ok(Some(value.clone())),
        Value::Number(n) if !n.is_f64() => Ok(Some(value.clone())),
        _ => Err(PyErr::type_error("Emby 用户标识格式错误")),
    }
}

/// `_optional_text`：只接受文本或 `None`。
fn optional_text(value: &Value) -> PyResult<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(PyErr::type_error("Emby 文本字段格式错误")),
    }
}

/// `MediaServerQueryError`（`read_emby_query_items` 抛出）。
fn query_error(message: impl Into<String>) -> PyErr {
    PyErr::new("MediaServerQueryError", message)
}

/// `read_emby_query_items`：存在性查询的条目列表，区分成功的空列表与无法确认的响应。
fn read_query_items(response: Option<&Response>) -> PyResult<Vec<Value>> {
    let Some(response) = response else {
        return Err(query_error("媒体库查询失败：未收到响应"));
    };
    let status = response.status().as_u16();
    if status != 200 {
        return Err(query_error(format!("媒体库查询失败：HTTP {status}")));
    }
    let payload = res_json(response)?;
    match get(&payload, "Items")? {
        Value::Array(items) if items.iter().all(Value::is_object) => Ok(items.clone()),
        _ => Err(query_error("媒体库查询失败：条目列表格式无效")),
    }
}

/// `PurePosixPath`：锚点与去掉空段和 `.` 的各段。
fn posix_parts(path: &str) -> (&'static str, Vec<&str>) {
    let anchor = if path.starts_with("//") && !path.starts_with("///") {
        "//"
    } else if path.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts = path
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    (anchor, parts)
}

/// `PurePosixPath.is_relative_to`。
fn is_relative_to(path: &str, other: &str) -> bool {
    let (anchor, parts) = posix_parts(path);
    let (other_anchor, other_parts) = posix_parts(other);
    anchor == other_anchor && parts.starts_with(&other_parts)
}

/// `str.startswith(folder)`：前缀须为文本。
fn starts_with(text: &str, folder: &Value) -> PyResult<bool> {
    match folder {
        Value::String(prefix) => Ok(text.starts_with(prefix.as_str())),
        other => Err(PyErr::type_error(format!(
            "startswith first arg must be str or a tuple of str, not {}",
            type_name(other)
        ))),
    }
}

/// 剧集季号作为字典键：整数（含 `bool` 与整值浮点）；不可哈希时抛 `TypeError`。
fn season_key(value: &Value) -> PyResult<Option<i64>> {
    match value {
        Value::Bool(b) => Ok(Some(i64::from(*b))),
        Value::Number(n) => Ok(n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|f| f.fract() == 0.0 && f.abs() < 9.2e18)
                .map(|f| {
                    #[allow(clippy::cast_possible_truncation)]
                    let i = f as i64;
                    i
                })
        })),
        Value::Array(_) | Value::Object(_) => Err(PyErr::type_error(format!(
            "unhashable type: '{}'",
            type_name(value)
        ))),
        _ => Ok(None),
    }
}

impl Emby {
    /// `Emby(**config, sync_libraries=...)`：保存配置并查询用户、媒体库目录与服务器 ID。
    ///
    /// `superuser` 为运行时设置 `SUPERUSER`，配置未指定用户名时用于匹配查询用户。
    ///
    /// # Errors
    ///
    /// 与 Python 构造函数抛出的异常一致：配置为 `None`、配置里含 `sync_libraries`、地址不是文本。
    pub async fn new(
        config: Option<&Map<String, Value>>,
        sync_libraries: Option<Vec<String>>,
        superuser: Option<String>,
        deps: ClientDeps,
    ) -> Result<Self, InitError> {
        let Some(config) = config else {
            return Err(PyErr::type_error(format!(
                "{CLASS_PATH} argument after ** must be a mapping, not NoneType"
            )));
        };
        if config.contains_key("sync_libraries") {
            return Err(PyErr::type_error(format!(
                "{CLASS_PATH} got multiple values for keyword argument 'sync_libraries'"
            )));
        }
        let value = |key: &str| config.get(key).cloned().unwrap_or(Value::Null);
        let (host, apikey, play_host, username) = (
            value("host"),
            value("apikey"),
            value("play_host"),
            value("username"),
        );
        let mut client = Self {
            host: None,
            playhost: None,
            apikey: None,
            username: Value::Null,
            sync_libraries: Vec::new(),
            deps,
            state: RwLock::new(State::default()),
        };
        if !truthy(&host) || !truthy(&apikey) {
            tracing::error!("Emby服务器配置不完整！");
            return Ok(client);
        }
        let base_url = |value: &Value| match value {
            Value::String(s) => Ok(standardize_base_url(s)),
            other => Err(PyErr::new(
                "AttributeError",
                format!("'{}' object has no attribute 'endswith'", type_name(other)),
            )),
        };
        client.host = Some(base_url(&host)?);
        client.playhost = if truthy(&play_host) {
            Some(base_url(&play_host)?)
        } else {
            None
        };
        client.apikey = Some(py_str(&apikey));
        client.username = username.clone();
        let lookup = if truthy(&username) {
            username
        } else {
            superuser.map_or(Value::Null, Value::String)
        };
        let user = client.find_user(&lookup).await.unwrap_or(Value::Null);
        client.write(|s| s.user = user);
        let folders = client.get_emby_folders().await;
        client.write(|s| s.folders = Some(folders));
        let serverid = client.get_server_id().await;
        client.write(|s| s.serverid = serverid);
        client.sync_libraries = sync_libraries.unwrap_or_default();
        Ok(client)
    }

    fn read<T>(&self, f: impl FnOnce(&State) -> T) -> T {
        f(&self.state.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn write(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.write().unwrap_or_else(PoisonError::into_inner));
    }

    /// 当前查询用户 ID（`user` 属性；未找到时为 `null`）。
    #[must_use]
    pub fn user(&self) -> Value {
        self.read(|s| s.user.clone())
    }

    /// 媒体库目录缓存（`folders` 属性）；配置不完整且未重连时属性不存在，为 `None`。
    #[must_use]
    pub fn folders(&self) -> Option<Vec<Value>> {
        self.read(|s| s.folders.clone())
    }

    /// 服务器 ID（`serverid` 属性）。
    #[must_use]
    pub fn serverid(&self) -> Option<String> {
        self.read(|s| s.serverid.clone())
    }

    /// 地址与密钥都已配置时返回二者。
    pub(super) fn configured(&self) -> Option<(&str, &str)> {
        Some((self.host.as_deref()?, self.apikey.as_deref()?))
    }

    /// 是否读取代理环境变量。
    pub(super) fn trust_env(&self) -> bool {
        self.deps.trust_env
    }

    fn request(&self, mut request: Request) -> Request {
        request.trust_env = self.deps.trust_env;
        request
    }

    async fn get(&self, url: String, params: Params) -> Option<Response> {
        self.request(Request::get(url, params)).send().await
    }

    fn api_params(apikey: &str) -> Params {
        Params::new().with("api_key", apikey)
    }

    /// `is_inactive`：配置完整但没有可用查询用户。
    #[must_use]
    pub fn is_inactive(&self) -> bool {
        self.configured().is_some() && !truthy(&self.user())
    }

    /// `reconnect`：重新查询用户与媒体库目录。
    pub async fn reconnect(&self) {
        let user = self.get_user(None).await.unwrap_or(Value::Null);
        self.write(|s| s.user = user);
        let folders = self.get_emby_folders().await;
        self.write(|s| s.folders = Some(folders));
    }

    /// `get_emby_folders`：可选媒体库及其目录；失败时为空列表。
    pub async fn get_emby_folders(&self) -> Vec<Value> {
        let Some((host, apikey)) = self.configured() else {
            return Vec::new();
        };
        let res = self
            .get(
                format!("{host}emby/Library/SelectableMediaFolders"),
                Self::api_params(apikey),
            )
            .await;
        let Some(res) = res.filter(|r| ok(Some(r))) else {
            tracing::error!("Library/SelectableMediaFolders 未获取到返回数据");
            return Vec::new();
        };
        let parsed = res_json(&res).and_then(|folders| match folders {
            Value::Array(items) if items.iter().all(Value::is_object) => Ok(items),
            _ => Err(PyErr::type_error("Emby 媒体库目录响应格式错误")),
        });
        parsed.unwrap_or_else(|e| {
            tracing::error!("连接Library/SelectableMediaFolders 出错：{}", e.message);
            Vec::new()
        })
    }

    /// `get_emby_virtual_folders`：虚拟媒体库（`Id`、`Name`、`Path` 列表，优先共享路径）。
    pub async fn get_emby_virtual_folders(&self) -> Vec<Value> {
        let Some((host, apikey)) = self.configured() else {
            return Vec::new();
        };
        let res = self
            .get(
                format!("{host}emby/Library/VirtualFolders/Query"),
                Self::api_params(apikey),
            )
            .await;
        let Some(res) = res.filter(|r| ok(Some(r))) else {
            tracing::error!("Library/VirtualFolders/Query 未获取到返回数据");
            return Vec::new();
        };
        let parse = || -> PyResult<Vec<Value>> {
            let payload = res_json(&res)?;
            let mut libraries = Vec::new();
            for library in py_iter(get(&payload, "Items")?)? {
                let id = get(&library, "ItemId")?.clone();
                let name = get(&library, "Name")?.clone();
                let options = get_or(&library, "LibraryOptions", empty_dict())?;
                let mut paths = Vec::new();
                for path in py_iter(get(options, "PathInfos")?)? {
                    let network = get(&path, "NetworkPath")?;
                    if truthy(network) {
                        paths.push(network.clone());
                    } else {
                        paths.push(get(&path, "Path")?.clone());
                    }
                }
                if truthy(&name) && !paths.is_empty() {
                    libraries.push(json!({"Id": id, "Name": name, "Path": paths}));
                }
            }
            Ok(libraries)
        };
        parse().unwrap_or_else(|e| {
            tracing::error!("连接Library/VirtualFolders/Query 出错：{}", e.message);
            Vec::new()
        })
    }

    /// `_resolve_user_request`：指定用户名时按名称解析，否则使用当前查询用户。
    async fn resolve_user(&self, username: Option<&str>) -> Option<Value> {
        self.configured()?;
        let user = match username.filter(|u| !u.is_empty()) {
            Some(name) => self.get_user(Some(name)).await?,
            None => self.user(),
        };
        truthy(&user).then_some(user)
    }

    /// `get_librarys`：用户可见媒体库。
    ///
    /// 返回 `Ok(None)` 表示配置不完整、用户不可用或查询失败。
    ///
    /// # Errors
    ///
    /// 媒体库条目结构异常或模型校验失败时，与 Python 一样抛出（不在 `try` 内）。
    pub async fn get_librarys(
        &self,
        username: Option<&str>,
        hidden: bool,
        query: Option<&MediaServerQueryOptions>,
    ) -> PyResult<Option<Vec<MediaServerLibrary>>> {
        let Some(user) = self.resolve_user(username).await else {
            return Ok(None);
        };
        let Some(source) = self.views(&user).await else {
            return Ok(None);
        };
        let options = query.cloned().unwrap_or_default();
        let mut libraries = Vec::new();
        for library in source {
            let id = get(&library, "Id")?;
            if hidden
                && !self.sync_libraries.is_empty()
                && !self.sync_libraries.iter().any(|s| s == "all")
                && !self
                    .sync_libraries
                    .iter()
                    .any(|s| id.as_str() == Some(s.as_str()))
            {
                continue;
            }
            let library_type = match get(&library, "CollectionType")?.as_str() {
                Some("movies") => MediaType::Movie.as_str(),
                Some("tvshows") => MediaType::Tv.as_str(),
                Some("boxsets") => "合集",
                _ => MediaType::Unknown.as_str(),
            };
            let image = if options.includes(MediaServerField::Images) {
                let tag = get(or_empty(get(&library, "ImageTags")?), "Primary")?;
                Some(self.local_image(id, tag))
            } else {
                None
            };
            let server_id = match get(&library, "ServerId")? {
                v if truthy(v) => v.clone(),
                _ => self.serverid().map_or(Value::Null, Value::String),
            };
            let name = get(&library, "Name")?;
            let path = if options.includes(MediaServerField::Path) {
                get(&library, "Path")?.clone()
            } else {
                Value::Null
            };
            let item_count = if options.includes(MediaServerField::Counts) {
                let types = if library_type == "合集" {
                    "BoxSet"
                } else {
                    "Movie,Series"
                };
                self.get_items_count(id, types).await
            } else {
                None
            };
            libraries.push(MediaServerLibrary {
                server: Some("emby".to_owned()),
                id: StrOrInt::validate(id)?,
                item_id: StrOrInt::validate(id)?,
                server_id: lax_str(&server_id)?,
                server_type: Some("emby".to_owned()),
                name: lax_str(name)?,
                path: StrOrList::validate(&path)?,
                kind: Some(library_type.to_owned()),
                item_count,
                image,
                image_list: None,
            });
        }
        Ok(Some(libraries))
    }

    /// `__get_emby_librarys`：`Users/{user}/Views` 的条目列表；失败时为 `None`。
    async fn views(&self, user: &Value) -> Option<Vec<Value>> {
        let (host, apikey) = self.configured()?;
        let res = self
            .get(
                format!("{host}emby/Users/{}/Views", py_str(user)),
                Self::api_params(apikey),
            )
            .await;
        let Some(res) = res.filter(|r| ok(Some(r))) else {
            tracing::error!("User/Views 未获取到返回数据");
            return None;
        };
        match res_json(&res).and_then(|p| get(&p, "Items").cloned()) {
            Ok(Value::Array(items)) => Some(items),
            Ok(_) => None,
            Err(e) => {
                tracing::error!("连接User/Views 出错：{}", e.message);
                None
            }
        }
    }

    /// `get_user`：用于用户范围查询的用户 ID。依次匹配指定用户名、配置用户名，最后回退管理员。
    pub async fn get_user(&self, user_name: Option<&str>) -> Option<Value> {
        let lookup = user_name.map_or(Value::Null, |n| Value::String(n.to_owned()));
        self.find_user(&lookup).await
    }

    async fn find_user(&self, user_name: &Value) -> Option<Value> {
        let (host, apikey) = self.configured()?;
        let res = self
            .get(format!("{host}Users"), Self::api_params(apikey))
            .await;
        let Some(res) = res.filter(|r| ok(Some(r))) else {
            tracing::error!("Users 未获取到返回数据");
            return None;
        };
        let pick = || -> PyResult<Option<Value>> {
            let users = res_json(&res)?;
            let mut candidates: Vec<&Value> = Vec::new();
            for candidate in [user_name, &self.username] {
                if truthy(candidate) && !candidates.iter().any(|c| py_eq(c, candidate)) {
                    candidates.push(candidate);
                }
            }
            for candidate in candidates {
                for user in py_iter(&users)? {
                    if py_eq(get(&user, "Name")?, candidate) {
                        return user_id(get(&user, "Id")?);
                    }
                }
            }
            for user in py_iter(&users)? {
                if truthy(get(
                    get_or(&user, "Policy", empty_dict())?,
                    "IsAdministrator",
                )?) {
                    return user_id(get(&user, "Id")?);
                }
            }
            Ok(None)
        };
        pick().unwrap_or_else(|e| {
            tracing::error!("连接Users出错：{}", e.message);
            None
        })
    }

    /// `authenticate`：验证用户密码，成功时返回访问令牌。
    pub async fn authenticate(&self, username: &str, password: &str) -> Option<String> {
        let (host, apikey) = self.configured()?;
        let digest = hex::encode(Sha256::digest(username.as_bytes()));
        let device_id = format!("mp-user-{}", &digest[..16]);
        let authorization = format!(
            "MediaBrowser Client=\"MoviePilot\", Device=\"MoviePilot\", DeviceId=\"{device_id}\", \
             Version=\"3.0.0\", Token=\"{apikey}\""
        );
        let body = mp_core::pyjson::dumps_default(&json!({"Username": username, "Pw": password}));
        let mut request = Request::post(
            format!("{host}emby/Users/AuthenticateByName"),
            Params::new(),
        );
        request.headers = Headers::Custom(vec![
            ("X-Emby-Authorization".to_owned(), authorization),
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Accept".to_owned(), "application/json".to_owned()),
        ]);
        request.data = Some(body.into_bytes());
        let res = self.request(request).send().await;
        let Some(res) = res.filter(|r| ok(Some(r))) else {
            tracing::error!("Users/AuthenticateByName 未获取到返回数据");
            return None;
        };
        let token = res_json(&res).and_then(|payload| match &payload {
            Value::Object(_) => optional_text(get(&payload, "AccessToken")?),
            _ => Ok(None),
        });
        match token {
            Ok(Some(token)) if !token.is_empty() => {
                tracing::info!("用户 {username} Emby认证成功");
                Some(token)
            }
            Ok(_) => None,
            Err(e) => {
                tracing::error!("连接Users/AuthenticateByName出错：{}", e.message);
                None
            }
        }
    }

    /// `get_server_id`：依次查询 `System/Info` 与 `emby/System/Info`。
    pub async fn get_server_id(&self) -> Option<String> {
        let (host, apikey) = self.configured()?;
        for path in ["System/Info", "emby/System/Info"] {
            let res = self
                .get(format!("{host}{path}"), Self::api_params(apikey))
                .await;
            let Some(res) = res.filter(|r| ok(Some(r))) else {
                tracing::error!("{path} 未获取到返回数据");
                continue;
            };
            // `Ok(None)` 表示没有服务器 ID，继续尝试下一个路径
            let parse = || -> PyResult<Option<Option<String>>> {
                let payload = res_json(&res)?;
                let result = or_empty(&payload);
                let id = get(result, "Id")?;
                let server_id = if truthy(id) {
                    id
                } else {
                    get(result, "ServerId")?
                };
                if truthy(server_id) {
                    optional_text(server_id).map(Some)
                } else {
                    Ok(None)
                }
            };
            match parse() {
                Ok(Some(id)) => return id,
                Ok(None) => {}
                Err(e) => tracing::error!("连接{path}出错：{}", e.message),
            }
        }
        None
    }

    /// `get_user_count`：用户数量；配置不完整或请求失败时为 0，响应缺少计数时为 `None`。
    ///
    /// Python 对布尔计数原样返回 `True`/`False`，这里按整数 1/0 返回。
    pub async fn get_user_count(&self) -> Option<i64> {
        let Some((host, apikey)) = self.configured() else {
            return Some(0);
        };
        let res = self
            .get(format!("{host}emby/Users/Query"), Self::api_params(apikey))
            .await;
        let Some(res) = res.filter(|r| ok(Some(r))) else {
            tracing::error!("Users/Query 未获取到返回数据");
            return Some(0);
        };
        let parse = || -> PyResult<Option<i64>> {
            let payload = res_json(&res)?;
            match get(&payload, "TotalRecordCount")? {
                Value::Null => Ok(None),
                Value::Bool(b) => Ok(Some(i64::from(*b))),
                Value::Number(n) if !n.is_f64() => Ok(n.as_i64()),
                _ => Err(PyErr::type_error("Emby 用户数量格式错误")),
            }
        };
        parse().unwrap_or_else(|e| {
            tracing::error!("连接Users/Query出错：{}", e.message);
            Some(0)
        })
    }

    /// `get_medias_count`：电影、剧集与分集数量；失败时为空统计。
    pub async fn get_medias_count(&self) -> Statistic {
        let Some((host, apikey)) = self.configured() else {
            return Statistic::default();
        };
        let res = self
            .get(format!("{host}emby/Items/Counts"), Self::api_params(apikey))
            .await;
        let Some(res) = res.filter(|r| ok(Some(r))) else {
            tracing::error!("Items/Counts 未获取到返回数据");
            return Statistic::default();
        };
        let parse = || -> PyResult<Statistic> {
            let payload = res_json(&res)?;
            let count = |key: &str| -> PyResult<Option<i64>> {
                let value = get(&payload, key)?;
                if truthy(value) {
                    lax_int(value)
                } else {
                    Ok(Some(0))
                }
            };
            Ok(Statistic {
                movie_count: count("MovieCount")?,
                tv_count: count("SeriesCount")?,
                episode_count: count("EpisodeCount")?,
                ..Statistic::default()
            })
        };
        parse().unwrap_or_else(|e| {
            tracing::error!("连接Items/Counts出错：{}", e.message);
            Statistic::default()
        })
    }

    /// `__get_emby_series_id_by_name`：`None` 表示查询失败，`Some("")` 表示未找到。
    async fn series_id_by_name(
        &self,
        name: Option<&str>,
        year: Option<&StrOrInt>,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<String> {
        let (host, apikey) = self.configured()?;
        let mut params = Params::new()
            .with("IncludeItemTypes", "Series")
            .with("Fields", "ProductionYear")
            .with("StartIndex", "0")
            .with("Recursive", "true");
        params.set("SearchTerm", name.map(str::to_owned));
        let mut params = params
            .with("Limit", "10")
            .with("IncludeSearchTypes", "false")
            .with("api_key", apikey);
        params.update(&query_params(query));
        let res = self.get(format!("{host}emby/Items"), params).await;
        let name_value = name.map_or(Value::Null, |n| Value::String(n.to_owned()));
        let search = || -> PyResult<Option<String>> {
            for item in read_query_items(res.as_ref())? {
                let matched_year = match year {
                    Some(year) if year_truthy(year) => {
                        py_str(get(&item, "ProductionYear")?) == year.to_string()
                    }
                    _ => true,
                };
                if py_eq(get(&item, "Name")?, &name_value) && matched_year {
                    return optional_text(get(&item, "Id")?);
                }
            }
            Ok(Some(String::new()))
        };
        search().unwrap_or_else(|e| {
            tracing::error!("连接Items出错：{}", e.message);
            None
        })
    }

    /// `get_movies`：按标题搜索电影并核对标题、年份与来源身份（只检查前 10 个候选）。
    ///
    /// 有候选但都被过滤时为空列表；服务端无候选或查询失败时为 `None`。
    pub async fn get_movies(
        &self,
        title: Option<&str>,
        year: Option<&StrOrInt>,
        media_source: Option<MediaSource>,
        media_id: Option<&str>,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<Vec<MediaServerItem>> {
        let (host, apikey) = self.configured()?;
        let mut params = Params::new()
            .with("IncludeItemTypes", "Movie")
            .with("Fields", ITEM_FIELDS)
            .with("StartIndex", "0")
            .with("Recursive", "true");
        params.set("SearchTerm", title.map(str::to_owned));
        let mut params = params
            .with("Limit", "10")
            .with("IncludeSearchTypes", "false")
            .with("api_key", apikey);
        let projected = query.map(|q| q.with_fields(&[MediaServerField::Identity]));
        params.update(&query_params(projected.as_ref()));
        let res = self.get(format!("{host}emby/Items"), params).await;
        let res = res.filter(|r| ok(Some(r)))?;
        let search = || -> PyResult<Option<Vec<MediaServerItem>>> {
            let payload = res_json(&res)?;
            let items = get(&payload, "Items")?;
            if !truthy(items) {
                return Ok(None);
            }
            let mut movies = Vec::new();
            for item in py_iter(items)? {
                if !truthy(&item) {
                    continue;
                }
                let Some(movie) = format_emby_item(&item, "emby") else {
                    continue;
                };
                let year_ok = match year {
                    Some(year) if year_truthy(year) => {
                        movie
                            .year
                            .as_ref()
                            .map_or_else(|| "None".to_owned(), ToString::to_string)
                            == year.to_string()
                    }
                    _ => true,
                };
                if is_compatible(&movie, media_source.map(MediaSource::as_str), media_id)
                    && movie.title.as_deref() == title
                    && year_ok
                {
                    movies.push(movie);
                }
            }
            Ok(Some(movies))
        };
        search().unwrap_or_else(|e| {
            tracing::error!("连接Items出错：{}", e.message);
            None
        })
    }

    /// `get_tv_episodes`：电视剧条目 ID 与各季已存在的集号。
    ///
    /// 查询失败（配置、请求或身份校验不可用）时为 `(None, None)`；确认未找到、身份冲突或没有分集时为
    /// `(None 或 ID, Some(空))`。
    #[allow(clippy::too_many_arguments)]
    pub async fn get_tv_episodes(
        &self,
        item_id: Option<&str>,
        title: Option<&str>,
        year: Option<&StrOrInt>,
        media_source: Option<MediaSource>,
        media_id: Option<&str>,
        season: Option<i64>,
        query: Option<&MediaServerQueryOptions>,
    ) -> (Option<String>, Option<SeasonEpisodes>) {
        let Some((host, apikey)) = self.configured() else {
            return (None, None);
        };
        let cached_item_id = item_id.filter(|i| !i.is_empty());
        let mut item_id = match cached_item_id {
            Some(id) => id.to_owned(),
            None => match self.series_id_by_name(title, year, query).await {
                None => return (None, None),
                Some(id) if id.is_empty() => return (None, Some(Vec::new())),
                Some(id) => id,
            },
        };
        let identity_query = query.map(|q| q.with_fields(&[MediaServerField::Identity]));
        let mut item_info = self.get_iteminfo(&item_id, identity_query.as_ref()).await;
        if item_info.is_none()
            && let (Some(cached), Some(title)) = (cached_item_id, title.filter(|t| !t.is_empty()))
        {
            tracing::warn!("Emby缓存的电视剧媒体ID {cached} 已失效，尝试按标题重新搜索：{title}");
            item_id = match self.series_id_by_name(Some(title), year, query).await {
                None => return (None, None),
                Some(id) if id.is_empty() => return (None, Some(Vec::new())),
                Some(id) => id,
            };
            item_info = self.get_iteminfo(&item_id, identity_query.as_ref()).await;
        }
        let Some(item_info) = item_info else {
            return (None, None);
        };
        if !is_compatible(&item_info, media_source.map(MediaSource::as_str), media_id) {
            return (None, Some(Vec::new()));
        }
        let mut params = Params::new();
        params.set("Season", season.map(|s| s.to_string()));
        let mut params = params.with("IsMissing", "false").with("api_key", apikey);
        let empty = MediaServerQueryOptions::with_only([]);
        params.update(&query_params(
            query.filter(|q| q.fields.is_some()).map(|_| &empty),
        ));
        let res = self
            .get(format!("{host}emby/Shows/{item_id}/Episodes"), params)
            .await;
        let collect = || -> PyResult<SeasonEpisodes> {
            let mut seasons: SeasonEpisodes = Vec::new();
            for item in read_query_items(res.as_ref())? {
                let season_index = get(&item, "ParentIndexNumber")?;
                if season_index.is_null() {
                    continue;
                }
                if let Some(season) = season
                    && !py_eq(&Value::from(season), season_index)
                {
                    continue;
                }
                if get(&item, "IndexNumber")?.is_null() {
                    continue;
                }
                let key = season_key(season_index)?;
                let numbers = episode_numbers(&item)?;
                let Some(key) = key else {
                    tracing::warn!(
                        "Emby 分集季号 {} 不是整数，已忽略",
                        crate::pyval::py_repr(season_index)
                    );
                    continue;
                };
                match seasons.iter_mut().find(|(s, _)| *s == key) {
                    Some((_, episodes)) => episodes.extend(numbers),
                    None => seasons.push((key, numbers)),
                }
            }
            Ok(seasons)
        };
        match collect() {
            Ok(seasons) => (Some(item_id), Some(seasons)),
            Err(e) => {
                tracing::error!("连接Shows/Id/Episodes出错：{}", e.message);
                (None, None)
            }
        }
    }

    /// `get_season_episode_ids`：指定季的集号到分集条目 ID（合并文件的各集指向同一条目）。
    pub async fn get_season_episode_ids(
        &self,
        item_id: &str,
        season: i64,
        query: Option<&MediaServerQueryOptions>,
    ) -> Vec<(i64, String)> {
        let Some((host, apikey)) = self.configured().filter(|_| !item_id.is_empty()) else {
            return Vec::new();
        };
        let mut params = Params::new()
            .with("Season", season.to_string())
            .with("IsMissing", "false")
            .with("api_key", apikey);
        let empty = MediaServerQueryOptions::with_only([]);
        params.update(&query_params(
            query.filter(|q| q.fields.is_some()).map(|_| &empty),
        ));
        let res = self
            .get(format!("{host}emby/Shows/{item_id}/Episodes"), params)
            .await;
        let Some(res) = res.filter(|r| ok(Some(r))) else {
            return Vec::new();
        };
        let collect = || -> PyResult<Vec<(i64, String)>> {
            let payload = res_json(&res)?;
            let mut ids: Vec<(i64, String)> = Vec::new();
            for item in py_iter(or_empty_list(get(&payload, "Items")?))? {
                let index = get(&item, "IndexNumber")?;
                let id = get(&item, "Id")?;
                if index.is_null() || !truthy(id) {
                    continue;
                }
                for number in episode_numbers(&item)? {
                    let id = py_str(id);
                    match ids.iter_mut().find(|(n, _)| *n == number) {
                        Some(slot) => slot.1 = id,
                        None => ids.push((number, id)),
                    }
                }
            }
            Ok(ids)
        };
        collect().unwrap_or_else(|e| {
            tracing::error!("获取 Emby 季集条目 ID 出错：{}", e.message);
            Vec::new()
        })
    }

    /// `get_remote_image_by_id`：优先 TMDB 远程图片，否则探测外网地址下的本地图片。
    pub async fn get_remote_image_by_id(&self, item_id: &str, image_type: &str) -> Option<String> {
        let (host, apikey) = self.configured()?;
        let mut request = Request::get(
            format!("{host}emby/Items/{item_id}/RemoteImages"),
            Self::api_params(apikey),
        );
        request.timeout = Some(Duration::from_secs(10));
        let res = self.request(request).send().await;
        if let Some(res) = res.filter(|r| ok(Some(r))) {
            let find = || -> PyResult<Option<Option<String>>> {
                let payload = res_json(&res)?;
                let images = get(&payload, "Images")?;
                if truthy(images) {
                    for image in py_iter(images)? {
                        if get(&image, "ProviderName")?.as_str() == Some("TheMovieDb")
                            && get(&image, "Type")?.as_str() == Some(image_type)
                        {
                            return optional_text(get(&image, "Url")?).map(Some);
                        }
                    }
                }
                Ok(None)
            };
            match find() {
                Ok(Some(url)) => return url,
                Ok(None) => {}
                Err(e) => {
                    tracing::error!("连接Items/Id/RemoteImages出错：{}", e.message);
                    return None;
                }
            }
        }
        tracing::info!("Items/RemoteImages 未获取到返回数据，采用本地图片");
        self.generate_external_image_link(item_id, image_type).await
    }

    /// `generate_external_image_link`：探测外网播放地址下的条目图片，返回最终地址。
    pub async fn generate_external_image_link(
        &self,
        item_id: &str,
        image_type: &str,
    ) -> Option<String> {
        let Some(playhost) = self.playhost.as_deref() else {
            tracing::error!("Emby外网播放地址未能获取或为空");
            return None;
        };
        let res = self
            .get(
                format!("{playhost}Items/{item_id}/Images/{image_type}"),
                Params::new(),
            )
            .await;
        match res {
            Some(res) if ok(Some(&res)) && res.status().as_u16() != 404 => {
                tracing::info!("影片图片链接:{}", crate::http::loggable(res.url().as_str()));
                Some(res.url().to_string())
            }
            _ => {
                tracing::info!("Items/Id/Images 未获取到返回数据或无该影片{image_type}图片");
                None
            }
        }
    }

    /// `__refresh_emby_library_by_id`。
    async fn refresh_by_id(&self, item_id: &Value) -> bool {
        let Some((host, apikey)) = self.configured() else {
            return false;
        };
        let params = Params::new()
            .with("Recursive", "true")
            .with("api_key", apikey);
        let request = Request::post(
            format!("{host}emby/Items/{}/Refresh", py_str(item_id)),
            params,
        );
        let res = self.request(request).send().await;
        if ok(res.as_ref()) {
            return true;
        }
        tracing::info!("刷新媒体库对象 {} 失败，无法连接Emby！", py_str(item_id));
        false
    }

    /// 正在进行的播放会话（MCP 的 `playback.sessions`，工单 #95）；配置不完整或请求失败时为空列表。
    ///
    /// # Errors
    ///
    /// 响应不是 JSON 时抛出解析错误。
    pub async fn get_sessions(&self) -> PyResult<Value> {
        let Some((host, apikey)) = self.configured() else {
            return Ok(Value::Array(Vec::new()));
        };
        let url = format!("{host}emby/Sessions");
        let res = self.get(url, Self::api_params(apikey)).await;
        match res.filter(|r| ok(Some(r))) {
            Some(res) => res_json(&res),
            None => Ok(Value::Array(Vec::new())),
        }
    }

    /// `refresh_root_library`：请求刷新整个媒体库（不等待扫描完成）。
    pub async fn refresh_root_library(&self) -> bool {
        let Some((host, apikey)) = self.configured() else {
            return false;
        };
        let request = Request::post(
            format!("{host}emby/Library/Refresh"),
            Self::api_params(apikey),
        );
        let res = self.request(request).send().await;
        if ok(res.as_ref()) {
            return true;
        }
        tracing::info!("刷新媒体库失败，无法连接Emby！");
        false
    }

    /// `refresh_library_by_items`：合并刷新范围后逐项刷新；无法定位媒体库时刷新根库。
    ///
    /// # Errors
    ///
    /// 媒体库目录结构异常（Python 在 `try` 之外访问）时抛出。
    pub async fn refresh_library_by_items(&self, items: &[RefreshMediaItem]) -> PyResult<bool> {
        if items.is_empty() {
            return Ok(false);
        }
        tracing::info!("开始刷新Emby媒体库...");
        let mut library_ids: Vec<Value> = Vec::new();
        for item in items {
            let library_id = self.library_id_by_item(item).await?;
            if let Some(id) = library_id
                && truthy(&id)
                && !library_ids.iter().any(|l| py_eq(l, &id))
            {
                library_ids.push(id);
            }
        }
        let root = Value::String("/".to_owned());
        if library_ids.iter().any(|l| py_eq(l, &root)) {
            return Ok(self.refresh_root_library().await);
        }
        let mut success = true;
        for library_id in &library_ids {
            let refreshed = self.refresh_by_id(library_id).await;
            success = refreshed && success;
        }
        tracing::info!("Emby媒体库刷新完成");
        Ok(success)
    }

    /// `__get_emby_library_id_by_item`：电视剧或媒体库 ID；`/` 表示根库；`None` 表示不需要刷新。
    async fn library_id_by_item(&self, item: &RefreshMediaItem) -> PyResult<Option<Value>> {
        let Some(kind) = item.kind else {
            return Ok(None);
        };
        let Some(target) = item
            .target_path
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
        else {
            return Ok(None);
        };
        let title = item.title.as_deref().filter(|t| !t.is_empty());
        let year = item.year.as_ref().filter(|y| year_truthy(y));
        if let (MediaType::Tv, Some(title), Some(year)) = (kind, title, year) {
            if let Some(id) = self.series_id_by_name(Some(title), Some(year), None).await
                && !id.is_empty()
            {
                return Ok(Some(Value::String(id)));
            }
        } else if let (MediaType::Movie, Some(title), Some(year)) = (kind, title, year)
            && self
                .get_movies(Some(title), Some(year), None, None, None)
                .await
                .is_some_and(|m| !m.is_empty())
        {
            return Ok(None);
        }
        let Some(folders) = self.folders() else {
            return Err(PyErr::new(
                "AttributeError",
                "'Emby' object has no attribute 'folders'",
            ));
        };
        let item_path = target.to_string_lossy();
        for folder in &folders {
            for subfolder in py_iter(or_empty_list(get(folder, "SubFolders")?))? {
                let matched = match get(&subfolder, "Path") {
                    Ok(Value::String(path)) => is_relative_to(&item_path, path),
                    Ok(other) => {
                        tracing::debug!(
                            "匹配子目录出错：expected str, bytes or os.PathLike object, not {}",
                            type_name(other)
                        );
                        false
                    }
                    Err(e) => {
                        tracing::debug!("匹配子目录出错：{}", e.message);
                        false
                    }
                };
                if matched {
                    return Ok(Some(get(folder, "Id")?.clone()));
                }
            }
        }
        if let Some(category) = item.category.as_deref().filter(|c| !c.is_empty()) {
            for folder in &folders {
                for subfolder in py_iter(or_empty_list(get(folder, "SubFolders")?))? {
                    let path = get(&subfolder, "Path")?;
                    if !truthy(path) {
                        continue;
                    }
                    let Value::String(path) = path else {
                        return Err(PyErr::type_error("expected string or bytes-like object"));
                    };
                    if path.contains(&format!("/{category}"))
                        || path.contains(&format!("\\{category}"))
                    {
                        return Ok(Some(get(folder, "Id")?.clone()));
                    }
                }
            }
        }
        Ok(Some(Value::String("/".to_owned())))
    }

    /// `get_iteminfo`：单个条目；未指定投影时请求条目详情，指定投影时按 `Ids` 查询列表。
    pub async fn get_iteminfo(
        &self,
        itemid: &str,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<MediaServerItem> {
        if itemid.is_empty() {
            return None;
        }
        let (host, apikey) = self.configured()?;
        let user = py_str(&self.user());
        let mut url = format!("{host}emby/Users/{user}/Items/{itemid}");
        let mut params = Self::api_params(apikey);
        let projected = query.is_some_and(|q| q.fields.is_some());
        if projected {
            url = format!("{host}emby/Users/{user}/Items");
            params = params.with("Ids", itemid).with("Limit", "1");
            params.update(&query_params(query));
        }
        let res = self.get(url, params).await;
        let res = res.filter(|r| r.status().as_u16() == 200)?;
        let parse = || -> PyResult<Option<Value>> {
            let payload = res_json(&res)?;
            if projected {
                Ok(py_iter(or_empty_list(get(&payload, "Items")?))?
                    .into_iter()
                    .next())
            } else {
                Ok(Some(payload))
            }
        };
        match parse() {
            Ok(Some(payload)) if !payload.is_null() => format_emby_item(&payload, "emby"),
            Ok(_) => None,
            Err(e) => {
                tracing::error!("连接/Users/{user}/Items/{itemid}出错：{}", e.message);
                None
            }
        }
    }

    /// `_get_series_identity`：剧集条目的来源身份；失败时为空身份。
    pub(crate) async fn series_identity(
        &self,
        series_id: &Value,
    ) -> (Option<MediaSource>, Option<String>) {
        let user = self.user();
        let Some((host, apikey)) = self.configured() else {
            return (None, None);
        };
        if !truthy(series_id) || !truthy(&user) {
            return (None, None);
        }
        let params = Self::api_params(apikey).with("Fields", "ProviderIds");
        let res = self
            .get(
                format!(
                    "{host}emby/Users/{}/Items/{}",
                    py_str(&user),
                    py_str(series_id)
                ),
                params,
            )
            .await;
        let Some(res) = res.filter(|r| r.status().as_u16() == 200) else {
            return (None, None);
        };
        match res_json(&res).and_then(|p| get(&p, "ProviderIds").cloned()) {
            Ok(ids) => from_provider_ids(&ids),
            Err(e) => {
                tracing::error!("获取 Emby 剧集身份出错：{}", e.message);
                (None, None)
            }
        }
    }

    /// `get_items_count`：递归统计媒体库内条目；失败或缺少计数时为 `None`。
    pub async fn get_items_count(&self, parent: &Value, include_item_types: &str) -> Option<i64> {
        if !truthy(parent) {
            return None;
        }
        let (host, apikey) = self.configured()?;
        let params = Params::new()
            .with("ParentId", py_str(parent))
            .with("Recursive", "true")
            .with("IncludeItemTypes", include_item_types)
            .with("Limit", "0")
            .with("api_key", apikey);
        let res = self
            .get(
                format!("{host}emby/Users/{}/Items", py_str(&self.user())),
                params,
            )
            .await;
        let res = res.filter(|r| r.status().as_u16() == 200)?;
        let parse = || -> PyResult<Option<i64>> {
            let payload = res_json(&res)?;
            match get(&payload, "TotalRecordCount")? {
                Value::Null => Ok(None),
                total => py_int(total).map(Some),
            }
        };
        parse().unwrap_or_else(|e| {
            tracing::error!(
                "查询媒体库 {} 的媒体总数出错：{}",
                py_str(parent),
                e.message
            );
            None
        })
    }

    /// `get_items`：按需分页读取媒体库条目并递归展开目录，只产出电影和电视剧。
    ///
    /// 与 Python 生成器一样惰性执行：每次 [`ItemsCursor::next`] 才请求下一页；读取失败时产出一次错误后结束。
    #[must_use]
    pub fn get_items(
        self: &Arc<Self>,
        parent: Value,
        start_index: Option<i64>,
        limit: Option<i64>,
        query: Option<MediaServerQueryOptions>,
    ) -> ItemsCursor {
        ItemsCursor {
            client: Arc::clone(self),
            query,
            pending: Some((parent, start_index, limit)),
            stack: Vec::new(),
            finished: false,
        }
    }

    /// `get_data`：替换 `[HOST]`、`[APIKEY]`、`[USER]` 后发送 GET。
    ///
    /// # Errors
    ///
    /// 查询用户 ID 不是文本时（Python 在 `try` 外替换占位符）抛 `TypeError`。
    pub async fn get_data(&self, url: &str) -> PyResult<Option<Response>> {
        let Some(url) = self.fill_placeholders(url)? else {
            return Ok(None);
        };
        let mut request = Request::get(url, Params::new());
        request.headers = Headers::ContentType("application/json".to_owned());
        Ok(self.request(request).send().await)
    }

    /// `post_data`：替换占位符后发送 POST；`headers` 为空时使用缺省请求头。
    ///
    /// # Errors
    ///
    /// 同 [`Self::get_data`]。
    pub async fn post_data(
        &self,
        url: &str,
        data: Option<&str>,
        headers: Option<Vec<(String, String)>>,
    ) -> PyResult<Option<Response>> {
        let Some(url) = self.fill_placeholders(url)? else {
            return Ok(None);
        };
        let mut request = Request::post(url, Params::new());
        if let Some(headers) = headers.filter(|h| !h.is_empty()) {
            request.headers = Headers::Custom(headers);
        }
        request.data = data.map(|d| d.as_bytes().to_vec());
        Ok(self.request(request).send().await)
    }

    fn fill_placeholders(&self, url: &str) -> PyResult<Option<String>> {
        let Some((host, apikey)) = self.configured() else {
            return Ok(None);
        };
        let user = self.user();
        let user = if truthy(&user) {
            optional_text(&user)?.unwrap_or_default()
        } else {
            String::new()
        };
        Ok(Some(
            url.replace("[HOST]", host)
                .replace("[APIKEY]", apikey)
                .replace("[USER]", &user),
        ))
    }

    /// `get_backdrop_url`：带密钥与版本标签的背景图地址；缺少配置、条目或标签时为空串。
    #[must_use]
    pub fn get_backdrop_url(&self, item_id: &str, image_tag: &str, remote: bool) -> String {
        self.backdrop_url(
            &Value::String(item_id.to_owned()),
            &Value::String(image_tag.to_owned()),
            remote,
        )
    }

    fn backdrop_url(&self, item_id: &Value, image_tag: &Value, remote: bool) -> String {
        let Some((host, apikey)) = self.configured() else {
            return String::new();
        };
        if !truthy(image_tag) || !truthy(item_id) {
            return String::new();
        }
        let host_url = if remote {
            self.playhost.as_deref().unwrap_or(host)
        } else {
            host
        };
        format!(
            "{host_url}Items/{}/Images/Backdrop?tag={}&api_key={apikey}",
            py_str(item_id),
            py_str(image_tag)
        )
    }

    /// `__get_local_image_by_id`：服务内网的主封面地址。
    fn local_image(&self, item_id: &Value, image_tag: &Value) -> String {
        let Some((host, _)) = self.configured() else {
            return String::new();
        };
        let url = format!("{host}Items/{}/Images/Primary", py_str(item_id));
        if truthy(image_tag) {
            format!("{url}?tag={}", py_str(image_tag))
        } else {
            url
        }
    }

    /// 继续观看/最近入库条目是否位于可同步的媒体库目录下。
    fn in_library(item: &Value, folders: &[Value]) -> PyResult<bool> {
        let path = get(item, "Path")?;
        if !truthy(path) || folders.is_empty() {
            return Ok(true);
        }
        let text = py_str(path);
        for folder in folders {
            if starts_with(&text, folder)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `get_resume`：继续观看列表，按可同步媒体库路径筛选。
    #[allow(clippy::too_many_lines)]
    pub async fn get_resume(
        &self,
        num: Option<i64>,
        username: Option<&str>,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<Vec<MediaServerPlayItem>> {
        let user = self.resolve_user(username).await?;
        let (host, apikey) = self.configured()?;
        let mut params = Params::new()
            .with("Limit", "100")
            .with("MediaTypes", "Video")
            .with("Fields", "ProductionYear,Path,ImageTags")
            .with("api_key", apikey);
        let projected = query.map(|q| q.with_fields(&[MediaServerField::Path]));
        params.update(&query_params(projected.as_ref()));
        let res = self
            .get(
                format!("{host}Users/{}/Items/Resume", py_str(&user)),
                params,
            )
            .await;
        let Some(res) = res.filter(|r| ok(Some(r))) else {
            tracing::error!("Users/Items/Resume 未获取到返回数据");
            return None;
        };
        let payload = match res_json(&res) {
            Ok(payload) => payload,
            Err(e) => {
                tracing::error!("连接Users/Items/Resume出错：{}", e.message);
                return None;
            }
        };
        let result = match get(&payload, "Items") {
            Ok(items) => or_empty_list(items).clone(),
            Err(e) => {
                tracing::error!("连接Users/Items/Resume出错：{}", e.message);
                return None;
            }
        };
        let folders = self.get_user_library_folders().await;
        let build = || -> PyResult<Vec<MediaServerPlayItem>> {
            let mut resume = Vec::new();
            for item in py_iter(&result)? {
                if num.is_some_and(|n| i64::try_from(resume.len()).is_ok_and(|len| len == n)) {
                    break;
                }
                let kind = get(&item, "Type")?;
                if !matches!(kind.as_str(), Some("Movie" | "Episode")) {
                    continue;
                }
                if !Self::in_library(&item, &folders)? {
                    continue;
                }
                let is_movie = kind.as_str() == Some("Movie");
                let server_id = match get(&item, "ServerId")? {
                    v if truthy(v) => v.clone(),
                    _ => self.serverid().map_or(Value::Null, Value::String),
                };
                let (title, subtitle) = if is_movie {
                    let year = get(&item, "ProductionYear")?;
                    (
                        get(&item, "Name")?.clone(),
                        truthy(year).then(|| py_str(year)),
                    )
                } else {
                    (
                        Value::String(py_str(get(&item, "SeriesName")?)),
                        Some(format!(
                            "S{}:{} - {}",
                            py_str(get(&item, "ParentIndexNumber")?),
                            py_str(get(&item, "IndexNumber")?),
                            py_str(get(&item, "Name")?)
                        )),
                    )
                };
                let image = self.resume_image(&item, query, is_movie)?;
                let percent = get(get_or(&item, "UserData", empty_dict())?, "PlayedPercentage")?;
                let id = get(&item, "Id")?;
                resume.push(MediaServerPlayItem {
                    id: StrOrInt::validate(id)?,
                    item_id: StrOrInt::validate(id)?,
                    server_id: lax_str(&server_id)?,
                    title: lax_str(&title)?,
                    subtitle,
                    kind: Some(
                        if is_movie {
                            MediaType::Movie
                        } else {
                            MediaType::Tv
                        }
                        .as_str()
                        .to_owned(),
                    ),
                    image,
                    percent: lax_float(percent)?,
                    backdrop_image_tags: Some(Vec::new()),
                    server_type: Some("emby".to_owned()),
                    ..MediaServerPlayItem::default()
                });
            }
            Ok(resume)
        };
        build()
            .inspect_err(|e| tracing::error!("连接Users/Items/Resume出错：{}", e.message))
            .ok()
    }

    /// `_get_resume_image`：只在需要图片时选择继续观看封面。
    fn resume_image(
        &self,
        item: &Value,
        query: Option<&MediaServerQueryOptions>,
        is_movie: bool,
    ) -> PyResult<Option<String>> {
        if query.is_some_and(|q| !q.includes(MediaServerField::Images)) {
            return Ok(None);
        }
        if is_movie {
            let tags = get(item, "BackdropImageTags")?;
            if truthy(tags) {
                let first = match tags {
                    Value::Array(items) => items[0].clone(),
                    Value::String(s) => {
                        Value::String(s.chars().next().map(String::from).unwrap_or_default())
                    }
                    Value::Object(_) => return Err(PyErr::new("KeyError", "0")),
                    other => {
                        return Err(PyErr::type_error(format!(
                            "'{}' object is not subscriptable",
                            type_name(other)
                        )));
                    }
                };
                return Ok(Some(self.backdrop_url(
                    subscript(item, "Id")?,
                    &first,
                    false,
                )));
            }
            let tag = get(or_empty(get(item, "ImageTags")?), "Primary")?;
            return Ok(Some(self.local_image(get(item, "Id")?, tag)));
        }
        let empty = Value::String(String::new());
        let image = self.backdrop_url(
            get_or(item, "SeriesId", &empty)?,
            get_or(item, "SeriesPrimaryImageTag", &empty)?,
            false,
        );
        if !image.is_empty() {
            return Ok(Some(image));
        }
        Ok(Some(self.local_image(
            get(item, "SeriesId")?,
            get(item, "SeriesPrimaryImageTag")?,
        )))
    }

    /// `get_latest`：最近入库的电影与剧集（先取 100 条再按媒体库路径筛选）。
    #[allow(clippy::too_many_lines)]
    pub async fn get_latest(
        &self,
        num: Option<i64>,
        username: Option<&str>,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<Vec<MediaServerPlayItem>> {
        let user = self.resolve_user(username).await?;
        let (host, apikey) = self.configured()?;
        let mut params = Params::new()
            .with("Limit", "100")
            .with("MediaTypes", "Video")
            .with("Fields", "ProductionYear,Path,BackdropImageTags,ImageTags")
            .with("api_key", apikey);
        let options = query.cloned().unwrap_or_default();
        let projected = query.map(|q| q.with_fields(&[MediaServerField::Path]));
        params.update(&query_params(projected.as_ref()));
        let res = self
            .get(
                format!("{host}Users/{}/Items/Latest", py_str(&user)),
                params,
            )
            .await;
        let Some(res) = res.filter(|r| ok(Some(r))) else {
            tracing::error!("Users/Items/Latest 未获取到返回数据");
            return None;
        };
        let result = match res_json(&res) {
            Ok(payload) => or_empty_list(&payload).clone(),
            Err(e) => {
                tracing::error!("连接Users/Items/Latest出错：{}", e.message);
                return None;
            }
        };
        let folders = self.get_user_library_folders().await;
        let build = || -> PyResult<Vec<MediaServerPlayItem>> {
            let mut latest = Vec::new();
            for item in py_iter(&result)? {
                if num.is_some_and(|n| i64::try_from(latest.len()).is_ok_and(|len| len == n)) {
                    break;
                }
                let kind = get(&item, "Type")?;
                if !matches!(kind.as_str(), Some("Movie" | "Series")) {
                    continue;
                }
                if !Self::in_library(&item, &folders)? {
                    continue;
                }
                let is_movie = kind.as_str() == Some("Movie");
                let server_id = match get(&item, "ServerId")? {
                    v if truthy(v) => v.clone(),
                    _ => self.serverid().map_or(Value::Null, Value::String),
                };
                let images = options.includes(MediaServerField::Images);
                let image = if images {
                    let tag = get(or_empty(get(&item, "ImageTags")?), "Primary")?;
                    Some(self.local_image(get(&item, "Id")?, tag))
                } else {
                    None
                };
                let (played, unplayed_count) = latest_watch_state(&item, query);
                let id = get(&item, "Id")?;
                let year = get(&item, "ProductionYear")?;
                latest.push(MediaServerPlayItem {
                    id: StrOrInt::validate(id)?,
                    item_id: StrOrInt::validate(id)?,
                    server_id: lax_str(&server_id)?,
                    title: lax_str(get(&item, "Name")?)?,
                    subtitle: truthy(year).then(|| py_str(year)),
                    kind: Some(
                        if is_movie {
                            MediaType::Movie
                        } else {
                            MediaType::Tv
                        }
                        .as_str()
                        .to_owned(),
                    ),
                    item_type: lax_str(kind)?,
                    played,
                    unplayed_count,
                    image,
                    backdrop_image_tags: if images {
                        lax_str_list(get(&item, "BackdropImageTags")?)?
                    } else {
                        None
                    },
                    server_type: Some("emby".to_owned()),
                    ..MediaServerPlayItem::default()
                });
            }
            Ok(latest)
        };
        build()
            .inspect_err(|e| tracing::error!("连接Users/Items/Latest出错：{}", e.message))
            .ok()
    }

    /// `get_user_library_folders`：按同步媒体库配置过滤后的目录路径。
    pub async fn get_user_library_folders(&self) -> Vec<Value> {
        if self.configured().is_none() {
            return Vec::new();
        }
        let mut folders = Vec::new();
        for library in self.get_emby_virtual_folders().await {
            let id = library.get("Id").and_then(Value::as_str);
            if !self.sync_libraries.is_empty()
                && !self.sync_libraries.iter().any(|s| Some(s.as_str()) == id)
            {
                continue;
            }
            if let Some(Value::Array(paths)) = library.get("Path") {
                folders.extend(paths.iter().cloned());
            }
        }
        folders
    }
}

/// `(x or [])`。
fn or_empty_list(value: &Value) -> &Value {
    static EMPTY: std::sync::LazyLock<Value> =
        std::sync::LazyLock::new(|| Value::Array(Vec::new()));
    if truthy(value) { value } else { &EMPTY }
}

/// 年份真值（空文本与 0 为假）。
fn year_truthy(year: &StrOrInt) -> bool {
    match year {
        StrOrInt::Str(s) => !s.is_empty(),
        StrOrInt::Int(i) => *i != 0,
    }
}

/// 一层目录的分页读取状态（Python `iter_emby_items` 的局部变量）。
#[derive(Debug)]
struct Frame {
    parent: Value,
    url: String,
    params: Params,
    unlimited: bool,
    page_size: i64,
    offset: i64,
    buffer: VecDeque<Value>,
    exhausted: bool,
}

/// [`Emby::get_items`] 的惰性游标。
#[derive(Debug)]
pub struct ItemsCursor {
    client: Arc<Emby>,
    query: Option<MediaServerQueryOptions>,
    pending: Option<(Value, Option<i64>, Option<i64>)>,
    stack: Vec<Frame>,
    finished: bool,
}

impl ItemsCursor {
    /// 下一个条目：`Some(Ok(None))` 为转换失败的条目（Python 产出 `None`），`Some(Err(_))` 为读取失败
    /// （此后结束），`None` 为读取完毕。
    pub async fn next(&mut self) -> Option<PyResult<Option<MediaServerItem>>> {
        if self.finished {
            return None;
        }
        match self.advance().await {
            Ok(Some(item)) => Some(Ok(item)),
            Ok(None) => {
                self.finished = true;
                None
            }
            Err(err) => {
                self.finished = true;
                for frame in self.stack.iter().rev() {
                    tracing::error!(
                        "同步读取 Emby 媒体库 {} 出错：{}",
                        py_str(&frame.parent),
                        err.message
                    );
                }
                Some(Err(err))
            }
        }
    }

    /// 读取全部剩余条目；读取失败时返回已产出的条目与错误。
    pub async fn collect_all(mut self) -> (Vec<Option<MediaServerItem>>, Option<PyErr>) {
        let mut items = Vec::new();
        while let Some(next) = self.next().await {
            match next {
                Ok(item) => items.push(item),
                Err(err) => return (items, Some(err)),
            }
        }
        (items, None)
    }

    fn open(
        &mut self,
        parent: Value,
        start_index: Option<i64>,
        limit: Option<i64>,
    ) -> PyResult<()> {
        if !truthy(&parent) {
            return Err(PyErr::new("ValueError", "Emby 媒体库 ID 不能为空"));
        }
        let Some((host, apikey)) = self.client.configured() else {
            return Err(PyErr::new("ConnectionError", "Emby 服务器未连接"));
        };
        let url = format!("{host}emby/Users/{}/Items", py_str(&self.client.user()));
        let mut params = Params::new()
            .with("ParentId", py_str(&parent))
            .with("api_key", apikey)
            .with("Fields", ITEM_FIELDS);
        params.update(&query_params(self.query.as_ref()));
        let unlimited = limit.is_none_or(|l| l == -1);
        self.stack.push(Frame {
            parent,
            url,
            params,
            unlimited,
            page_size: if unlimited {
                ITEMS_PAGE_SIZE
            } else {
                limit.unwrap_or_default()
            },
            offset: if unlimited {
                0
            } else {
                start_index.unwrap_or_default()
            },
            buffer: VecDeque::new(),
            exhausted: false,
        });
        Ok(())
    }

    async fn advance(&mut self) -> PyResult<Option<Option<MediaServerItem>>> {
        if let Some((parent, start_index, limit)) = self.pending.take() {
            self.open(parent, start_index, limit)?;
        }
        loop {
            let Some(frame) = self.stack.last_mut() else {
                return Ok(None);
            };
            if let Some(item) = frame.buffer.pop_front() {
                if !truthy(&item) {
                    continue;
                }
                let item_type = subscript(&item, "Type")?;
                if py_contains(item_type, "Folder")? {
                    let id = subscript(&item, "Id")?.clone();
                    self.open(id, Some(0), None)?;
                } else if matches!(item_type.as_str(), Some("Movie" | "Series")) {
                    return Ok(Some(format_emby_item(&item, "emby")));
                }
                continue;
            }
            if frame.exhausted {
                self.stack.pop();
                continue;
            }
            let params = frame
                .params
                .clone()
                .with("StartIndex", frame.offset.to_string())
                .with("Limit", frame.page_size.to_string());
            let request = self.client.request(Request::get(frame.url.clone(), params));
            let res = request.send().await;
            let (items, total) = read_item_page(res.as_ref())?;
            let count = i64::try_from(items.len()).unwrap_or(i64::MAX);
            frame.offset += count;
            frame.exhausted = !frame.unlimited
                || count == 0
                || match total {
                    Some(total) => frame.offset >= total,
                    None => count < ITEMS_PAGE_SIZE,
                };
            frame.buffer.extend(items);
        }
    }
}

/// `_read_emby_item_page`：一页原始条目与服务端总数。
fn read_item_page(response: Option<&Response>) -> PyResult<(Vec<Value>, Option<i64>)> {
    let Some(response) = response else {
        return Err(PyErr::new(
            "ConnectionError",
            "读取媒体服务器条目失败，未收到响应",
        ));
    };
    let status = response.status().as_u16();
    if status != 200 {
        return Err(PyErr::new(
            "ConnectionError",
            format!("读取媒体服务器条目失败，状态码：{status}"),
        ));
    }
    let payload = res_json(response)?;
    let items = or_empty_list(get(&payload, "Items")?).clone();
    let total = match get(&payload, "TotalRecordCount")? {
        Value::Null => None,
        total => Some(py_int(total)?),
    };
    py_len(&items)?;
    Ok((py_iter(&items)?, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_relative() {
        assert!(is_relative_to(
            "/media/tv//新剧 (2025)/./Season 1",
            "/media/tv"
        ));
        assert!(!is_relative_to("/media/tvshows", "/media/tv"));
        assert!(is_relative_to("/media/tv", "/media/tv/"));
        assert!(!is_relative_to("/media/x", ""));
        assert!(is_relative_to("a/b", ""));
        assert!(!is_relative_to("//a/b", "/a"));
    }
}
