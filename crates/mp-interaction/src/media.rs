//! 聊天里的媒体交互：搜索、订阅、洗版、选择资源与下载目录（Python `app/chain/interaction.py` 的
//! `MediaInteractionChain`）。
//!
//! 搜索、下载、订阅由 [`MediaActions`] 接到现有实现，这里只负责会话、选择与提示。

use std::sync::Arc;

use mp_download::batch::{NoExists, NotExistMediaInfo};
use mp_download::records::build_media_key;
use mp_download::submission::DownloadContext;
use mp_download::submission::context::media_title_year;
use mp_download::submission::identity::{
    ConvertedIdentity, available_tmdb_seasons, explicit_meta_seasons,
};
use mp_message::Message;
use mp_message::message::Cards;
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_notify::py;
use mp_recognize::MediaInfo;
use mp_runtime::clock::Clock;
use mp_runtime::event::BoxFuture;
use serde_json::{Map, Value, json};

use crate::cards::{media_card, torrent_card};
use crate::context::{ChatChannel, Context};
use crate::gateway::Gateway;
use crate::store::{Session, SessionStore};
use crate::title::{is_link, is_media_title_like};
use crate::view::{Page, button, number};

const PAGE_SIZE: usize = 8;
/// 每行按钮数（Telegram）。
const BUTTONS_PER_ROW: usize = 4;
const AUTO_DIRECTORY: &str = "自动匹配目录";
const INVALID: &str = "输入有误！";

/// 可选的下载目录。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DownloadDir {
    /// 名称。
    pub name: String,
    /// 保存位置（`<storage>:<path>` 或本地路径）；为空表示由系统自动匹配。
    pub save_path: Option<String>,
}

impl DownloadDir {
    fn label(&self) -> String {
        let path = self.save_path.as_deref().unwrap_or_default();
        match (self.name.as_str(), path) {
            ("", "") => "下载目录".into(),
            ("", path) => path.into(),
            (name, path) if path.is_empty() || name == path => name.into(),
            (name, path) => format!("{name} ({path})"),
        }
    }
}

/// 下载的发起人与去向。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DownloadRequest {
    /// 渠道。
    pub channel: Option<String>,
    /// 渠道实例。
    pub source: Option<String>,
    /// 渠道内的用户标识。
    pub userid: Value,
    /// 任务归属的用户名。
    pub username: Option<String>,
    /// 保存位置；为空时自动匹配。
    pub save_path: Option<String>,
}

/// 新增订阅的内容。
#[derive(Debug, Clone, PartialEq)]
pub struct SubscribeRequest {
    /// 目标媒体。
    pub media: MediaInfo,
    /// 季号。
    pub season: Option<i64>,
    /// 渠道。
    pub channel: Option<String>,
    /// 渠道实例。
    pub source: Option<String>,
    /// 渠道内的用户标识文本。
    pub userid: String,
    /// 订阅归属的用户名。
    pub username: Option<String>,
    /// 其余设置：`best_version`、`state`、`note`。
    pub options: Map<String, Value>,
}

/// 标题的识别结果与搜索到的媒体。
pub type Found = (Option<MetaInfo>, Vec<MediaInfo>);

/// 媒体交互用到的业务能力。
pub trait MediaActions: Send + Sync {
    /// 识别标题并搜索媒体（`MediaChain.search`）。
    fn search_media<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Found, String>>;
    /// 媒体库中是否已完整存在，以及缺少的季集。
    fn missing<'a>(
        &'a self,
        meta: &'a MetaInfo,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, Result<(bool, NoExists), String>>;
    /// 重新识别同一媒体，补齐季集信息。
    fn recognize<'a>(&'a self, media: &'a MediaInfo) -> BoxFuture<'a, Option<MediaInfo>>;
    /// 搜索资源并按优先级排序。
    fn search_resources<'a>(
        &'a self,
        media: &'a MediaInfo,
        no_exists: &'a NoExists,
    ) -> BoxFuture<'a, Result<Vec<DownloadContext>, String>>;
    /// 识别来源为 TMDB 时，把其他来源的身份转换过去；不需要或不能转换时为 `None`。
    fn convert<'a>(
        &'a self,
        meta: &'a MetaInfo,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, Option<ConvertedIdentity>>;
    /// 下载用户选中的资源；失败由下载链通知用户。
    fn download<'a>(
        &'a self,
        context: DownloadContext,
        request: &'a DownloadRequest,
    ) -> BoxFuture<'a, Result<(), String>>;
    /// 自动择优下载，返回已提交的资源与仍缺少的季集。
    fn batch_download<'a>(
        &'a self,
        contexts: Vec<DownloadContext>,
        no_exists: NoExists,
        request: &'a DownloadRequest,
    ) -> BoxFuture<'a, Result<(Vec<DownloadContext>, NoExists), String>>;
    /// 新增订阅；结果由订阅链通知用户。
    fn subscribe(&self, request: SubscribeRequest) -> BoxFuture<'_, Result<(), String>>;
    /// 适用于该媒体的下载目录，按优先级排列。
    fn download_dirs<'a>(
        &'a self,
        media: Option<&'a MediaInfo>,
    ) -> BoxFuture<'a, Result<Vec<DownloadDir>, String>>;
    /// 个人设置里绑定了该渠道标识的用户名。
    fn bound_user<'a>(
        &'a self,
        channel: ChatChannel,
        userid: &'a str,
    ) -> BoxFuture<'a, Option<String>>;
    /// 标题识别选项。
    fn parse_options(&self) -> Arc<ParseOptions>;
    /// 资源页面的地址；没有配置外部地址时为 `None`。
    fn resource_url(&self) -> Option<String>;
    /// 自动下载的用户（`AUTO_DOWNLOAD_USER`）。
    fn auto_download_user(&self) -> Option<String>;
}

