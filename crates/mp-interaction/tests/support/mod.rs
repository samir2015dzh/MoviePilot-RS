//! 记录全部输出的替身：消息出口、成员授权与业务端口。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use jiff::{SignedDuration, Timestamp};
use mp_auth::store::UserRecord;
use mp_authorization::{AuthorizationError, Member as ChannelMember, Principal};
use mp_download::batch::{NoExists, NotExistMediaInfo};
use mp_download::records::build_media_key;
use mp_download::submission::identity::ConvertedIdentity;
use mp_download::submission::{DownloadContext, TorrentInfo};
use mp_interaction::access::{Access, Outcome};
use mp_interaction::chain::{ChainParts, Incoming, MessageChain, PluginInput};
use mp_interaction::commands::{
    CommandActions, CommandParts, Commands, DownloadingTask, RestartNotice,
};
use mp_interaction::context::{ChatChannel, Context};
use mp_interaction::gateway::Gateway;
use mp_interaction::list::ListInteraction;
use mp_interaction::media::{
    DownloadDir, DownloadRequest, Found, MediaActions, MediaInteraction, Member, SubscribeRequest,
};
use mp_interaction::site::{LoginResult, SiteActions, SiteItem, SiteLogin, Sites};
use mp_interaction::subscribe::{SubscribeActions, SubscribeItem, Subscribes};
use mp_interaction::transfer::{RedoIdentity, TransferActions, TransferInteraction};
use mp_message::Message;
use mp_message::message::Cards;
use mp_message::receive::InFlight;
use mp_message::typing::Typing;
use mp_meta::{MetaInfo, ParseOptions, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_runtime::clock::Clock;
use mp_runtime::event::{BoxFuture, EventBus, EventHandler, EventType};
use serde_json::{Map, Value, json};

type Failure<T> = Result<T, String>;

/// 每次取时间前进一秒，会话的先后顺序固定。
#[derive(Default)]
struct TickClock(Mutex<i64>);

impl Clock for TickClock {
    fn now(&self) -> Timestamp {
        let mut tick = self.0.lock().unwrap();
        *tick += 1;
        "2026-03-05T00:00:00Z".parse::<Timestamp>().unwrap() + SignedDuration::from_secs(*tick)
    }
}

/// 可变状态与输出记录。
pub struct World {
    /// 场景数据。
    pub data: Value,
    pub member: Mutex<Value>,
    pub log: Mutex<Vec<Value>>,
    active: Mutex<HashMap<i64, bool>>,
    deleted: Mutex<Vec<i64>>,
}

fn guard<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap()
}

fn media_info(raw: &Value) -> MediaInfo {
    let mut raw = raw.as_object().unwrap().clone();
    for (name, source) in [("tmdb_id", "themoviedb"), ("douban_id", "douban")] {
        if let Some(id) = raw.get(name).filter(|id| !id.is_null()) {
            let id = mp_notify::py::py_str(id);
            raw.insert("media_source".into(), json!(source));
            raw.insert("media_id".into(), json!(id));
            break;
        }
    }
    MediaInfo::from_dict(&raw).unwrap()
}

fn identity(media: &MediaInfo) -> String {
    let (source, id) = media.identity().unwrap();
    format!("{source}:{id}")
}

fn meta(title: &str) -> MetaInfo {
    parse_metainfo(title, None, None, &ParseOptions::default())
}

fn missing_json(no_exists: &NoExists) -> Value {
    let media = no_exists.iter().map(|(key, seasons)| {
        let seasons = seasons.iter().map(|(season, info)| {
            let info = json!({"episodes": info.episodes, "total": info.total_episode, "start": info.start_episode});
            (season.to_string(), info)
        });
        (key.clone(), Value::Object(seasons.collect()))
    });
    Value::Object(media.collect())
}

