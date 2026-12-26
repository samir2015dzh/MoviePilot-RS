//! 新增订阅（Python `app/chain/subscribe/create.py`、`notify.py` 的新增与失败通知部分）。
//!
//! 依次识别媒体（非 TMDB 身份在识别源为 TMDB 时换成 TMDB 整剧身份）、补齐电视剧季集、补图并套用默认订阅设置，
//! 查重后与通知、事件意图同事务写入，提交后发送通知与 `SubscribeAdded`，最后安排自动搜索。
//!
//! 二级分类：显式给出的 `media_category_id`、`media_category` 按活动分类策略解析为稳定引用；没有给出时不写入，
//! 由下载与整理按识别结果自动分类（与 Python 一致）。
//!
//! 与 Python 的差异：
//!
//! - 自动搜索经 [`NewSubscriptionSearch`](crate::chain::NewSubscriptionSearch) 端口写入搜索队列（#82）。

use mp_download::submission::NotificationContext;
use mp_download::submission::context::{message_image, poster_image};
use mp_download::submission::message::{
    CTYPE_SUBSCRIBE_ADDED, MTYPE_SUBSCRIBE, NotificationMessage, non_empty,
};
use mp_media::text::{py_str, truthy};
use mp_meta::{MediaType, MetaInfo, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_recognize::identity::{TMDB, resolve_explicit};
use mp_runtime::event::EventType;
use serde_json::{Map, Value, json};

use crate::activity::new_hex;
use crate::chain::{EpisodesRefresh, MediaRequest, SubscribeChain, season_episode_count, shown};
use crate::error::{SubscribeError, SubscribeResult};
use crate::lookup::IdentityLookup;
use crate::model::{SubscriptionIdentity, SubscriptionSnapshot};
use crate::repository::{self, SubscriptionFilter};
use crate::service::{CreateRequest, INCOMPLETE_IDENTITY, added_event_key};

/// 订阅默认设置的字段；值为假时取默认设置（两个洗版开关只在省略时取）。
const DEFAULT_FIELDS: [&str; 12] = [
    "quality",
    "resolution",
    "effect",
    "include",
    "exclude",
    "best_version",
    "best_version_full",
    "search_imdbid",
    "sites",
    "downloader",
    "save_path",
    "filter_groups",
];

/// 新增订阅的输入（Python `SubscribeChain.async_add` 的参数）。
#[derive(Debug, Clone, PartialEq)]
pub struct AddRequest {
    /// 标题。
    pub title: String,
    /// 年份；空串按省略处理。
    pub year: Option<String>,
    /// 限定的媒体类型。
    pub mtype: Option<MediaType>,
    /// 剧集组。
    pub episode_group: Option<String>,
    /// 季号；给出时按电视剧处理。
    pub season: Option<i64>,
    /// 消息渠道。
    pub channel: Option<String>,
    /// 消息来源。
    pub source: Option<String>,
    /// 接收反馈的渠道用户。
    pub userid: Value,
    /// 订阅归属的用户；空串跳过查重。
    pub username: Option<String>,
    /// 是否发送新增与失败通知。
    pub message: bool,
    /// 容忍新增失败：不发失败通知。
    pub exist_ok: bool,
    /// 媒体来源；与编号任一给出时必须成对有效。
    pub media_source: Option<String>,
    /// 来源原生标识。
    pub media_id: Option<String>,
    /// 其余订阅设置；`owner_scope` 为真时只在 `username` 名下查重。
    pub options: Map<String, Value>,
}

impl AddRequest {
    /// 以标题构造，其余取缺省值（发送通知、不容忍失败）。
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            year: None,
            mtype: None,
            episode_group: None,
            season: None,
            channel: None,
            source: None,
            userid: Value::Null,
            username: None,
            message: true,
            exist_ok: false,
            media_source: None,
            media_id: None,
            options: Map::new(),
        }
    }
}

/// 新增结果：订阅主键（没有新增或命中时为 `None`）与说明。
pub type AddOutcome = (Option<i64>, String);

/// 识别完成后的新增状态。
struct Prepared {
    request: AddRequest,
    meta: MetaInfo,
    media: MediaInfo,
}

/// 准备阶段拒绝新增的说明。
type Refusal = String;