/// 渠道成员的身份；管理员与网页用户不限制能力。
#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    /// 归属的用户名。
    pub name: String,
    /// 能力。
    pub permissions: Value,
}

/// 能力。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Search,
    Subscribe,
    Download,
}

impl Scope {
    fn key(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Subscribe => "subscribe",
            Self::Download => "download",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Search => "搜索",
            Self::Subscribe => "订阅",
            Self::Download => "下载",
        }
    }

    fn allowed(self, member: Option<&Member>) -> bool {
        member.is_none_or(|member| member.permissions.get(self.key()) == Some(&Value::Bool(true)))
    }
}

/// 用户想做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// 搜索缺少的资源。
    Search,
    /// 无论是否已有都搜索。
    ReSearch,
    Subscribe,
    /// 洗版订阅。
    ReSubscribe,
}

impl Action {
    fn scope(self) -> Scope {
        match self {
            Self::Search | Self::ReSearch => Scope::Search,
            Self::Subscribe | Self::ReSubscribe => Scope::Subscribe,
        }
    }
}

/// 等待选择目录的下载。
#[derive(Debug)]
enum Pending {
    Single(Box<DownloadContext>),
    Auto(Option<NoExists>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Media,
    Torrent,
    Directory,
}

/// 媒体会话的状态。
#[derive(Debug)]
pub struct MediaState {
    action: Action,
    phase: Phase,
    page: usize,
    title: String,
    meta: MetaInfo,
    medias: Vec<MediaInfo>,
    current: Option<MediaInfo>,
    torrents: Vec<DownloadContext>,
    dirs: Vec<DownloadDir>,
    pending: Option<Pending>,
    torrent_page: usize,
}

impl MediaState {
    fn count(&self) -> usize {
        match self.phase {
            Phase::Media => self.medias.len(),
            Phase::Torrent => self.torrents.len(),
            Phase::Directory => self.dirs.len(),
        }
    }

    fn page(&self) -> Page {
        Page::new(self.count(), self.page, PAGE_SIZE)
    }
}

/// 解析后的按钮回调（`parse_callback`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Callback {
    /// 会话编号；旧格式没有。
    pub id: Option<String>,
    /// 动作。
    pub action: String,
    /// 本页第几项。
    pub index: Option<usize>,
}

fn index(text: &str) -> Option<usize> {
    number(text).map(|value| usize::try_from(value).unwrap_or(usize::MAX))
}

/// 媒体交互的按钮回调；其他回调为 `None`。
#[must_use]
pub fn parse_callback(data: &str) -> Option<Callback> {
    if data.starts_with("media:") {
        let mut parts = data.split(':').skip(1);
        let (id, action) = (parts.next()?, parts.next()?);
        return Some(Callback {
            id: Some(id.to_owned()).filter(|id| !id.is_empty()),
            action: action.to_owned(),
            index: parts.next().and_then(index),
        });
    }
    let legacy = |action: &str, index| Callback {
        id: None,
        action: action.to_owned(),
        index,
    };
    match data {
        "page_p" => return Some(legacy("page-prev", None)),
        "page_n" => return Some(legacy("page-next", None)),
        _ => {}
    }
    let (action, number) = data.split_once('_')?;
    matches!(action, "select" | "download")
        .then(|| index(number))
        .flatten()
        .map(|number| legacy(action, Some(number)))
}