/// 与导出脚本相同的消息投影：只留有值的字段。
fn dump(message: &Message) -> Map<String, Value> {
    let mut out = Map::from_iter([
        ("channel".to_owned(), json!(message.channel)),
        ("source".to_owned(), json!(message.source)),
        ("mtype".to_owned(), json!(message.mtype)),
        ("title".to_owned(), json!(message.title)),
        ("text".to_owned(), json!(message.text)),
        ("link".to_owned(), json!(message.link)),
        ("userid".to_owned(), message.userid.clone()),
        ("buttons".to_owned(), json!(message.buttons)),
        (
            "original_message_id".to_owned(),
            message.original_message_id.clone(),
        ),
        (
            "original_chat_id".to_owned(),
            json!(message.original_chat_id),
        ),
        (
            "private_delivery".to_owned(),
            json!(message.private_delivery),
        ),
        ("save_history".to_owned(), json!(message.save_history)),
    ]);
    out.retain(|_, value| !value.is_null() && *value != json!(false));
    match &message.cards {
        Some(Cards::Medias(cards)) => {
            let titles: Vec<_> = cards.iter().map(|card| &card.title_year).collect();
            out.insert("medias".into(), json!(titles));
        }
        Some(Cards::Torrents(cards)) => {
            let titles: Vec<_> = cards.iter().map(|card| &card.title).collect();
            out.insert("torrents".into(), json!(titles));
        }
        None => {}
    }
    out
}

impl World {
    pub fn push(&self, kind: &str, value: impl Into<Value>) {
        guard(&self.log).push(json!({kind: value.into()}));
    }

    fn call(&self, name: &str, mut value: Value) {
        value["name"] = json!(name);
        self.push("call", value);
    }

    fn list(&self, key: &str) -> Vec<Value> {
        self.data["world"][key]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn channel_member(&self) -> Option<ChannelMember> {
        let member = guard(&self.member);
        Some(ChannelMember {
            id: "m1".into(),
            notification_id: "n1".into(),
            channel: String::new(),
            sender_id: String::new(),
            display_name: String::new(),
            status: member["status"].as_str()?.to_owned(),
            role: "member".into(),
            scopes: Vec::new(),
            user_id: 1,
            user_identity: String::new(),
            linked_user_id: None,
            linked_username: None,
            created_at: 0.0,
            updated_at: 0.0,
            origin: "request".into(),
            reviewed_by: None,
        })
    }

    fn register(&self) {
        let mut member = guard(&self.member);
        if member.is_null() {
            *member = json!({"status": "pending", "admin": false});
        }
    }
}

impl Gateway for World {
    fn post(&self, message: Message) -> BoxFuture<'_, ()> {
        let version = message
            .title
            .as_deref()
            .unwrap_or_default()
            .starts_with("当前后端版本");
        if !version {
            self.push("post", dump(&message));
        }
        Box::pin(async {})
    }

    fn flush(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn edit<'a>(&'a self, _context: &'a Context, message: &'a Message) -> BoxFuture<'a, bool> {
        let mut out = Map::from_iter([
            ("channel".to_owned(), json!(message.channel)),
            ("source".to_owned(), json!(message.source)),
            ("message_id".to_owned(), message.original_message_id.clone()),
            ("chat_id".to_owned(), json!(message.original_chat_id)),
            ("title".to_owned(), json!(message.title)),
            ("text".to_owned(), json!(message.text)),
            ("buttons".to_owned(), json!(message.buttons)),
        ]);
        out.retain(|_, value| !value.is_null());
        self.push("edit", out);
        let edited = self.data["world"]["edit"].as_bool().unwrap_or(true);
        Box::pin(async move { edited })
    }

    fn record<'a>(&'a self, context: &'a Context, text: &'a str) -> BoxFuture<'a, ()> {
        let mut out = json!({"userid": context.username});
        if self.data["world"]["history"].as_bool().unwrap_or(true) {
            out["text"] = json!(text);
        } else {
            assert!(!text.contains("pass"), "{text}");
        }
        self.push("record", out);
        Box::pin(async {})
    }

    fn alert(&self, title: &str, message: &str) {
        self.push("alert", json!([title, message]));
    }

    fn processing(&self, _context: &Context) -> Option<Typing> {
        None
    }
}

fn denied<T>(text: &str) -> Outcome<T> {
    Err(AuthorizationError::Denied(text.into()))
}