fn has_seasons(media: &MediaInfo) -> bool {
    media
        .get("seasons")
        .and_then(Value::as_object)
        .is_some_and(|seasons| !seasons.is_empty())
}

fn title_year(media: &MediaInfo) -> String {
    py_str(&media.title_year())
}

/// 非 TMDB 来源的标题可能带季标记：标题只保留名称，没有指定季号时取标题里的季号。
fn clean_title(media: &mut MediaInfo, season: &mut Option<i64>, options: &mp_meta::ParseOptions) {
    if media.media_source() == Some(TMDB) {
        return;
    }
    let title = media.title().and_then(Value::as_str).unwrap_or_default();
    let parsed = parse_metainfo(title, None, None, options);
    media.set("title", Value::from(parsed.name()));
    if season.is_none() {
        *season = parsed.begin_season;
    }
}

/// 合并调用方设置与默认订阅设置（Python `__get_default_kwargs`）。
fn apply_defaults(options: &mut Map<String, Value>, defaults: &Value) {
    for field in DEFAULT_FIELDS {
        let given = options.get(field);
        let keep = if field.starts_with("best_version") {
            given.is_some_and(|value| !value.is_null())
        } else {
            truthy(given)
        };
        if !keep {
            let default = defaults.get(field).filter(|value| truthy(Some(value)));
            options.insert(field.to_owned(), default.cloned().unwrap_or(Value::Null));
        }
    }
    // 没提交搜索间隔时继承默认规则；显式的空值表示跟随系统设置。旧配置里的非法值不写入新订阅。
    if !options.contains_key("search_interval")
        && let Some(hours) = defaults
            .get("search_interval")
            .and_then(Value::as_i64)
            .filter(|hours| (1..=8760).contains(hours))
    {
        options.insert("search_interval".to_owned(), hours.into());
    }
}

impl SubscribeChain {
    /// 识别媒体信息并新增订阅；已有等价订阅时返回既有主键。
    ///
    /// # Errors
    ///
    /// 识别链出错、数据库错误，或提交后的事件发布失败（业务已提交，意图留待恢复）。识别不到媒体、缺少集数与
    /// 分类设置无效不算错误，以说明返回。
    pub async fn add(&self, request: AddRequest) -> SubscribeResult<AddOutcome> {
        tracing::info!("开始添加订阅，标题：{} ...", request.title);
        match Box::pin(self.prepare(request)).await? {
            Ok(prepared) => Box::pin(self.persist(prepared)).await,
            Err(refusal) => Ok((None, refusal)),
        }
    }

    /// 识别、补齐季集并套用默认设置，不写库。
    async fn prepare(&self, mut request: AddRequest) -> SubscribeResult<Result<Prepared, Refusal>> {
        let explicit = request.media_source.is_some() || request.media_id.is_some();
        let identity =
            resolve_explicit(request.media_source.as_deref(), request.media_id.as_deref());
        if explicit && identity.is_none() {
            return Ok(Err("媒体来源和媒体 ID 必须同时提供".to_owned()));
        }
        let mut meta = parse_metainfo(&request.title, None, None, &self.media.parse_options());
        if let Some(year) = request.year.as_ref().filter(|year| !year.is_empty()) {
            meta.year = Some(year.clone());
        }
        if let Some(mtype) = request.mtype {
            meta.media_type = mtype;
        }
        if let Some(season) = request.season {
            meta.media_type = MediaType::Tv;
            meta.begin_season = Some(season);
        }

        let Some(media) = self
            .recognize_target(&mut request, &mut meta, identity.as_ref())
            .await?
        else {
            tracing::warn!(
                "未识别到媒体信息，标题：{}，媒体来源：{}，媒体 ID：{}",
                request.title,
                shown(request.media_source.as_deref()),
                shown(request.media_id.as_deref())
            );
            return Ok(Err("未识别到媒体信息".to_owned()));
        };
        let mut media = match self.prepare_episodes(&mut request, media).await? {
            Ok(media) => media,
            Err(refusal) => return Ok(Err(refusal)),
        };

        self.media.obtain_images(&mut media).await;
        let (media_source, media_id) = media.identity().unzip();
        let options = &mut request.options;
        options.insert("media_source".into(), Value::from(media_source.clone()));
        options.insert("media_id".into(), Value::from(media_id.clone()));
        if let Some(mtype) = media.media_type() {
            let defaults = self.default_config(mtype).await?;
            apply_defaults(options, &defaults);
        }
        request.media_source = media_source;
        request.media_id = media_id;
        Ok(Ok(Prepared {
            request,
            meta,
            media,
        }))
    }

