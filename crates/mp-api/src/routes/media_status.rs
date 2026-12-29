//! `POST /media/status`：批量查询入库与订阅状态（工单 #77）。
//!
//! 只读本地条目缓存与订阅；非 TMDB 条目未入库时另查已知的 TMDB 共享关系，不访问媒体服务器。

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use mp_auth::store::UserRecord;
use mp_download::existence::{ItemQuery, ItemRef, MediaServerItemCache};
use mp_meta::{MediaType, ParseOptions};
use mp_recognize::identity::TMDB;
use mp_recognize::{MappingKind, MediaMappingPort, MediaMappingQuery};
use mp_subscribe::model::SubscriptionIdentity;
use mp_subscribe::query::{SubscriptionQuery, View};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::query::expected_values;
use crate::registry::Ctx;
use crate::response::{self, ApiError, CollectionMode, ValidationIssue};
use crate::routes::download_submit::{Fields, finish, legacy_media_source, validate_identity};
use crate::routes::history::content_type;
use crate::routes::transfer::MEDIA_TYPES;

/// 条数上限。
const STATUS_LIMIT: usize = 50;

/// 一个卡片的身份与匹配元数据（`MediaStatusQuery`）。
#[derive(Debug)]
struct StatusQuery {
    /// 成对的来源与编号
    identity: Option<(String, String)>,
    title: Option<String>,
    year: Option<String>,
    mtype: Option<String>,
    season: Option<i64>,
}

impl StatusQuery {
    fn parse(index: usize, value: &Value, issues: &mut Vec<ValidationIssue>) -> Option<Self> {
        let location = vec![json!("body"), json!(index)];
        let Some(object) = value.as_object() else {
            issues.push(ValidationIssue {
                location,
                message: "Input should be a valid dictionary or object to extract fields from"
                    .to_owned(),
                error_type: "model_attributes_type",
            });
            return None;
        };
        let before = issues.len();
        let mut fields = Fields {
            object,
            location: location.clone(),
            issues,
        };
        let source = fields.media_source("media_source", legacy_media_source(object));
        let media_id = fields.text("media_id");
        let [title, year] = ["title", "year"].map(|name| owned(&fields.text(name)));
        let mtype = match object.get("mtype") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let kind = value.as_str().filter(|kind| MEDIA_TYPES.contains(kind));
                if kind.is_none() {
                    let message = format!("Input should be {}", expected_values(MEDIA_TYPES));
                    fields.issue("mtype", message, "enum");
                }
                kind.map(str::to_owned)
            }
        };
        let season = fields.int("season", Value::Null).as_i64();
        if issues.len() > before {
            return None;
        }
        match validate_identity(object, &source, &media_id) {
            Ok(media_id) => Some(Self {
                identity: owned(&source).zip(owned(&media_id)),
                title,
                year,
                mtype,
                season,
            }),
            Err(message) => {
                issues.push(ValidationIssue {
                    location,
                    message: format!("Value error, {message}"),
                    error_type: "value_error",
                });
                None
            }
        }
    }

    /// 电影或电视剧。
    fn video_kind(&self) -> Option<MappingKind> {
        self.mtype
            .as_deref()
            .and_then(MediaType::from_zh)
            .and_then(MappingKind::from_media_type)
    }
}

fn owned(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn status_items(headers: &HeaderMap, body: &Bytes) -> Result<Vec<StatusQuery>, ApiError> {
    let issue = |message: String, error_type| {
        ApiError::validation(vec![ValidationIssue::new(&["body"], message, error_type)])
    };
    let value = response::json_body(body, content_type(headers))
        .map_err(|issue| ApiError::validation(vec![issue]))?;
    let Value::Array(items) = value else {
        return Err(issue(
            "Input should be a valid list".to_owned(),
            "list_type",
        ));
    };
    if items.len() > STATUS_LIMIT {
        return Err(issue(
            format!(
                "List should have at most {STATUS_LIMIT} items after validation, not {}",
                items.len()
            ),
            "too_long",
        ));
    }
    if items.is_empty() {
        return Err(issue(
            "List should have at least 1 item after validation, not 0".to_owned(),
            "too_short",
        ));
    }
    let mut issues = Vec::new();
    let items = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| StatusQuery::parse(index, item, &mut issues))
        .collect();
    finish(issues)?;
    Ok(items)
}