impl Access for World {
    fn find<'a>(&'a self, _sender: &'a Context) -> BoxFuture<'a, Outcome<Option<ChannelMember>>> {
        Box::pin(async {
            if guard(&self.member)["disabled"] == json!(true) {
                return denied("通知渠道不存在或已停用");
            }
            Ok(self.channel_member())
        })
    }

    fn request<'a>(&'a self, sender: &'a Context) -> BoxFuture<'a, Outcome<ChannelMember>> {
        Box::pin(async move {
            self.find(sender).await?;
            self.call("request", json!({"username": sender.username}));
            self.register();
            Ok(self.channel_member().unwrap())
        })
    }

    fn bind<'a>(&'a self, _: &'a Context, code: &'a str) -> BoxFuture<'a, Outcome<ChannelMember>> {
        Box::pin(async move {
            if code == "throttled" {
                return Err(AuthorizationError::Throttled(30));
            }
            if code != "good-code" {
                let text = "关联码无效、已使用或已过期，请在 MoviePilot 中重新生成";
                return Err(AuthorizationError::Invalid(text.into()));
            }
            self.register();
            Ok(self.channel_member().unwrap())
        })
    }

    fn principal<'a>(&'a self, _: &'a ChannelMember) -> BoxFuture<'a, Outcome<Principal>> {
        Box::pin(async {
            let member = guard(&self.member).clone();
            if let Some(error) = member["error"].as_str() {
                return denied(error);
            }
            if member["status"] != "approved" {
                return denied("渠道成员尚未授权或已停用，请联系管理员");
            }
            Ok(Principal {
                member_id: "m1".into(),
                user: UserRecord {
                    id: 1,
                    name: "channel_m1".into(),
                    account_type: "channel".into(),
                    email: None,
                    hashed_password: None,
                    is_active: true,
                    is_superuser: member["admin"] == json!(true),
                    avatar: None,
                    is_otp: false,
                    otp_secret: None,
                    permissions: Some(member["permissions"].clone()),
                    settings: None,
                    notification_identity: "i".into(),
                },
            })
        })
    }

    fn is_admin<'a>(&'a self, _: &'a Context) -> BoxFuture<'a, Outcome<bool>> {
        let member = guard(&self.member).clone();
        let admin = member["status"] == "approved"
            && member["error"].is_null()
            && member["admin"] == json!(true);
        Box::pin(async move { Ok(admin) })
    }
}

fn request_json(request: &DownloadRequest) -> Value {
    json!({"channel": request.channel, "source": request.source, "userid": request.userid,
           "username": request.username, "save_path": request.save_path})
}

impl MediaActions for World {
    fn search_media<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Failure<Found>> {
        let known = self.data["world"]["meta"] != json!(false);
        let medias = self.list("medias").iter().map(media_info).collect();
        Box::pin(async move { Ok((known.then(|| meta(text)), medias)) })
    }