    /// 识别订阅目标；显式身份识别失败时不按标题换成另一个媒体。
    async fn recognize_target(
        &self,
        request: &mut AddRequest,
        meta: &mut MetaInfo,
        identity: Option<&(String, String)>,
    ) -> SubscribeResult<Option<MediaInfo>> {
        let group = request.episode_group.clone();
        let mut media = None;
        if let Some((source, media_id)) = identity {
            let query = MediaRequest {
                mtype: request.mtype,
                media_source: Some(source),
                media_id: Some(media_id),
                episode_group: group.as_deref(),
            };
            media = self.recognize(Some(meta), query).await?;
        }
        if let Some(media) = &mut media {
            clean_title(media, &mut request.season, &self.media.parse_options());
        }
        if media.is_none() && request.media_source.is_none() && request.media_id.is_none() {
            media = self
                .media
                .recognize_by_meta(meta, None, group.as_deref())
                .await
                .map_err(SubscribeError::Recognize)?;
        }
        match media {
            Some(media) => Ok(Some(self.convert_to_tmdb(request, meta, media).await?)),
            None => Ok(None),
        }
    }

    /// 识别源为 TMDB 时把其他来源的影视换成 TMDB；其他来源把每一季当成独立条目，直接订阅会产生同名的多部剧。
    async fn convert_to_tmdb(
        &self,
        request: &mut AddRequest,
        meta: &mut MetaInfo,
        media: MediaInfo,
    ) -> SubscribeResult<MediaInfo> {
        let mtype = media.media_type();
        let Some((media_source, media_id)) = media.identity().filter(|(source, _)| {
            source != TMDB
                && matches!(mtype, Some(MediaType::Movie | MediaType::Tv))
                && self.settings.tmdb_recognize_source
        }) else {
            return Ok(media);
        };
        let identity = SubscriptionIdentity {
            media_source,
            media_id,
            media_type: mtype.map(|kind| kind.as_str().to_owned()),
            season: request.season,
            episode_group: request.episode_group.clone(),
        };
        let origin = format!("{}:{}", identity.media_source, identity.media_id);
        let projected = self.project(&identity).await?;
        let converted = match &projected {
            Some(projected) => {
                let group = request.episode_group.as_deref();
                self.recognize_projected(meta, mtype, projected, group)
                    .await?
            }
            None => None,
        };
        let (Some(projected), Some(converted)) = (projected, converted) else {
            tracing::warn!(
                "未能将 {origin} 转换为 TMDB 身份，订阅沿用原身份：{}",
                title_year(&media)
            );
            return Ok(media);
        };
        if request.season.is_none() && converted.media_type() == Some(MediaType::Tv) {
            request.season = projected.season.filter(|season| *season > 0);
        }
        tracing::info!(
            "订阅身份已由 {origin} 转换为 TMDB {}：{}",
            projected.media_id,
            title_year(&converted)
        );
        Ok(converted)
    }

