//! Emby 模块（`app/modules/emby/__init__.py` 的 `EmbyModule` 及其基类
//! `_MediaServerModuleBase`、`_MediaServerBase`、`ServiceBase` 中用到的部分）。
//!
//! 只做最小接线：从系统配置 `MediaServers` 构造客户端实例，提供与 Python 相同的模块方法；不注册任何
//! 业务接口。

use std::sync::{Arc, PoisonError, RwLock};

use serde::Serialize;
use serde_json::{Map, Value};

use super::client::{ClientDeps, Emby, InitError, ItemsCursor};
use crate::config::{MediaServerConf, parse_mediaserver_configs};
use crate::model::{
    ExistMediaInfo, MediaServerItem, MediaServerLibrary, MediaServerPlayItem,
    MediaServerQueryOptions, MediaServerSeasonInfo, MediaSource, MediaType, Statistic, StrOrInt,
    WebhookEventInfo,
};
use crate::pyval::{PyResult, py_str, truthy};

/// 服务类型（配置 `type`）。
const SERVICE_NAME: &str = "emby";
/// 模块名称（`get_name`）。
const MODULE_NAME: &str = "Emby";

/// 读取系统配置 `MediaServers` 原始值。
pub type ConfigReader = Arc<dyn Fn() -> Value + Send + Sync>;
/// 读取运行时设置 `SUPERUSER`。
pub type SuperuserReader = Arc<dyn Fn() -> Option<String> + Send + Sync>;
/// 认证拦截事件（`ChainEventType.AuthIntercept`）：返回处理后的事件数据，`None` 表示无人处理。
pub type AuthInterceptHook =
    Arc<dyn Fn(&AuthInterceptCredentials) -> Option<AuthInterceptCredentials> + Send + Sync>;

/// 模块依赖。
#[derive(Clone)]
pub struct ModuleDeps {
    /// 系统配置 `MediaServers` 读取器
    pub config_reader: ConfigReader,
    /// `SUPERUSER` 读取器（构造客户端时读取）
    pub superuser: SuperuserReader,
    /// 认证拦截事件
    pub auth_intercept: AuthInterceptHook,
    /// 客户端依赖
    pub client: ClientDeps,
}

impl std::fmt::Debug for ModuleDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModuleDeps")
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

/// 认证凭据（`AuthCredentials`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AuthCredentials {
    /// 用户名
    pub username: Option<String>,
    /// 密码
    pub password: Option<String>,
    /// 一次性密码
    pub mfa_code: Option<String>,
    /// 授权码
    pub code: Option<String>,
    /// 认证类型
    pub grant_type: String,
    /// 认证令牌（输出）
    pub token: Option<String>,
    /// 认证渠道（输出）
    pub channel: Option<String>,
    /// 服务名称（输出）
    pub service: Option<String>,
}

/// 认证拦截事件数据（`AuthInterceptCredentials`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuthInterceptCredentials {
    /// 用户名
    pub username: Option<String>,
    /// 认证渠道
    pub channel: String,
    /// 服务名称
    pub service: String,
    /// 认证状态
    pub status: String,
    /// 认证令牌
    pub token: Option<String>,
    /// 拦截源
    pub source: String,
    /// 是否取消认证
    pub cancel: bool,
}

/// `media_exists` 所需的识别信息（`MediaInfo` 的相关字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistsQuery {
    /// 媒体类型
    pub kind: MediaType,
    /// 标题
    pub title: Option<String>,
    /// 年份
    pub year: Option<String>,
    /// 媒体来源
    pub media_source: Option<MediaSource>,
    /// 来源 ID
    pub media_id: Option<String>,
}

impl ExistsQuery {
    /// `MediaInfo.title_year`。
    #[must_use]
    pub fn title_year(&self) -> String {
        let title = self.title.clone().unwrap_or_else(|| "None".to_owned());
        match self.year.as_deref().filter(|y| !y.is_empty()) {
            Some(year) => format!("{title} ({year})"),
            None => title,
        }
    }
}