    fn missing<'a>(
        &'a self,
        _meta: &'a MetaInfo,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, Failure<(bool, NoExists)>> {
        let raw = &self.data["world"]["missing"];
        let seasons: indexmap::IndexMap<i64, NotExistMediaInfo> = raw["seasons"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(season, info)| {
                let season = season.parse().unwrap();
                let info = NotExistMediaInfo {
                    season: Some(season),
                    episodes: serde_json::from_value(info["episodes"].clone()).unwrap(),
                    total_episode: info["total"].as_i64(),
                    start_episode: info["start"].as_i64(),
                    ..NotExistMediaInfo::default()
                };
                (season, info)
            })
            .collect();
        let mut out = NoExists::new();
        if !seasons.is_empty() {
            let (source, id) = media.identity().unwrap();
            out.insert(build_media_key(Some(&source), Some(&id)), seasons);
        }
        let exists = raw["exists"] == json!(true);
        Box::pin(async move { Ok((exists, out)) })
    }

    fn recognize<'a>(&'a self, _: &'a MediaInfo) -> BoxFuture<'a, Option<MediaInfo>> {
        let raw = &self.data["world"]["recognize"];
        let found = (!raw.is_null()).then(|| media_info(raw));
        Box::pin(async { found })
    }

    fn search_resources<'a>(
        &'a self,
        media: &'a MediaInfo,
        no_exists: &'a NoExists,
    ) -> BoxFuture<'a, Failure<Vec<DownloadContext>>> {
        self.call(
            "search",
            json!({"media": identity(media), "no_exists": missing_json(no_exists)}),
        );
        let contexts = self
            .list("torrents")
            .iter()
            .map(|raw| {
                let torrent = TorrentInfo::from_dict(raw.as_object().unwrap());
                DownloadContext::new(meta(raw["title"].as_str().unwrap()), media.clone(), torrent)
            })
            .collect();
        Box::pin(async { Ok(contexts) })
    }

    fn convert<'a>(
        &'a self,
        _: &'a MetaInfo,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, Option<ConvertedIdentity>> {
        let raw = &self.data["world"]["convert"];
        let converted = (!raw.is_null()).then(|| {
            let mut meta = meta("示例剧");
            meta.begin_season = raw["season"].as_i64();
            ConvertedIdentity {
                meta,
                media: media_info(&raw["media"]),
                origin_media: media.to_dict(),
            }
        });
        Box::pin(async { converted })
    }

    fn download<'a>(
        &'a self,
        context: DownloadContext,
        request: &'a DownloadRequest,
    ) -> BoxFuture<'a, Failure<()>> {
        let mut call = request_json(request);
        call["title"] = json!(context.torrent.unwrap().title());
        call["media"] = json!(identity(&context.media.unwrap()));
        call["origin"] = json!(
            context
                .origin_media
                .as_ref()
                .map(|raw| identity(&MediaInfo::from_dict(raw).unwrap()))
        );
        self.call("download", call);
        Box::pin(async { Ok(()) })
    }

    fn batch_download<'a>(
        &'a self,
        contexts: Vec<DownloadContext>,
        no_exists: NoExists,
        request: &'a DownloadRequest,
    ) -> BoxFuture<'a, Failure<(Vec<DownloadContext>, NoExists)>> {
        let mut call = request_json(request);
        let torrents: Vec<Value> = contexts
            .iter()
            .map(|context| {
                json!([
                    context.torrent.as_ref().unwrap().title(),
                    identity(context.media.as_ref().unwrap()),
                    context.meta.as_ref().unwrap().begin_season
                ])
            })
            .collect();
        call["torrents"] = json!(torrents);
        call["no_exists"] = missing_json(&no_exists);
        self.call("batch", call);
        let raw = &self.data["world"]["batch"];
        let count = usize::try_from(raw["downloads"].as_u64().unwrap_or(0)).unwrap();
        let mut left = NoExists::new();
        if raw["left"] == json!(true) {
            left.insert(
                "x".into(),
                std::iter::once((1, NotExistMediaInfo::default())).collect(),
            );
        }
        let done = contexts.into_iter().take(count).collect();
        Box::pin(async { Ok((done, left)) })
    }

    fn subscribe(&self, request: SubscribeRequest) -> BoxFuture<'_, Failure<()>> {
        let (source, id) = request.media.identity().unwrap();
        let mut call = json!({
            "title": request.media.title(), "year": request.media.year().filter(|year| !year.is_null()).map_or(json!(""), Clone::clone),
            "mtype": request.media.media_type().map(mp_meta::MediaType::as_str), "media_source": source, "media_id": id,
            "season": request.season, "channel": request.channel, "source": request.source, "userid": request.userid,
            "username": request.username,
        });
        let fields = call.as_object_mut().unwrap();
        fields.extend(request.options);
        fields.retain(|_, value| !value.is_null());
        self.call("subscribe", call);
        Box::pin(async { Ok(()) })
    }

    fn download_dirs<'a>(
        &'a self,
        media: Option<&'a MediaInfo>,
    ) -> BoxFuture<'a, Failure<Vec<DownloadDir>>> {
        let title = media
            .and_then(|media| media.title())
            .and_then(Value::as_str);
        let dirs = self.data["resolved_dirs"][title.unwrap_or("none")].as_array();
        let dirs = dirs
            .into_iter()
            .flatten()
            .map(|dir| DownloadDir {
                name: dir["name"].as_str().unwrap_or_default().into(),
                save_path: dir["save_path"].as_str().map(str::to_owned),
            })
            .collect();
        Box::pin(async { Ok(dirs) })
    }

    fn bound_user<'a>(&'a self, _: ChatChannel, _: &'a str) -> BoxFuture<'a, Option<String>> {
        let user = self.data["world"]["bound"].as_str().map(str::to_owned);
        Box::pin(async { user })
    }

    fn parse_options(&self) -> Arc<ParseOptions> {
        Arc::default()
    }

    fn resource_url(&self) -> Option<String> {
        Some("http://mp/#/resource".into())
    }

    fn auto_download_user(&self) -> Option<String> {
        self.data["world"]["auto_user"].as_str().map(str::to_owned)
    }
}