    /// 补齐电视剧的季号、总集数与缺失集数；电影清除季号。
    async fn prepare_episodes(
        &self,
        request: &mut AddRequest,
        mut media: MediaInfo,
    ) -> SubscribeResult<Result<MediaInfo, Refusal>> {
        if media.media_type() != Some(MediaType::Tv) {
            request.season = None;
            return Ok(Ok(media));
        }
        let season = *request.season.get_or_insert(1);
        if !truthy(request.options.get("total_episode")) {
            let group = request.episode_group.as_deref();
            if !has_seasons(&media) || group.is_some_and(|group| !group.is_empty()) {
                // 剧集组会改变季集划分，必须按该组重新识别
                let identity = media.identity();
                let query = MediaRequest {
                    mtype: media.media_type(),
                    media_source: identity.as_ref().map(|(source, _)| source.as_str()),
                    media_id: identity.as_ref().map(|(_, id)| id.as_str()),
                    episode_group: group,
                };
                match self.recognize(None, query).await? {
                    Some(found) => media = found,
                    None => return Ok(Err("未识别到媒体信息".to_owned())),
                }
                if !has_seasons(&media) {
                    tracing::error!("媒体信息中没有季集信息，标题：{}", request.title);
                    return Ok(Err("媒体信息中没有季集信息".to_owned()));
                }
            }
            let current = season_episode_count(&media, Some(season));
            let identity = media.identity();
            let refresh = EpisodesRefresh {
                season: Some(season),
                media: &media,
                media_source: identity.as_ref().map(|(source, _)| source.as_str()),
                media_id: identity.as_ref().map(|(_, id)| id.as_str()),
                subscribe_id: None,
                scene: "create",
            };
            let total = self.apply_episodes_refresh(current, refresh).await;
            if total == 0 {
                tracing::error!("未获取到总集数，标题：{}", request.title);
                return Ok(Err(format!("未获取到第 {season} 季的总集数")));
            }
            request
                .options
                .insert("total_episode".into(), Value::from(total));
        }
        if !truthy(request.options.get("lack_episode")) {
            let total = request.options.get("total_episode").cloned();
            request
                .options
                .insert("lack_episode".into(), total.unwrap_or(Value::Null));
        }
        Ok(Ok(media))
    }

    /// 媒体类型对应的默认订阅设置。
    async fn default_config(&self, mtype: MediaType) -> SubscribeResult<Value> {
        let key = match mtype {
            MediaType::Tv => "DefaultTvSubscribeConfig",
            MediaType::Movie => "DefaultMovieSubscribeConfig",
            _ => return Ok(Value::Null),
        };
        let text: Option<Option<String>> = sqlx::query_scalar(
            "SELECT value::text FROM systemconfig WHERE key = $1 ORDER BY id LIMIT 1",
        )
        .bind(key)
        .fetch_optional(self.service.pool())
        .await?;
        let value = text.flatten().map(|text| serde_json::from_str(&text));
        value
            .transpose()
            .map(Option::unwrap_or_default)
            .map_err(|error| SubscribeError::Json(format!("{key}: {error}")))
    }