fn internal(error: impl std::fmt::Display) -> ApiError {
    ApiError::internal(&error)
}

/// 卡片标题里解析出的片名与季号。
struct Target {
    title: Option<String>,
    season: Option<i64>,
}

/// 一次批量状态查询共用的依赖；订阅查询在请求内缓存候选列表与身份投影。
struct StatusReader<'a> {
    library: MediaServerItemCache,
    subscriptions: SubscriptionQuery,
    port: Option<Arc<dyn MediaMappingPort>>,
    options: Arc<ParseOptions>,
    user: &'a UserRecord,
}

/// `POST /media/status`：按输入顺序逐项查询本地条目缓存与订阅，不访问媒体服务器。
pub(super) async fn status(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let items = status_items(&headers, &body)?;
    let service = state.auth()?;
    let mut reader = StatusReader {
        library: MediaServerItemCache::new(service.pool().clone()),
        subscriptions: state.subscription_query(&service),
        port: state.media_mapping(),
        options: state.recognizer(&service).parse_options(),
        user: ctx.user()?,
    };
    reader.subscriptions.preload().await.map_err(internal)?;
    let targets: Vec<Target> = items.iter().map(|item| reader.target(item)).collect();
    let library = reader.library_items(&items, &targets).await?;
    let mut results = Vec::with_capacity(items.len());
    for ((item, target), found) in items.iter().zip(&targets).zip(library) {
        results.push(reader.query(item, target, found).await?);
    }
    let mode = CollectionMode::Plain {
        page: None,
        count: None,
    };
    Ok(response::collection(&ctx.query, mode, results, None))
}