impl SiteActions for World {
    fn list(&self) -> BoxFuture<'_, Failure<Vec<SiteItem>>> {
        let sites = self.list("sites");
        let items = sites
            .iter()
            .map(|raw| {
                let id = raw["id"].as_i64().unwrap();
                let active = guard(&self.active).get(&id).copied();
                SiteItem {
                    id,
                    name: raw["name"].as_str().unwrap().into(),
                    active: active.unwrap_or(raw["is_active"] == json!(true)),
                    has_cookie: raw["cookie"] != json!(""),
                    render: raw["render"] == json!(1),
                    domain: self.data["resolved_domains"][id.to_string()]
                        .as_str()
                        .unwrap()
                        .into(),
                }
            })
            .collect();
        Box::pin(async { Ok(items) })
    }

    fn set_active(&self, id: i64, active: bool) -> BoxFuture<'_, Failure<Option<String>>> {
        Box::pin(async move {
            let sites = SiteActions::list(self).await?;
            let found = sites.into_iter().find(|site| site.id == id);
            if found.is_some() {
                self.call("set_active", json!({"id": id, "active": active}));
                guard(&self.active).insert(id, active);
            }
            Ok(found.map(|site| site.name))
        })
    }

    fn update_cookie(
        &self,
        id: i64,
        login: SiteLogin,
    ) -> BoxFuture<'_, Failure<Option<LoginResult>>> {
        Box::pin(async move {
            let sites = SiteActions::list(self).await?;
            let Some(site) = sites.into_iter().find(|site| site.id == id) else {
                return Ok(None);
            };
            self.call(
                "cookie",
                json!({"id": id, "username": login.username, "password": login.password, "code": login.two_step_code}),
            );
            let error = (id == 2).then(|| "登录失败".to_owned());
            Ok(Some(LoginResult {
                name: site.name,
                error,
            }))
        })
    }
}

impl SubscribeActions for World {
    fn list(&self) -> BoxFuture<'_, Failure<Vec<SubscribeItem>>> {
        let deleted = guard(&self.deleted).clone();
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let items = self
            .list("subs")
            .iter()
            .map(|raw| SubscribeItem {
                id: raw["id"].as_i64().unwrap(),
                name: text(&raw["name"]).unwrap(),
                kind: text(&raw["type"]).unwrap(),
                year: text(&raw["year"]),
                season: raw["season"].as_i64(),
                total_episode: raw["total_episode"].as_i64(),
                lack_episode: raw["lack_episode"].as_i64(),
                state: text(&raw["state"]),
            })
            .filter(|item| !deleted.contains(&item.id))
            .collect();
        Box::pin(async { Ok(items) })
    }

    fn name(&self, id: i64) -> BoxFuture<'_, Failure<Option<String>>> {
        Box::pin(async move {
            let items = SubscribeActions::list(self).await?;
            Ok(items
                .into_iter()
                .find(|item| item.id == id)
                .map(|item| item.name))
        })
    }

    fn delete<'a>(&'a self, _: &'a Context, id: i64) -> BoxFuture<'a, Failure<bool>> {
        self.call("delete_subscribe", json!({"id": id}));
        guard(&self.deleted).push(id);
        Box::pin(async { Ok(true) })
    }

    fn search(&self, id: Option<i64>) -> BoxFuture<'_, Failure<()>> {
        self.call("search_subscribe", json!({"id": id}));
        Box::pin(async { Ok(()) })
    }

    fn refresh(&self) -> BoxFuture<'_, Failure<()>> {
        self.call("refresh_subscribes", json!({}));
        Box::pin(async { Ok(()) })
    }

    fn check(&self) -> BoxFuture<'_, Failure<()>> {
        self.call("check_subscribes", json!({}));
        Box::pin(async { Ok(()) })
    }
}