/// 去掉开头的动作词与其后的冒号、空白。
fn after<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(word)?;
    Some(rest.trim_start_matches(|c| matches!(c, ':' | '：') || py::is_py_space(c)))
}

/// 从文本识别动作与媒体名称（`_resolve_action`）。
fn resolve_action(text: &str) -> Option<(Action, &str)> {
    if let Some(rest) = after(text, "订阅") {
        return Some((Action::Subscribe, rest));
    }
    if let Some(rest) = after(text, "洗版") {
        return Some((Action::ReSubscribe, rest));
    }
    if let Some(rest) = after(text, "搜索").or_else(|| after(text, "下载")) {
        return Some((Action::ReSearch, rest));
    }
    (!is_link(text) && is_media_title_like(text)).then_some((Action::Search, text))
}

/// 本次操作的发起人。
#[derive(Clone, Copy)]
struct Actor<'a> {
    context: &'a Context,
    member: Option<&'a Member>,
}

impl Actor<'_> {
    /// 下载任务归属的用户名。
    fn owner(&self) -> Option<String> {
        self.member
            .map(|member| member.name.clone())
            .or_else(|| self.context.username.clone())
    }

    fn download(&self, save_path: Option<String>) -> DownloadRequest {
        DownloadRequest {
            channel: self
                .context
                .channel
                .map(|channel| channel.value().to_owned()),
            source: self.context.source.clone(),
            userid: self.context.userid.clone(),
            username: self.owner(),
            save_path,
        }
    }
}

/// 媒体交互。
pub struct MediaInteraction {
    gateway: Arc<dyn Gateway>,
    actions: Arc<dyn MediaActions>,
    store: SessionStore<MediaState>,
}

impl std::fmt::Debug for MediaInteraction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaInteraction").finish_non_exhaustive()
    }
}

type Outcome = Result<(), String>;