impl StatusReader<'_> {
    /// 普通用户只能看到自己的订阅。
    fn owned(&self, record: &View) -> bool {
        self.user.is_superuser
            || record
                .get("username")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty() && name == self.user.name)
    }

    /// 从标题解析出片名与季号；请求里的季号优先。
    fn target(&self, item: &StatusQuery) -> Target {
        let meta = item
            .title
            .as_deref()
            .filter(|title| !title.is_empty())
            .map(|title| mp_meta::parse_metainfo(title, None, None, &self.options));
        Target {
            title: meta.as_ref().map(mp_meta::MetaInfo::name),
            season: item
                .season
                .or_else(|| meta.as_ref().and_then(|meta| meta.begin_season)),
        }
    }

    async fn query(
        &mut self,
        item: &StatusQuery,
        target: &Target,
        found: Option<ItemRef>,
    ) -> Result<Value, ApiError> {
        let season = target.season;
        let in_season = |record: &View| {
            season.is_none_or(|season| record.get("season").and_then(Value::as_i64) == Some(season))
        };

        let mut accessible = Vec::new();
        if let Some((source, media_id)) = &item.identity {
            accessible = self
                .subscriptions
                .list_by_media_identity(source, media_id)
                .await
                .map_err(internal)?;
            accessible.retain(|record| {
                self.owned(record)
                    && (item.mtype.is_none()
                        || record.get("type").and_then(Value::as_str) == item.mtype.as_deref())
            });
        }
        let mut subscribed = accessible.iter().any(in_season);
        if let (false, Some((source, media_id)), Some(_)) =
            (subscribed, &item.identity, item.video_kind())
        {
            let identity = SubscriptionIdentity {
                media_source: source.clone(),
                media_id: media_id.clone(),
                media_type: item.mtype.clone(),
                season,
                episode_group: None,
            };
            let owner = (!self.user.is_superuser).then_some(self.user.name.as_str());
            accessible.extend(
                self.subscriptions
                    .list_by_projected_identity(&identity, owner)
                    .await
                    .map_err(internal)?,
            );
            subscribed = accessible.iter().any(in_season);
        }
        if let (false, Some(title), Some(kind)) = (
            subscribed,
            target.title.as_deref().filter(|title| !title.is_empty()),
            item.video_kind(),
        ) {
            let same_title = self
                .subscriptions
                .list_by_video_metadata(title, item.year.as_deref(), kind.media_type(), season)
                .await
                .map_err(internal)?;
            subscribed = same_title.iter().any(|record| self.owned(record));
        }
        Ok(json!({
            "item_id": found.as_ref().map(|found| &found.item_id),
            "server": found.as_ref().map(|found| &found.server),
            "subscribed": subscribed,
            "seasons": subscribed_seasons(&accessible),
        }))
    }

    /// 各卡片在本地条目缓存中的条目，与输入同序；没有命中的再按已知的 TMDB 关系查一次。
    async fn library_items(
        &self,
        items: &[StatusQuery],
        targets: &[Target],
    ) -> Result<Vec<Option<ItemRef>>, ApiError> {
        let query = |(item, target): (&StatusQuery, &Target)| {
            let (media_source, media_id) = item.identity.clone().unzip();
            ItemQuery {
                server: None,
                mtype: item.mtype.clone(),
                title: target.title.clone(),
                year: item.year.clone(),
                media_source,
                media_id,
                season: target.season,
            }
        };
        let queries: Vec<_> = items.iter().zip(targets).map(query).collect();
        let mut found = self.library.get_item_refs(&queries).await?;
        let (mut missed, mut mapped) = (Vec::new(), Vec::new());
        for (index, (item, target)) in items.iter().zip(targets).enumerate() {
            if found[index].is_none()
                && let Some(query) = self.mapped_item(item, target.season).await
            {
                missed.push(index);
                mapped.push(query);
            }
        }
        for (index, item) in missed
            .into_iter()
            .zip(self.library.get_item_refs(&mapped).await?)
        {
            found[index] = item;
        }
        Ok(found)
    }

    /// 原来源未入库时，用已知的 TMDB 关系再查一次；类型与季号以关系为准，目标季未知时沿用请求的季。
    /// 来源标题与年份不属于 TMDB 身份，不带入。
    async fn mapped_item(&self, item: &StatusQuery, season: Option<i64>) -> Option<ItemQuery> {
        let (source, media_id) = item.identity.as_ref()?;
        let kind = item.video_kind()?;
        let port = self.port.as_ref()?;
        let source_season = season.filter(|_| kind == MappingKind::Tv);
        let query = MediaMappingQuery::new(source, media_id, Some(kind), source_season)?;
        let mapping = port.query(&query).await?;
        Some(ItemQuery {
            mtype: Some(mapping.tmdb_kind().media_type().as_str().to_owned()),
            media_source: Some(TMDB.to_owned()),
            media_id: Some(mapping.tmdb_id().to_string()),
            season: mapping
                .tmdb_season()
                .or(season)
                .filter(|_| mapping.tmdb_kind() == MappingKind::Tv),
            ..ItemQuery::default()
        })
    }
}

/// 电视剧各季的订阅模式。
fn subscribed_seasons(records: &[View]) -> Value {
    let set = |record: &View, name: &str| record.get(name).is_some_and(mp_auth::lax::py_truthy);
    let mut seasons = Map::new();
    for record in records {
        if record.get("type").and_then(Value::as_str) != Some(MediaType::Tv.as_str()) {
            continue;
        }
        let Some(season) = record.get("season").and_then(Value::as_i64) else {
            continue;
        };
        let mode = if !set(record, "best_version") {
            "normal"
        } else if set(record, "best_version_full") {
            "best_version_full"
        } else {
            "best_version"
        };
        seasons.insert(season.to_string(), json!(mode));
    }
    Value::Object(seasons)
}