impl TransferActions for World {
    fn redo(
        &self,
        history_id: i64,
        identity: Option<RedoIdentity>,
    ) -> BoxFuture<'_, Failure<Option<String>>> {
        let identity = identity.map(|id| json!([id.source, id.media_id, id.kind.as_str()]));
        self.call("redo", json!({"id": history_id, "identity": identity}));
        let raw = &self.data["world"]["redo"];
        let text = raw[1].as_str().unwrap_or_default().to_owned();
        let result = if raw.is_null() || raw[0] == json!(true) {
            Ok(Some(text))
        } else {
            Err(text)
        };
        Box::pin(async { result })
    }

    fn enqueue(&self, history_id: i64) -> BoxFuture<'_, Failure<Option<(bool, String)>>> {
        let raw = &self.data["world"]["queue"];
        let result =
            (!raw.is_null()).then(|| (raw[0] == json!(true), raw[1].as_str().unwrap().to_owned()));
        if result.is_some() {
            self.call("enqueue", json!({"id": history_id}));
        }
        Box::pin(async { Ok(result) })
    }

    fn history_url(&self) -> Option<String> {
        Some("http://mp/#/history".into())
    }
}

impl CommandActions for World {
    fn run_job(&self, id: &'static str) -> BoxFuture<'_, ()> {
        self.call("job", json!({"id": id}));
        Box::pin(async {})
    }

    fn downloading(&self) -> BoxFuture<'_, Failure<Vec<DownloadingTask>>> {
        if self.data["world"]["broken"] == json!(true) {
            return Box::pin(async { Err("下载器连接失败".into()) });
        }
        let tasks = self
            .list("downloads")
            .iter()
            .map(|raw| DownloadingTask {
                title: raw["title"].as_str().map(str::to_owned),
                size: raw["size"].clone(),
                progress: raw["progress"].as_f64().unwrap_or(0.0),
            })
            .collect();
        Box::pin(async { Ok(tasks) })
    }

    fn downloading_url(&self) -> Option<String> {
        Some("http://mp/#/downloading".into())
    }

    fn clear_cache(&self) -> BoxFuture<'_, Failure<()>> {
        self.call("clear_cache", json!({}));
        Box::pin(async { Ok(()) })
    }

    fn can_restart(&self) -> Failure<()> {
        match self.data["world"]["cannot_restart"].as_str() {
            Some(reason) => Err(reason.to_owned()),
            None => Ok(()),
        }
    }

    fn restart(&self, notice: Option<RestartNotice>) -> BoxFuture<'_, Failure<()>> {
        let marker = notice.map(|notice| {
            json!({"channel": notice.channel, "userid": notice.userid, "source": notice.source})
        });
        self.call("restart", json!({"marker": marker}));
        let refused = self.data["world"]["refused"].as_str().map(str::to_owned);
        Box::pin(async { refused.map_or(Ok(()), Err) })
    }

    fn versions(&self) -> (String, String) {
        self.call("version", json!({}));
        ("v1".into(), "v2".into())
    }
}

struct NoPlugin;

impl PluginInput for NoPlugin {
    fn handle<'a>(&'a self, _: &'a Incoming) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
}

/// 装配好的消息链。
pub struct Stage {
    pub world: Arc<World>,
    pub chain: MessageChain,
    pub commands: Arc<Commands>,
    pub bus: EventBus,
    pub in_flight: InFlight,
}