impl MediaInteraction {
    /// 创建。
    #[must_use]
    pub fn new(
        gateway: Arc<dyn Gateway>,
        actions: Arc<dyn MediaActions>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            gateway,
            actions,
            store: SessionStore::new(clock),
        }
    }

    /// 会话表。
    #[must_use]
    pub fn store(&self) -> &SessionStore<MediaState> {
        &self.store
    }

    async fn say(&self, context: &Context, title: impl Into<String>) {
        self.gateway.post(context.reply(title)).await;
    }

    /// 没有该能力时提示用户并返回 `false`。
    async fn require(&self, actor: Actor<'_>, scope: Scope) -> bool {
        if scope.allowed(actor.member) {
            return true;
        }
        let title = format!(
            "当前渠道成员未获授权使用{}能力，请联系管理员调整权限",
            scope.label()
        );
        self.say(actor.context, title).await;
        false
    }

    /// 处理按钮回调；动作无法识别时返回 `false`。
    ///
    /// # Errors
    ///
    /// 业务处理出错。
    pub async fn callback(
        &self,
        context: &Context,
        callback: &Callback,
        member: Option<&Member>,
    ) -> Result<bool, String> {
        let session = match &callback.id {
            Some(id) => self.store.find(id, context),
            None => self.store.current(context),
        };
        let Some(session) = session else {
            self.say(context, "交互已失效，请重新搜索或订阅").await;
            return Ok(true);
        };
        let actor = Actor { context, member };
        match callback.action.as_str() {
            "page-prev" => self.turn(context, &session, false).await,
            "page-next" => self.turn(context, &session, true).await,
            "select" => self.select_media(actor, &session, callback.index).await?,
            "download" => {
                self.select_torrent(actor, &session, callback.index).await?;
            }
            "download-dir" => {
                self.select_directory(actor, &session, callback.index)
                    .await?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// 处理文本；不像媒体操作时返回 `false`。
    ///
    /// # Errors
    ///
    /// 业务处理出错。
    pub async fn text(
        &self,
        context: &Context,
        text: &str,
        member: Option<&Member>,
    ) -> Result<bool, String> {
        // 文本不是对某条消息的操作，结果另发新消息。
        let context = &context.detached();
        let session = self.store.current(context);
        let text = py::strip(text);
        let word = text.to_lowercase();
        let word = word.as_str();
        if let Some(session) = &session
            && matches!(word, "退出" | "关闭" | "q" | "quit" | "exit")
        {
            self.store.remove(session);
            self.say(context, "媒体交互已结束").await;
            return Ok(true);
        }
        let actor = Actor { context, member };
        let turn = match word {
            "p" | "prev" | "上一页" => Some(false),
            "n" | "next" | "下一页" => Some(true),
            _ => None,
        };
        let chosen = index(text);
        if turn.is_some() || chosen.is_some() {
            let Some(session) = session else {
                self.say(context, INVALID).await;
                return Ok(true);
            };
            if let Some(forward) = turn {
                self.turn(context, &session, forward).await;
                return Ok(true);
            }
            let phase = session.state.lock().await.phase;
            match phase {
                Phase::Media => self.select_media(actor, &session, chosen).await?,
                Phase::Torrent => self.select_torrent(actor, &session, chosen).await?,
                Phase::Directory => self.select_directory(actor, &session, chosen).await?,
            }
            return Ok(true);
        }
        let Some((action, keyword)) = resolve_action(text) else {
            return Ok(false);
        };
        self.start(actor, action, keyword).await?;
        Ok(true)
    }

    async fn turn(&self, context: &Context, session: &Session<MediaState>, forward: bool) {
        let mut state = session.state.lock().await;
        let page = state.page();
        if forward && !page.has_next() {
            self.say(context, "已经是最后一页了！").await;
            return;
        }
        if !forward && page.index == 0 {
            self.say(context, "已经是第一页了！").await;
            return;
        }
        state.page = if forward {
            page.index + 1
        } else {
            page.index - 1
        };
        self.render(context, &session.id, &mut state).await;
    }

    async fn start(&self, actor: Actor<'_>, action: Action, keyword: &str) -> Outcome {
        if !self.require(actor, action.scope()).await {
            return Ok(());
        }
        let context = actor.context;
        let (meta, medias) = self.actions.search_media(keyword).await?;
        let Some((meta, title)) = meta
            .map(|meta| {
                let name = meta.name();
                (meta, name)
            })
            .filter(|(_, name)| !name.is_empty())
        else {
            self.say(context, "无法识别输入内容！").await;
            return Ok(());
        };
        if medias.is_empty() {
            let title = format!("{title} 没有找到对应的媒体信息！");
            self.say(context, title).await;
            return Ok(());
        }
        tracing::info!("搜索到 {} 条相关媒体信息", medias.len());
        let session = self.store.create(
            context,
            MediaState {
                action,
                phase: Phase::Media,
                page: 0,
                title,
                meta,
                medias,
                current: None,
                torrents: Vec::new(),
                dirs: Vec::new(),
                pending: None,
                torrent_page: 0,
            },
        );
        let mut state = session.state.lock().await;
        self.render(context, &session.id, &mut state).await;
        Ok(())
    }

    /// 本页第 `chosen` 项在全部条目中的位置，从 1 开始计数；超出范围时提示并返回 `None`。
    async fn pick(
        &self,
        context: &Context,
        state: &mut MediaState,
        chosen: Option<usize>,
    ) -> Option<usize> {
        let page = state.page();
        state.page = page.index;
        let shown = PAGE_SIZE.min(state.count() - page.index * PAGE_SIZE);
        match chosen {
            Some(chosen) if (1..=shown).contains(&chosen) => {
                Some(page.index * PAGE_SIZE + chosen - 1)
            }
            _ => {
                self.say(context, INVALID).await;
                None
            }
        }
    }

    async fn select_media(
        &self,
        actor: Actor<'_>,
        session: &Session<MediaState>,
        chosen: Option<usize>,
    ) -> Outcome {
        let mut state = session.state.lock().await;
        if state.phase != Phase::Media {
            self.say(actor.context, "媒体选择已结束，请使用当前资源列表")
                .await;
            return Ok(());
        }
        let Some(position) = self.pick(actor.context, &mut state, chosen).await else {
            return Ok(());
        };
        let media = state.medias[position].clone();
        state.current = Some(media.clone());
        let action = state.action;
        if !self.require(actor, action.scope()).await {
            return Ok(());
        }
        match action {
            Action::Search | Action::ReSearch => {
                self.search_resources(actor, session, &mut state, media)
                    .await
            }
            Action::Subscribe | Action::ReSubscribe => {
                let meta = state.meta.clone();
                drop(state);
                self.subscribe(actor, &meta, media, action == Action::ReSubscribe)
                    .await
            }
        }
    }

    async fn subscribe(
        &self,
        actor: Actor<'_>,
        meta: &MetaInfo,
        media: MediaInfo,
        best_version: bool,
    ) -> Outcome {
        if !best_version && self.actions.missing(meta, &media).await?.0 {
            let title = format!(
                "【{}{} 媒体库中已存在，如需洗版请发送：洗版 XXX】",
                media_title_year(&media),
                meta.sea()
            );
            self.say(actor.context, title).await;
            return Ok(());
        }
        let options = Map::from_iter([("best_version".to_owned(), json!(best_version))]);
        self.add_subscribe(actor, media, meta.begin_season, options)
            .await
    }

    async fn add_subscribe(
        &self,
        actor: Actor<'_>,
        media: MediaInfo,
        season: Option<i64>,
        options: Map<String, Value>,
    ) -> Outcome {
        let context = actor.context;
        let userid = context.user_text();
        let username = match (actor.member, context.channel) {
            (Some(member), _) => Some(member.name.clone()),
            (None, Some(channel)) => self.actions.bound_user(channel, &userid).await,
            (None, None) => None,
        };
        let request = SubscribeRequest {
            media,
            season,
            channel: context.channel.map(|channel| channel.value().to_owned()),
            source: context.source.clone(),
            userid,
            username: username.or_else(|| context.username.clone()),
            options,
        };
        self.actions.subscribe(request).await
    }

    async fn search_resources(
        &self,
        actor: Actor<'_>,
        session: &Session<MediaState>,
        state: &mut MediaState,
        media: MediaInfo,
    ) -> Outcome {
        let context = actor.context;
        let label = media_title_year(&media);
        let sea = state.meta.sea();
        let (exists, mut no_exists) = self.actions.missing(&state.meta, &media).await?;
        let missing_only = state.action == Action::Search;
        if exists && missing_only {
            let title = format!(
                "【{label}{sea} 媒体库中已存在，如需重新下载请发送：搜索 名称 或 下载 名称】"
            );
            self.say(context, title).await;
            return Ok(());
        }
        if exists {
            no_exists = self.full_range(&state.meta, &media).await;
        }
        let lines = missing_lines(&media, &no_exists, missing_only);
        if !lines.is_empty() {
            self.say(context, format!("{label}：\n{}", lines.join("\n")))
                .await;
        }
        tracing::info!("开始搜索 {label} ...");
        let kind = media.media_type().map_or("未知", |kind| kind.as_str());
        self.say(context, format!("开始搜索 {kind} {label} ..."))
            .await;
        let contexts = self.actions.search_resources(&media, &no_exists).await?;
        let title = media.title().filter(|title| py::truthy(title));
        let title = title.map(py::py_str).unwrap_or_default();
        if contexts.is_empty() {
            self.say(context, format!("{title}{sea} 未搜索到需要的资源！"))
                .await;
            return Ok(());
        }
        state.phase = Phase::Torrent;
        state.page = 0;
        state.title = title;
        state.torrents = contexts;
        if self.auto_download_user(&context.userid) && Scope::Download.allowed(actor.member) {
            tracing::info!("用户在自动下载用户中，开始自动择优下载 ...");
            let pending = Pending::Auto(Some(no_exists));
            return self.download(actor, session, state, pending).await;
        }
        self.render(context, &session.id, state).await;
        Ok(())
    }

    /// `_should_auto_download`：名单按文本比较，整数形式的用户标识（Telegram）只有 `all` 能匹配，同 Python。
    fn auto_download_user(&self, userid: &Value) -> bool {
        self.actions.auto_download_user().is_some_and(|users| {
            users == "all"
                || userid
                    .as_str()
                    .is_some_and(|userid| users.split(',').any(|user| user == userid))
        })
    }

    async fn select_torrent(
        &self,
        actor: Actor<'_>,
        session: &Session<MediaState>,
        chosen: Option<usize>,
    ) -> Outcome {
        // 目录列表另发新消息，保留用户正在看的资源列表。
        let actor = Actor {
            context: &actor.context.detached(),
            ..actor
        };
        let mut state = session.state.lock().await;
        if state.phase != Phase::Torrent {
            self.say(actor.context, INVALID).await;
            return Ok(());
        }
        if !self.require(actor, Scope::Download).await {
            return Ok(());
        }
        let pending = if chosen == Some(0) {
            Pending::Auto(None)
        } else {
            let Some(position) = self.pick(actor.context, &mut state, chosen).await else {
                return Ok(());
            };
            let selected = state.torrents[position].clone();
            Pending::Single(Box::new(self.with_tmdb_identity(selected).await))
        };
        self.download(actor, session, &mut state, pending).await
    }

    /// 识别来源为 TMDB 时，把其他来源的候选换成 TMDB 身份，并保留原来源。
    async fn with_tmdb_identity(&self, mut context: DownloadContext) -> DownloadContext {
        if let (Some(meta), Some(media)) = (&context.meta, &context.media)
            && convertible(media)
            && let Some(converted) = self.actions.convert(meta, media).await
        {
            context.meta = Some(converted.meta);
            context.media = Some(converted.media);
            context.origin_media = Some(converted.origin_media);
        }
        context
    }

    /// 有多个可用目录时先让用户选择，否则直接下载。
    async fn download(
        &self,
        actor: Actor<'_>,
        session: &Session<MediaState>,
        state: &mut MediaState,
        pending: Pending,
    ) -> Outcome {
        let media = match &pending {
            Pending::Single(context) => context.media.as_ref(),
            Pending::Auto(_) => state.current.as_ref(),
        };
        let mut dirs = self.actions.download_dirs(media).await?;
        if dirs.len() < 2 {
            return self.run_download(actor, state, pending, None).await;
        }
        dirs.insert(
            0,
            DownloadDir {
                name: AUTO_DIRECTORY.into(),
                save_path: None,
            },
        );
        state.torrent_page = state.page;
        state.phase = Phase::Directory;
        state.page = 0;
        state.dirs = dirs;
        state.pending = Some(pending);
        self.render(actor.context, &session.id, state).await;
        Ok(())
    }

    async fn select_directory(
        &self,
        actor: Actor<'_>,
        session: &Session<MediaState>,
        chosen: Option<usize>,
    ) -> Outcome {
        let mut state = session.state.lock().await;
        if state.phase != Phase::Directory {
            self.say(actor.context, INVALID).await;
            return Ok(());
        }
        if !self.require(actor, Scope::Download).await {
            return Ok(());
        }
        let Some(position) = self.pick(actor.context, &mut state, chosen).await else {
            return Ok(());
        };
        let save_path = state.dirs[position].save_path.clone();
        state.phase = Phase::Torrent;
        state.page = state.torrent_page;
        state.dirs.clear();
        let Some(pending) = state.pending.take() else {
            self.say(actor.context, "下载操作已失效，请重新选择资源")
                .await;
            return Ok(());
        };
        self.run_download(actor, &state, pending, save_path).await
    }

    async fn run_download(
        &self,
        actor: Actor<'_>,
        state: &MediaState,
        pending: Pending,
        save_path: Option<String>,
    ) -> Outcome {
        let request = actor.download(save_path);
        match pending {
            Pending::Single(context) => self.actions.download(*context, &request).await,
            Pending::Auto(no_exists) => self.auto_download(actor, state, no_exists, &request).await,
        }
    }

    async fn auto_download(
        &self,
        actor: Actor<'_>,
        state: &MediaState,
        no_exists: Option<NoExists>,
        request: &DownloadRequest,
    ) -> Outcome {
        let Some(media) = state.current.clone() else {
            self.say(actor.context, "下载交互信息已失效，请重新搜索媒体")
                .await;
            return Ok(());
        };
        let mut batch = Batch {
            meta: state.meta.clone(),
            media,
            contexts: state.torrents.clone(),
            no_exists,
        };
        if convertible(&batch.media)
            && let Some(converted) = self.actions.convert(&batch.meta, &batch.media).await
        {
            batch.apply(converted);
        }
        let Batch {
            meta,
            media,
            contexts,
            no_exists,
        } = batch;
        let no_exists = match no_exists {
            Some(no_exists) => no_exists,
            None => match self.actions.missing(&meta, &media).await? {
                (true, _) => self.full_range(&meta, &media).await,
                (false, no_exists) => no_exists,
            },
        };
        let (downloads, left) = self
            .actions
            .batch_download(contexts, no_exists, request)
            .await?;
        let label = media_title_year(&media);
        if !downloads.is_empty() && left.is_empty() {
            tracing::info!("{label} 下载完成");
            return Ok(());
        }
        if !Scope::Subscribe.allowed(actor.member) {
            self.say(
                actor.context,
                "当前渠道成员未获授权使用订阅能力，未自动添加缺失订阅",
            )
            .await;
            return Ok(());
        }
        tracing::info!("{label} 未下载未完整，添加订阅 ...");
        let note = if !downloads.is_empty() && media.media_type() == Some(MediaType::Tv) {
            let episodes = downloads.iter().filter_map(|context| {
                let episode = context.meta.as_ref()?.begin_episode?;
                (episode != 0).then_some(episode)
            });
            json!(episodes.collect::<Vec<_>>())
        } else {
            Value::Null
        };
        let options = Map::from_iter([("state".to_owned(), json!("R")), ("note".to_owned(), note)]);
        self.add_subscribe(actor, media, meta.begin_season, options)
            .await
    }

    /// 已存在但用户仍要下载时，把目标季的全部集数当作缺少（`_get_noexits_info`）。
    async fn full_range(&self, meta: &MetaInfo, media: &MediaInfo) -> NoExists {
        if media.media_type() != Some(MediaType::Tv) {
            return NoExists::new();
        }
        let mut seasons = season_episodes(media);
        let recognized;
        let mut media = media;
        if seasons.is_empty() {
            let Some(info) = self.actions.recognize(media).await else {
                tracing::warn!("媒体信息识别失败，无法补充季集信息");
                return NoExists::new();
            };
            recognized = info;
            seasons = season_episodes(&recognized);
            media = &recognized;
            if seasons.is_empty() {
                tracing::warn!("媒体信息中没有季集信息");
                return NoExists::new();
            }
        }
        if let Some(begin) = meta.begin_season {
            seasons.retain(|(season, _)| *season == begin);
        }
        seasons.retain(|(_, episodes)| !episodes.is_empty());
        if seasons.is_empty() && meta.begin_season.is_some() {
            return NoExists::new();
        }
        let missing = seasons
            .into_iter()
            .map(|(season, episodes)| {
                let info = NotExistMediaInfo {
                    season: Some(season),
                    total_episode: i64::try_from(episodes.len()).ok(),
                    start_episode: episodes.first().copied(),
                    ..NotExistMediaInfo::default()
                };
                (season, info)
            })
            .collect();
        NoExists::from_iter([(media_key(media), missing)])
    }

    async fn render(&self, context: &Context, id: &str, state: &mut MediaState) {
        let page = state.page();
        state.page = page.index;
        let total = state.count();
        let buttons = context.buttons();
        let paged = total > PAGE_SIZE;
        let prefix = format!("media:{id}");
        let name = &state.title;
        let (title, action, text, link, cards) = match state.phase {
            Phase::Media => {
                let title = if buttons {
                    format!("【{name}】共找到{total}条相关信息，请选择操作")
                } else if paged {
                    format!(
                        "【{name}】共找到{total}条相关信息，请回复对应数字选择（p: 上一页 n: 下一页）"
                    )
                } else {
                    format!("【{name}】共找到{total}条相关信息，请回复对应数字选择")
                };
                let cards = page.slice(&state.medias).iter().map(media_card).collect();
                (title, "select", None, None, Some(Cards::Medias(cards)))
            }
            Phase::Torrent => {
                let title = if buttons {
                    format!("【{name}】共找到{total}条相关资源，请选择下载")
                } else {
                    let hint = if paged {
                        " p: 上一页 n: 下一页"
                    } else {
                        ""
                    };
                    format!(
                        "【{name}】共找到{total}条相关资源，请回复对应数字下载（0: 自动选择{hint}）"
                    )
                };
                let options = self.actions.parse_options();
                let cards = page
                    .slice(&state.torrents)
                    .iter()
                    .filter_map(|context| torrent_card(context, &options))
                    .collect();
                let link = self.actions.resource_url();
                (title, "download", None, link, Some(Cards::Torrents(cards)))
            }
            Phase::Directory => {
                let title = if buttons {
                    format!("【{name}】请选择下载目录")
                } else if paged {
                    format!("【{name}】请选择下载目录，请回复对应数字（p: 上一页 n: 下一页）")
                } else {
                    format!("【{name}】请选择下载目录，请回复对应数字")
                };
                let lines: Vec<String> = page
                    .slice(&state.dirs)
                    .iter()
                    .enumerate()
                    .map(|(index, dir)| format!("{}. {}", index + 1, dir.label()))
                    .collect();
                (title, "download-dir", Some(lines.join("\n")), None, None)
            }
        };
        let buttons = buttons.then(|| {
            let mut rows = Vec::new();
            if state.phase == Phase::Torrent {
                rows.push(json!([button(
                    "🤖 自动选择下载",
                    format!("{prefix}:download:0")
                )]));
            }
            let shown = PAGE_SIZE.min(total - page.index * PAGE_SIZE);
            let numbers: Vec<Value> = (1..=shown)
                .map(|index| button(index.to_string(), format!("{prefix}:{action}:{index}")))
                .collect();
            rows.extend(numbers.chunks(BUTTONS_PER_ROW).map(|row| json!(row)));
            if paged {
                rows.extend(page.navigation(&prefix));
            }
            json!(rows)
        });
        let message = Message {
            username: Value::Null,
            text,
            link,
            buttons,
            cards,
            ..context.reply(title)
        };
        self.gateway.post(context.in_place(message)).await;
    }
}

/// 有明确类型与非 TMDB 身份的媒体才需要转换。
fn convertible(media: &MediaInfo) -> bool {
    matches!(media.media_type(), Some(MediaType::Movie | MediaType::Tv))
        && media
            .identity()
            .is_some_and(|(source, _)| source != mp_recognize::identity::TMDB)
}

fn media_key(media: &MediaInfo) -> String {
    match media.identity() {
        Some((source, id)) => build_media_key(Some(&source), Some(&id)),
        None => build_media_key(None, None),
    }
}

/// 媒体信息里的季与集号。
fn season_episodes(media: &MediaInfo) -> Vec<(i64, Vec<i64>)> {
    let Some(Value::Object(seasons)) = media.get("seasons") else {
        return Vec::new();
    };
    seasons
        .iter()
        .filter_map(|(season, episodes)| {
            let episodes = episodes.as_array()?;
            let episodes = episodes.iter().filter_map(Value::as_i64).collect();
            Some((season.parse().ok()?, episodes))
        })
        .collect()
}

/// 搜索前告诉用户缺少哪些集，或目标季共有多少集。
fn missing_lines(media: &MediaInfo, no_exists: &NoExists, missing_only: bool) -> Vec<String> {
    let Some(seasons) = no_exists.get(&media_key(media)) else {
        return Vec::new();
    };
    seasons
        .iter()
        .map(|(season, info)| {
            let total = || {
                info.total_episode
                    .map_or_else(|| "None".to_owned(), |total| total.to_string())
            };
            if !missing_only {
                return format!("第 {season} 季总 {} 集", total());
            }
            let episodes = if info.episodes.is_empty() {
                total()
            } else {
                mp_search::episode::compact_numbers(&info.episodes)
            };
            format!("第 {season} 季缺失 {episodes} 集")
        })
        .collect()
}

/// 自动下载的一批候选。
struct Batch {
    meta: MetaInfo,
    media: MediaInfo,
    contexts: Vec<DownloadContext>,
    no_exists: Option<NoExists>,
}

impl Batch {
    /// 整批换成 TMDB 身份（`_prepare_auto_download_batch`）；季信息对不上时保持原身份。
    fn apply(&mut self, converted: ConvertedIdentity) {
        let ConvertedIdentity {
            meta,
            media,
            origin_media,
        } = converted;
        let identity = self.media.identity();
        let old_key = media_key(&self.media);
        let new_key = media_key(&media);
        let same = |context: &DownloadContext| {
            context.media.as_ref().and_then(MediaInfo::identity) == identity
        };
        if new_key.is_empty() || !self.seasons_supported(&media, &old_key, same) {
            tracing::warn!("交互自动下载转换后的 TMDB 季信息与候选或缺集不兼容，保留原身份");
            return;
        }
        let seasons = explicit_meta_seasons(&meta);
        let fill = match seasons.as_slice() {
            [season] if media.media_type() == Some(MediaType::Tv) => Some(*season),
            _ => None,
        };
        for context in &mut self.contexts {
            if !same(context) {
                continue;
            }
            context.media = Some(media.clone());
            context.origin_media = Some(origin_media.clone());
            if let (Some(season), Some(item)) = (fill, &mut context.meta)
                && explicit_meta_seasons(item).is_empty()
            {
                item.begin_season = Some(season);
                if item.total_season == 0 {
                    item.total_season = 1;
                }
            }
        }
        if let Some(no_exists) = &mut self.no_exists
            && no_exists.contains_key(&old_key)
        {
            *no_exists = std::mem::take(no_exists)
                .into_iter()
                .map(|(key, value)| {
                    let key = if key == old_key { new_key.clone() } else { key };
                    (key, value)
                })
                .collect();
        }
        self.meta = meta;
        self.media = media;
    }

    fn seasons_supported(
        &self,
        media: &MediaInfo,
        old_key: &str,
        same: impl Fn(&DownloadContext) -> bool,
    ) -> bool {
        if media.media_type() != Some(MediaType::Tv) {
            return true;
        }
        let available = available_tmdb_seasons(media, None);
        if available.is_empty() {
            return true;
        }
        let wanted = self
            .no_exists
            .as_ref()
            .and_then(|no_exists| no_exists.get(old_key));
        if wanted.is_some_and(|seasons| seasons.keys().any(|season| !available.contains(season))) {
            return false;
        }
        self.contexts
            .iter()
            .filter(|context| same(context))
            .filter_map(|context| context.meta.as_ref())
            .flat_map(explicit_meta_seasons)
            .all(|season| available.contains(&season))
    }
}