/// 剧集查询失败且要求抛出时的错误（`MediaServerQueryError`）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct MediaServerQueryError(pub String);

/// 按名称索引、保持插入顺序的映射（Python `dict`，同名键原位替换）。
type Named<T> = Vec<(Option<String>, T)>;

fn named_put<T>(items: &mut Named<T>, name: Option<String>, value: T) {
    match items.iter_mut().find(|(n, _)| *n == name) {
        Some(slot) => slot.1 = value,
        None => items.push((name, value)),
    }
}

#[derive(Debug, Default)]
struct ModuleState {
    configs: Named<MediaServerConf>,
    instances: Named<Arc<Emby>>,
    init_errors: Named<String>,
}

/// Emby 媒体服务器模块。
pub struct EmbyModule {
    deps: ModuleDeps,
    state: RwLock<ModuleState>,
}

impl std::fmt::Debug for EmbyModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbyModule")
            .field("deps", &self.deps)
            .finish_non_exhaustive()
    }
}

impl EmbyModule {
    /// 创建模块（尚未读取配置）。
    #[must_use]
    pub fn new(deps: ModuleDeps) -> Self {
        Self {
            deps,
            state: RwLock::new(ModuleState::default()),
        }
    }

    /// 模块名称（`get_name`）。
    #[must_use]
    pub fn get_name() -> &'static str {
        MODULE_NAME
    }

    /// 模块优先级（`get_priority`）。
    #[must_use]
    pub fn get_priority() -> i32 {
        1
    }

    fn read<T>(&self, f: impl FnOnce(&ModuleState) -> T) -> T {
        f(&self.state.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// `init_module`：按 `MediaServers` 中已启用的 `emby` 配置构造实例。单条配置失败记入初始化错误；
    /// 有配置但全部失败时返回首个错误（状态仍已更新）。
    ///
    /// # Errors
    ///
    /// 全部已启用配置都初始化失败时返回首个错误。
    pub async fn init_module(&self) -> Result<(), InitError> {
        let mut configs: Named<MediaServerConf> = Vec::new();
        for conf in parse_mediaserver_configs(&(self.deps.config_reader)()) {
            if conf.kind.as_deref() == Some(SERVICE_NAME) && conf.is_enabled() {
                named_put(&mut configs, conf.name.clone(), conf);
            }
        }
        let mut instances: Named<Arc<Emby>> = Vec::new();
        let mut init_errors: Named<String> = Vec::new();
        let mut first_error = None;
        for (_, conf) in &configs {
            let result = Emby::new(
                conf.config.as_ref(),
                conf.sync_libraries.clone(),
                (self.deps.superuser)(),
                self.deps.client.clone(),
            )
            .await;
            match result {
                Ok(client) => named_put(&mut instances, conf.name.clone(), Arc::new(client)),
                Err(err) => {
                    tracing::error!(
                        "初始化 {SERVICE_NAME} 服务实例 {} 失败：{}",
                        conf.name.as_deref().unwrap_or("<未命名>"),
                        err.message
                    );
                    named_put(&mut init_errors, conf.name.clone(), err.message.clone());
                    first_error.get_or_insert(err);
                }
            }
        }
        let fail = !configs.is_empty() && instances.is_empty();
        {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            state.configs = configs;
            state.instances = instances;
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
        self.read(|s| s.init_errors.clone())
    }

    /// 全部实例：（配置名, 客户端）。
    #[must_use]
    pub fn get_instances(&self) -> Vec<(Option<String>, Arc<Emby>)> {
        self.read(|s| s.instances.clone())
    }

    /// 默认配置名称：本类型已启用配置中的第一个（媒体服务器配置没有默认标记）。
    #[must_use]
    pub fn get_default_config_name(&self) -> Option<String> {
        self.read(|s| s.configs.first().and_then(|(name, _)| name.clone()))
    }

    /// 指定名称（空为默认）的实例。
    #[must_use]
    pub fn get_instance(&self, name: Option<&str>) -> Option<Arc<Emby>> {
        let instances = self.get_instances();
        if instances.is_empty() {
            return None;
        }
        let name = match name.filter(|n| !n.is_empty()) {
            Some(name) => name.to_owned(),
            None => self.get_default_config_name()?,
        };
        instances
            .into_iter()
            .find(|(n, _)| n.as_deref() == Some(name.as_str()))
            .map(|(_, client)| client)
    }

    /// `webhook_parser`：`args.source` 指定实例时只交给该实例，否则返回首个成功解析的结果。
    ///
    /// # Errors
    ///
    /// 实例解析时抛出的异常向上传播。
    pub async fn webhook_parser(
        &self,
        form: Option<&Value>,
        args: &Map<String, Value>,
    ) -> PyResult<Option<WebhookEventInfo>> {
        let source = args.get("source").filter(|s| truthy(s));
        if let Some(source) = source {
            let Some(server) = source.as_str().and_then(|s| self.get_instance(Some(s))) else {
                return Ok(None);
            };
            let mut result = server.get_webhook_message(form, args).await?;
            if let Some(info) = result.as_mut() {
                info.server_name = Some(py_str(source));
            }
            return Ok(result);
        }
        for (_, server) in self.get_instances() {
            if let Some(result) = server.get_webhook_message(form, args).await? {
                return Ok(Some(result));
            }
        }
        Ok(None)
    }

    /// `media_statistic`：指定实例或全部实例的媒体与用户数量；指定实例不存在时为 `None`。
    pub async fn media_statistic(&self, server: Option<&str>) -> Option<Vec<Statistic>> {
        let servers = match server.filter(|s| !s.is_empty()) {
            Some(name) => vec![self.get_instance(Some(name))?],
            None => self.get_instances().into_iter().map(|(_, s)| s).collect(),
        };
        let mut statistics = Vec::new();
        for server in servers {
            let mut statistic = server.get_medias_count().await;
            statistic.user_count = server.get_user_count().await;
            statistics.push(statistic);
        }
        Some(statistics)
    }

    /// `mediaserver_librarys`。
    ///
    /// # Errors
    ///
    /// 同 [`Emby::get_librarys`]。
    pub async fn mediaserver_librarys(
        &self,
        server: Option<&str>,
        username: Option<&str>,
        hidden: bool,
        query: Option<&MediaServerQueryOptions>,
    ) -> PyResult<Option<Vec<MediaServerLibrary>>> {
        match self.get_instance(server) {
            Some(server) => server.get_librarys(username, hidden, query).await,
            None => Ok(None),
        }
    }

    /// `mediaserver_items`：媒体库条目游标；实例不存在时为 `None`。
    #[must_use]
    pub fn mediaserver_items(
        &self,
        server: Option<&str>,
        library_id: Value,
        start_index: Option<i64>,
        limit: Option<i64>,
        query: Option<MediaServerQueryOptions>,
    ) -> Option<ItemsCursor> {
        self.get_instance(server)
            .map(|server| server.get_items(library_id, start_index, limit, query))
    }

    /// `mediaserver_items_count`。
    pub async fn mediaserver_items_count(
        &self,
        server: Option<&str>,
        library_id: &Value,
    ) -> Option<i64> {
        self.get_instance(server)?
            .get_items_count(library_id, "Movie,Series")
            .await
    }

    /// `mediaserver_iteminfo`。
    pub async fn mediaserver_iteminfo(
        &self,
        server: Option<&str>,
        item_id: &str,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<MediaServerItem> {
        self.get_instance(server)?
            .get_iteminfo(item_id, query)
            .await
    }

    /// `mediaserver_tv_episodes`：按季组织的集号；实例不存在时为 `None`，无数据或查询失败时为空列表。
    pub async fn mediaserver_tv_episodes(
        &self,
        server: Option<&str>,
        item_id: &Value,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<Vec<MediaServerSeasonInfo>> {
        let server = self.get_instance(server)?;
        let item_id = (!item_id.is_null()).then(|| py_str(item_id));
        let (_, seasons) = server
            .get_tv_episodes(item_id.as_deref(), None, None, None, None, None, query)
            .await;
        Some(
            seasons
                .unwrap_or_default()
                .into_iter()
                .map(|(season, episodes)| MediaServerSeasonInfo {
                    season: Some(season),
                    episodes: Some(episodes),
                })
                .collect(),
        )
    }

    /// `mediaserver_playing`：继续观看列表。
    pub async fn mediaserver_playing(
        &self,
        server: Option<&str>,
        count: Option<i64>,
        username: Option<&str>,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<Vec<MediaServerPlayItem>> {
        self.get_instance(server)?
            .get_resume(count, username, query)
            .await
    }

    /// `mediaserver_season_episode_ids`：集号到分集条目 ID。
    pub async fn mediaserver_season_episode_ids(
        &self,
        server: Option<&str>,
        item_id: &Value,
        season: i64,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<Vec<(i64, String)>> {
        let server = self.get_instance(server)?;
        Some(
            server
                .get_season_episode_ids(&py_str(item_id), season, query)
                .await,
        )
    }

    /// `mediaserver_latest`：最近入库列表。
    pub async fn mediaserver_latest(
        &self,
        server: Option<&str>,
        count: Option<i64>,
        username: Option<&str>,
        query: Option<&MediaServerQueryOptions>,
    ) -> Option<Vec<MediaServerPlayItem>> {
        self.get_instance(server)?
            .get_latest(count, username, query)
            .await
    }

    /// `user_authenticate`：以媒体服务器用户辅助认证，成功时返回写入渠道、服务名和令牌的凭据。
    pub async fn user_authenticate(
        &self,
        credentials: &AuthCredentials,
        service_name: Option<&str>,
    ) -> Option<AuthCredentials> {
        if credentials.grant_type != "password" {
            return None;
        }
        let servers: Vec<(Option<String>, Arc<Emby>)> = match service_name.filter(|s| !s.is_empty())
        {
            Some(name) => self
                .get_instance(Some(name))
                .map(|server| (Some(name.to_owned()), server))
                .into_iter()
                .collect(),
            None => self.get_instances(),
        };
        for (name, server) in servers {
            let event = AuthInterceptCredentials {
                username: credentials.username.clone(),
                channel: MODULE_NAME.to_owned(),
                service: name.clone().unwrap_or_default(),
                status: "triggered".to_owned(),
                token: None,
                source: "未知拦截源".to_owned(),
                cancel: false,
            };
            if (self.deps.auth_intercept)(&event).is_some_and(|data| data.cancel) {
                continue;
            }
            let token = server
                .authenticate(
                    credentials.username.as_deref().unwrap_or_default(),
                    credentials.password.as_deref().unwrap_or_default(),
                )
                .await;
            if let Some(token) = token {
                let mut result = credentials.clone();
                result.channel = Some(MODULE_NAME.to_owned());
                result.service = name;
                result.token = Some(token);
                return Some(result);
            }
        }
        None
    }

    /// `media_exists`：判断媒体是否已入库。
    ///
    /// 电视剧分支区分查询失败（`(None, None)`）与未找到（空映射）：查询失败的服务器不视为缺失；
    /// `raise_on_query_failure` 为真且没有服务器确认存在时返回 [`MediaServerQueryError`]。
    ///
    /// # Errors
    ///
    /// 见上。
    pub async fn media_exists(
        &self,
        mediainfo: &ExistsQuery,
        itemid: Option<&str>,
        server: Option<&str>,
        query: Option<&MediaServerQueryOptions>,
        raise_on_query_failure: bool,
    ) -> Result<Option<ExistMediaInfo>, MediaServerQueryError> {
        let servers: Vec<(Option<String>, Option<Arc<Emby>>)> =
            match server.filter(|s| !s.is_empty()) {
                Some(name) => vec![(Some(name.to_owned()), self.get_instance(Some(name)))],
                None => self
                    .get_instances()
                    .into_iter()
                    .map(|(name, s)| (name, Some(s)))
                    .collect(),
            };
        let title_year = mediainfo.title_year();
        let year = mediainfo.year.as_deref().map(StrOrInt::from);
        let mut itemid = itemid.map(str::to_owned);
        let mut failed_servers: Vec<String> = Vec::new();
        for (name, service) in servers {
            let Some(service) = service else {
                continue;
            };
            let label = name.clone().unwrap_or_else(|| "None".to_owned());
            if mediainfo.kind == MediaType::Movie {
                if let Some(id) = itemid.as_deref().filter(|i| !i.is_empty())
                    && let Some(movie) = service.get_iteminfo(id, query).await
                {
                    tracing::info!("媒体库 {label} 中找到了 {:?}", movie.title);
                    return Ok(Some(ExistMediaInfo {
                        kind: MediaType::Movie,
                        seasons: Vec::new(),
                        server_type: SERVICE_NAME.to_owned(),
                        server: name,
                        itemid: movie.item_id,
                    }));
                }
                let movies = service
                    .get_movies(
                        mediainfo.title.as_deref(),
                        year.as_ref(),
                        mediainfo.media_source,
                        mediainfo.media_id.as_deref(),
                        query,
                    )
                    .await;
                match movies.filter(|m| !m.is_empty()) {
                    None => tracing::info!("{title_year} 没有在媒体库 {label} 中"),
                    Some(movies) => {
                        tracing::info!("媒体库 {label} 中找到了 {} 个条目", movies.len());
                        return Ok(Some(ExistMediaInfo {
                            kind: MediaType::Movie,
                            seasons: Vec::new(),
                            server_type: SERVICE_NAME.to_owned(),
                            server: name,
                            itemid: movies[0].item_id.clone(),
                        }));
                    }
                }
            } else {
                let (found_id, seasons) = service
                    .get_tv_episodes(
                        itemid.as_deref(),
                        mediainfo.title.as_deref(),
                        year.as_ref(),
                        mediainfo.media_source,
                        mediainfo.media_id.as_deref(),
                        None,
                        query,
                    )
                    .await;
                // Python 用返回值覆盖了 itemid 变量，后续服务器沿用它
                itemid = found_id;
                match seasons {
                    None => {
                        failed_servers.push(label.clone());
                        tracing::warn!("{title_year} 查询媒体库 {label} 失败，无法确认是否已入库");
                    }
                    Some(seasons) if seasons.is_empty() => {
                        tracing::info!("{title_year} 没有在媒体库 {label} 中");
                    }
                    Some(seasons) => {
                        tracing::info!(
                            "{title_year} 在媒体库 {label} 中找到 了这些季集：{seasons:?}"
                        );
                        return Ok(Some(ExistMediaInfo {
                            kind: MediaType::Tv,
                            seasons,
                            server_type: SERVICE_NAME.to_owned(),
                            server: name,
                            itemid,
                        }));
                    }
                }
            }
        }
        if !failed_servers.is_empty() && raise_on_query_failure {
            return Err(MediaServerQueryError(format!(
                "媒体库查询失败，未能确认 {title_year} 是否已入库：{}",
                failed_servers.join(", ")
            )));
        }
        Ok(None)
    }

    /// `scheduler_job`：对失活实例重连。
    pub async fn scheduler_job(&self) {
        for (name, server) in self.get_instances() {
            if server.is_inactive() {
                tracing::info!(
                    "{MODULE_NAME}服务器 {} 连接断开，尝试重连 ...",
                    name.as_deref().unwrap_or("None")
                );
                server.reconnect().await;
            }
        }
    }

    /// `test`：初始化错误优先；没有实例时为 `None`；遇到首个不可用实例返回失败。
    pub async fn test(&self) -> Option<(bool, String)> {
        if let Some((name, error)) = self.get_init_errors().into_iter().next() {
            let name = name
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "未命名".to_owned());
            return Some((
                false,
                format!("初始化{MODULE_NAME}服务器失败：{name}（{error}）"),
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
            if !server.get_user(None).await.is_some_and(|u| truthy(&u)) {
                return Some((
                    false,
                    format!(
                        "无法连接{MODULE_NAME}服务器：{}",
                        name.as_deref().unwrap_or("None")
                    ),
                ));
            }
        }
        Some((true, String::new()))
    }
}