    /// 其他来源中身份已确认等价的既有订阅。
    async fn find_equivalent(
        &self,
        request: &AddRequest,
        media: &MediaInfo,
    ) -> SubscribeResult<Option<SubscriptionSnapshot>> {
        if request.username.as_deref() == Some("") {
            return Ok(None);
        }
        let Some((media_source, media_id)) = media.identity() else {
            return Err(SubscribeError::Invalid("订阅创建缺少完整媒体身份".into()));
        };
        let identity = SubscriptionIdentity {
            media_source,
            media_id,
            media_type: media.media_type().map(|kind| kind.as_str().to_owned()),
            season: request.season,
            episode_group: media
                .get("episode_group")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        let mut conn = self.service.pool().acquire().await?;
        let records =
            repository::list(&mut conn, &SubscriptionFilter::default(), None, None).await?;
        drop(conn);
        let mut found = IdentityLookup::new(self.projector.clone())
            .find(&identity, &records, request.username.as_deref())
            .await;
        Ok((!found.is_empty()).then(|| found.swap_remove(0)))
    }

    /// 查重并写入；提交后发送通知与事件。
    async fn persist(&self, prepared: Prepared) -> SubscribeResult<AddOutcome> {
        let Prepared {
            mut request,
            meta,
            media,
        } = prepared;
        if let Some(existing) = self.find_equivalent(&request, &media).await? {
            return Ok((Some(existing.id), "订阅已存在".to_owned()));
        }
        let notification = if request.message {
            let mut extra = Map::new();
            extra.insert("username".into(), Value::from(request.username.as_deref()));
            let rendering = NotificationContext {
                meta: Some(meta.clone()),
                media: Some(media.clone()),
                torrent: None,
                extra,
            };
            let message = self.added_message(&request, &media);
            Some(self.messenger.snapshot(message, rendering).await)
        } else {
            None
        };
        let mut settings = Map::new();
        settings.insert("season".into(), Value::from(request.season));
        settings.insert("username".into(), Value::from(request.username.as_deref()));
        settings.append(&mut request.options);

        let occurrence = new_hex();
        let created = match self.service.translate(&media, settings) {
            Ok(None) => Ok((INCOMPLETE_IDENTITY.0, INCOMPLETE_IDENTITY.1)),
            Ok(Some(translated)) => {
                let added = Added {
                    chain: self,
                    request: &request,
                    media: &media,
                    notification: notification.as_ref(),
                    occurrence: &occurrence,
                };
                let create = CreateRequest {
                    identity: translated.identity,
                    patch: translated.patch,
                    username: translated.username,
                    notification: notification.clone(),
                    occurrence_id: Some(occurrence.clone()),
                    after_commit: Some(Box::new(move |id| Box::pin(added.publish(id)))),
                };
                self.service.create(create).await
            }
            Err(error) => Err(error),
        };
        let refusal = match created {
            Ok((0, message)) => message,
            Ok((id, message)) => return Ok((Some(id), message.to_owned())),
            Err(SubscribeError::Invalid(error)) => {
                tracing::error!("订阅分类设置无效：{error}");
                "订阅分类设置无效，请重新选择分类后重试"
            }
            Err(error) => return Err(error),
        };
        self.notify_failure(&request, &meta, &media, refusal).await;
        Ok((None, refusal.to_owned()))
    }

    /// 提交前冻结的新增通知，供即时发送与 Outbox 恢复共用。
    fn added_message(&self, request: &AddRequest, media: &MediaInfo) -> NotificationMessage {
        let link = if media.media_type() == Some(MediaType::Tv) {
            &self.settings.tv_url
        } else {
            &self.settings.movie_url
        };
        NotificationMessage {
            channel: request.channel.clone(),
            source: request.source.clone(),
            mtype: Some(MTYPE_SUBSCRIBE.to_owned()),
            ctype: Some(CTYPE_SUBSCRIBE_ADDED.to_owned()),
            image: Some(message_image(media)),
            poster: non_empty(poster_image(media)),
            link: link.clone(),
            userid: request.userid.clone(),
            username: request.username.clone(),
            ..NotificationMessage::default()
        }
    }

    /// 记录写入失败，并在需要时反馈给原用户。
    async fn notify_failure(
        &self,
        request: &AddRequest,
        meta: &MetaInfo,
        media: &MediaInfo,
        reason: &str,
    ) {
        let title = title_year(media);
        tracing::error!("{title} {reason}");
        if request.exist_ok || !request.message {
            return;
        }
        let message = NotificationMessage {
            channel: request.channel.clone(),
            source: request.source.clone(),
            mtype: Some(MTYPE_SUBSCRIBE.to_owned()),
            title: Some(format!("{title} {} 添加订阅失败！", meta.season())),
            text: Some(reason.to_owned()),
            image: Some(message_image(media)),
            poster: non_empty(poster_image(media)),
            userid: request.userid.clone(),
            ..NotificationMessage::default()
        };
        self.messenger.post_message(message).await;
    }
}

/// 提交后需要的快照。
struct Added<'a> {
    chain: &'a SubscribeChain,
    request: &'a AddRequest,
    media: &'a MediaInfo,
    notification: Option<&'a Map<String, Value>>,
    occurrence: &'a str,
}

impl Added<'_> {
    /// 提交后依次发送通知、发布 `SubscribeAdded`、安排自动搜索（Python `__async_post_subscribe_added`）。
    async fn publish(self, subscribe_id: i64) -> Result<(), String> {
        if let Some(notification) = self.notification {
            self.chain.messenger.post_snapshot(notification).await;
        }
        let mut identity = Map::new();
        identity.insert(
            "media_source".into(),
            Value::from(self.request.media_source.as_deref()),
        );
        identity.insert(
            "media_id".into(),
            Value::from(self.request.media_id.as_deref()),
        );
        let payload = json!({
            "subscribe_id": subscribe_id,
            "idempotency_key": added_event_key(subscribe_id, &identity, self.occurrence),
            "username": self.request.username,
            "mediainfo": self.media.to_dict(),
        });
        if let Value::Object(payload) = payload {
            self.chain
                .service
                .publish_event(EventType::SubscribeAdded, &payload)?;
        }
        if let Err(error) = self.chain.new_search.queue(subscribe_id).await {
            tracing::warn!(
                "订阅已保存，但自动搜索暂时没有安排成功，系统会在下一次检查时重试：{error}"
            );
        }
        Ok(())
    }
}