impl Stage {
    pub fn new(data: &Value) -> Self {
        let world = Arc::new(World {
            data: data.clone(),
            member: Mutex::new(data["member"].clone()),
            log: Mutex::default(),
            active: Mutex::default(),
            deleted: Mutex::default(),
        });
        let clock = || Arc::new(TickClock::default()) as Arc<dyn Clock>;
        // 各会话表共用一个时钟，先后顺序才可比较。
        let clock = clock();
        let bus = EventBus::new();
        bus.start();
        for kind in [EventType::UserMessage, EventType::MessageAction] {
            let sink = Arc::clone(&world);
            let name = if kind == EventType::UserMessage {
                "UserMessage"
            } else {
                "MessageAction"
            };
            let handler = EventHandler::asynchronous(format!("test.{name}"), move |event| {
                let mut data = event.event_data.clone();
                data["type"] = json!(name);
                sink.push("event", data);
                Box::pin(async { Ok(()) })
            });
            bus.add_listener(kind, handler, None);
        }
        let in_flight = InFlight::default();
        let gateway = Arc::clone(&world) as Arc<dyn Gateway>;
        let list = |source| ListInteraction::new(Arc::clone(&gateway), source, Arc::clone(&clock));
        let subscribes = Subscribes {
            actions: Arc::clone(&world) as _,
            gateway: Arc::clone(&gateway),
        };
        let commands = Commands::new(CommandParts {
            gateway: Arc::clone(&gateway),
            access: Arc::clone(&world) as _,
            actions: Arc::clone(&world) as _,
            sites: list(Box::new(Sites(Arc::clone(&world) as _))),
            subscribes: list(Box::new(subscribes)),
            transfer: TransferInteraction::new(Arc::clone(&gateway), Arc::clone(&world) as _),
            bus: bus.clone(),
            in_flight: in_flight.clone(),
            plugins: None,
        });
        commands.listen();
        let plugins = data["world"]["plugins"] != json!(false);
        let chain = MessageChain::new(ChainParts {
            gateway: Arc::clone(&gateway),
            access: Arc::clone(&world) as _,
            commands: Arc::clone(&commands),
            media: MediaInteraction::new(gateway, Arc::clone(&world) as _, clock),
            bus: bus.clone(),
            plugins: plugins.then(|| Arc::new(NoPlugin) as _),
        });
        Self {
            world,
            chain,
            commands,
            bus,
            in_flight,
        }
    }

    /// 等事件与命令处理完，取走输出；会话编号换成 `<id>`，并更新 `session`。
    pub async fn output(&self, session: &mut String) -> Value {
        self.bus.drain(None, false).await;
        self.in_flight.settle().await;
        let items = std::mem::take(&mut *guard(&self.world.log));
        let text = Value::Array(items).to_string();
        let ids = regex::Regex::new("((?:media|sites|subscribes):)([0-9a-f]{12}):").unwrap();
        if let Some(found) = ids.captures_iter(&text).last() {
            found[2].clone_into(session);
        }
        serde_json::from_str(&ids.replace_all(&text, "${1}<id>:")).unwrap()
    }

    /// 发一条消息或点一次按钮。
    pub async fn send(&self, index: usize, step: &Value, session: &str) {
        let data = &self.world.data;
        let channel = ChatChannel::from_value(data["channel"].as_str().unwrap()).unwrap();
        let web = channel == ChatChannel::Web;
        let member = guard(&self.world.member).clone();
        let incoming = Incoming {
            context: Context {
                channel: Some(channel),
                source: data["source"].as_str().map(str::to_owned),
                userid: data["userid"].clone(),
                username: Some("艾丽丝".into()),
                message_id: json!(100 + index),
                chat_id: Some(
                    step["chat"]
                        .as_str()
                        .map_or_else(|| mp_notify::py::py_str(&data["userid"]), str::to_owned),
                ),
            },
            text: step["text"].as_str().unwrap_or_default().trim().to_owned(),
            callback: step["callback"]
                .as_str()
                .map(|data| data.replace("{id}", session)),
            reply_to: step["reply_to"].clone(),
            attachments: step["attachments"] == json!(true),
            web: (web && member["admin"] != json!(true)).then(|| Member {
                name: "艾丽丝".into(),
                permissions: member["permissions"].clone(),
            }),
        };
        self.chain.receive(incoming).await;
    }
}
