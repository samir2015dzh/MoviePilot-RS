//! 订阅元数据检查（Python `app/chain/subscribe/metadata.py` 与 `refresh.py` 的 `check`、
//! `__refresh_total_episode_before_completion`，`app/application/subscription/facts.py`）。
//!
//! 逐条重新识别订阅，更新标题、年份、评分、图片、简介与电视剧总集数；识别源为 TMDB 时重试豆瓣、IMDb 订阅的
//! TMDB 身份转换。同一轮内身份、类型、季与剧集组相同的订阅共用一次识别结果。
//!
//! 与 Python 的差异：写入字段在行锁内由当前行推导。识别期间身份被改掉或已删除的订阅跳过本轮；总集数被改掉、
//! 或改为手动总集数时只更新其他元数据。Python 以开始时读到的快照覆盖写入，会撤销用户刚保存的修改。

use std::collections::HashMap;

use mp_download::batch::NoExists;
use mp_download::submission::context::{backdrop_image, poster_image};
use mp_media::text::py_str;
use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use mp_recognize::identity::{DOUBAN, TMDB, py_strip, resolve_explicit};
use mp_runtime::clock::format_local;
use serde_json::{Map, Value, json};

use crate::chain::{EpisodesRefresh, MediaRequest, SubscribeChain, season_episode_count, shown};
use crate::error::{SubscribeError, SubscribeResult};
use crate::meta::{build_subscribe_meta, resolve_subscribe_media_type};
use crate::model::{SubscriptionIdentity, SubscriptionSnapshot};
use crate::priority::{TV, prepare_subscribe_progress_fields, prepare_total_episode_change_fields};
use crate::repository::{self, SubscriptionFilter};
use crate::scope::subscription_log_scope;
use crate::service::{SubscriptionActor, UpdateOutcome};

/// 执行检查的宿主：停止标志与进度。
pub trait CheckHost: Send + Sync {
    /// 系统是否正在停止；为真时在下一条订阅前结束。
    fn stopped(&self) -> bool {
        false
    }

    /// 更新进度。
    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>) {
        let _ = (value, text, data);
    }
}

/// 不报告进度的宿主。
#[derive(Debug, Clone, Copy, Default)]
pub struct SilentHost;

impl CheckHost for SilentHost {}

/// 本轮事实的键：媒体来源、标识、类型、季与剧集组。
type FactKey = (String, String, String, Option<i64>, Option<String>);

/// 单轮新鲜媒体事实（Python `FreshFactLease`）：合并相同媒体的识别，包括识别不到的结果。
///
/// 只在一轮检查、搜索或匹配内使用，不跨轮保存。
#[derive(Debug, Default)]
pub struct FreshFacts(HashMap<FactKey, Option<MediaInfo>>);

/// 身份或类型缺失的订阅不与其他订阅共用识别结果。
fn fact_key(subscribe: &SubscriptionSnapshot) -> Option<FactKey> {
    let (source, media_id) = resolve_explicit(
        subscribe.media_source.as_deref(),
        subscribe.media_id.as_deref(),
    )?;
    let kind = subscribe.media_type.clone().filter(|t| !t.is_empty())?;
    Some((
        source,
        media_id,
        kind,
        subscribe.season,
        subscribe.episode_group.clone(),
    ))
}

pub(crate) fn flag(value: Option<i64>) -> bool {
    value.unwrap_or(0) != 0
}

/// 两份快照是否指向同一个订阅目标。
pub(crate) fn same_target(left: &SubscriptionSnapshot, right: &SubscriptionSnapshot) -> bool {
    let target = |s: &SubscriptionSnapshot| {
        (
            s.media_type.clone(),
            s.media_source.clone(),
            s.media_id.clone(),
            s.season,
            s.episode_group.clone(),
        )
    };
    target(left) == target(right)
}

/// 由识别结果得到的展示字段。
fn media_fields(media: &MediaInfo) -> Map<String, Value> {
    let of = |field: &str| media.get(field).cloned().unwrap_or(Value::Null);
    let year = media.year().filter(|year| !year.is_null()).map(py_str);
    let mut fields = Map::new();
    fields.insert("name".into(), of("title"));
    fields.insert("year".into(), Value::from(year));
    fields.insert("vote".into(), of("vote_average"));
    fields.insert("poster".into(), Value::from(poster_image(media)));
    fields.insert("backdrop".into(), Value::from(backdrop_image(media)));
    fields.insert("description".into(), of("overview"));
    fields
}

fn counts(total: usize, finished: usize) -> Map<String, Value> {
    let mut data = Map::new();
    data.insert("total".into(), json!(total));
    data.insert("finished".into(), json!(finished));
    data
}

fn percent(done: usize, total: usize) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    let ratio = done as f64 / total as f64;
    ratio * 100.0
}

impl SubscribeChain {
    /// 检查全部订阅（可限定媒体类型）的元数据；`reconcile_completion` 为真时用同一轮识别结果对账完成状态。
    ///
    /// # Errors
    ///
    /// 数据库错误、识别链出错，或更新后的身份与其他订阅冲突：整轮检查随之结束（与 Python 一致）。
    pub async fn check(
        &self,
        host: &dyn CheckHost,
        reconcile_completion: bool,
        mtype: Option<&str>,
    ) -> SubscribeResult<()> {
        // 先核对待确认提交，延迟出现在下载器的任务及时计入订阅
        self.completion.reconcile_pending().await?;
        let mut conn = self.service.pool().acquire().await?;
        let mut subscribes =
            repository::list(&mut conn, &SubscriptionFilter::default(), None, None).await?;
        drop(conn);
        subscribes.retain(|subscribe| !repository::is_music(subscribe));
        if let Some(mtype) = mtype {
            subscribes.retain(|subscribe| subscribe.media_type.as_deref() == Some(mtype));
        }
        let total = subscribes.len();
        let mut facts = FreshFacts::default();
        host.progress(
            0.0,
            &format!("开始更新订阅元数据，共 {total} 个订阅 ..."),
            Some(counts(total, 0)),
        );
        for (index, subscribe) in subscribes.into_iter().enumerate() {
            if host.stopped() {
                break;
            }
            let position = index + 1;
            let (id, name) = (subscribe.id, subscribe.name.clone());
            let mut data = counts(total, index);
            data.insert("current".into(), json!(id));
            host.progress(
                percent(index, total),
                &format!("正在更新订阅元数据（{position}/{total}）{name} ..."),
                Some(data),
            );
            let checked = async {
                tracing::info!("开始更新订阅元数据：{name} ...");
                let checked = self
                    .check_one(subscribe, &mut facts, reconcile_completion)
                    .await;
                match &checked {
                    Ok(Some(updated)) => tracing::info!("{} 订阅元数据更新完成", updated.name),
                    Err(SubscribeError::CompletionConflict(_)) => {
                        tracing::warn!("跳过失效订阅的元数据更新：id={id}，标题={name}");
                    }
                    _ => {}
                }
                checked
            };
            match Box::pin(subscription_log_scope(id, "refresh", None, checked)).await {
                Ok(Some(_)) => host.progress(
                    percent(position, total),
                    &format!("订阅元数据（{position}/{total}）更新完成"),
                    Some(counts(total, position)),
                ),
                Ok(None) | Err(SubscribeError::CompletionConflict(_)) => {}
                Err(error) => return Err(error),
            }
        }
        host.progress(100.0, "订阅元数据更新完成", None);
        Ok(())
    }

    /// 刷新一条订阅；名称或类型无效、识别不到媒体、期间被修改时跳过并返回 `None`。
    async fn check_one(
        &self,
        mut subscribe: SubscriptionSnapshot,
        facts: &mut FreshFacts,
        reconcile_completion: bool,
    ) -> SubscribeResult<Option<SubscriptionSnapshot>> {
        if py_strip(&subscribe.name).is_empty()
            || resolve_subscribe_media_type(subscribe.media_type.as_deref()).is_none()
        {
            tracing::warn!(
                "跳过无效订阅元数据刷新：id={}，标题={}，类型={}",
                subscribe.id,
                subscribe.name,
                subscribe.media_type.as_deref().unwrap_or("<空>")
            );
            return Ok(None);
        }
        let options = self.media.parse_options();
        let mut meta = build_subscribe_meta(&subscribe, &options)?;
        if let Some(converted) = self.retry_identity(&subscribe, &mut meta).await {
            meta = build_subscribe_meta(&converted, &options)?;
            subscribe = converted;
        }
        let Some(media) = self.fresh_media(&subscribe, &mut meta, facts).await? else {
            tracing::warn!(
                "未识别到媒体信息，标题：{}，媒体来源：{}，媒体 ID：{}",
                subscribe.name,
                shown(subscribe.media_source.as_deref()),
                shown(subscribe.media_id.as_deref())
            );
            return Ok(None);
        };
        let total = self.refreshed_total(&subscribe, &meta, &media).await;
        let old_total = subscribe.total_episode.unwrap_or(0);
        let (source, media_id) = media.identity().unzip();
        let mut fields = media_fields(&media);
        fields.insert("media_source".into(), Value::from(source));
        fields.insert("media_id".into(), Value::from(media_id));
        let updated = self
            .apply_update(&subscribe, "metadata_refresh", |current| {
                let total = total.filter(|_| {
                    current.total_episode == subscribe.total_episode
                        && !flag(current.manual_total_episode)
                });
                fields.insert("total_episode".into(), Value::from(current.total_episode));
                fields.insert("lack_episode".into(), Value::from(current.lack_episode));
                if let Some(total) = total {
                    fields.extend(prepare_total_episode_change_fields(
                        current, total, old_total,
                    ));
                } else if flag(current.best_version) {
                    let progress =
                        prepare_subscribe_progress_fields(current, Some(&NoExists::new()), None);
                    fields.extend(progress);
                }
                Some(fields)
            })
            .await?;
        let Some(updated) = updated else {
            return Ok(None);
        };
        // `P` 允许搜索与检查；新建与暂停的订阅不对账
        if reconcile_completion && matches!(updated.state.as_str(), "R" | "P") {
            self.completion.reconcile(&updated, &meta, &media).await?;
        }
        Ok(Some(updated))
    }

    /// 本轮的新鲜识别结果；识别不到时为 `None`。
    ///
    /// # Errors
    ///
    /// 识别链出错；错误不会记入 `facts`，下一条相同目标的订阅会重新识别。
    pub async fn fresh_media(
        &self,
        subscribe: &SubscriptionSnapshot,
        meta: &mut MetaInfo,
        facts: &mut FreshFacts,
    ) -> SubscribeResult<Option<MediaInfo>> {
        let key = fact_key(subscribe);
        if let Some(known) = key.as_ref().and_then(|key| facts.0.get(key)) {
            return Ok(known.clone());
        }
        let identity = resolve_explicit(
            subscribe.media_source.as_deref(),
            subscribe.media_id.as_deref(),
        );
        let request = MediaRequest {
            mtype: Some(meta.media_type),
            media_source: identity.as_ref().map(|(source, _)| source.as_str()),
            media_id: identity.as_ref().map(|(_, id)| id.as_str()),
            episode_group: subscribe.episode_group.as_deref(),
        };
        let media = self.recognize(Some(meta), request).await?;
        if let Some(key) = key {
            facts.0.insert(key, media.clone());
        }
        Ok(media)
    }

    /// 本季总集数需要更新时的新值；手动设置过总集数、没有该季信息或没有变化时为 `None`。
    async fn refreshed_total(
        &self,
        subscribe: &SubscriptionSnapshot,
        meta: &MetaInfo,
        media: &MediaInfo,
    ) -> Option<i64> {
        let current = season_episode_count(media, subscribe.season);
        if subscribe.media_type.as_deref() != Some(TV)
            || flag(subscribe.manual_total_episode)
            || current == 0
        {
            return None;
        }
        let total = self
            .refresh_total(subscribe, meta, media, None, "refresh", current)
            .await?;
        tracing::info!(
            "订阅 {} 总集数变化，更新总集数为{total} ...",
            subscribe.name
        );
        Some(total)
    }

    /// 发送总集数推算事件，回落时以已确认存在的集为下限；与订阅当前值相同或为 0 时返回 `None`。
    async fn refresh_total(
        &self,
        subscribe: &SubscriptionSnapshot,
        meta: &MetaInfo,
        media: &MediaInfo,
        media_key: Option<&str>,
        scene: &'static str,
        current: i64,
    ) -> Option<i64> {
        let refresh = EpisodesRefresh {
            season: subscribe.season,
            media,
            media_source: subscribe.media_source.as_deref(),
            media_id: subscribe.media_id.as_deref(),
            subscribe_id: Some(subscribe.id),
            scene,
        };
        let mut total = self.apply_episodes_refresh(current, refresh).await;
        let old_total = subscribe.total_episode.unwrap_or(0);
        if total != 0 && total < old_total {
            total = self
                .resolve_total_episode_decrease(subscribe, total, meta, media, media_key)
                .await;
        }
        (total != 0 && total != old_total).then_some(total)
    }

    /// 完成判断前按最新识别结果修正总集数，避免以旧总集数误判完成
    /// （Python `__refresh_total_episode_before_completion`）。
    ///
    /// 返回修正后的订阅；没有变化、非电视剧、没有季号或手动设置过总集数时返回原快照。
    ///
    /// # Errors
    ///
    /// 写入失败。
    pub async fn refresh_total_before_completion(
        &self,
        subscribe: SubscriptionSnapshot,
        meta: &MetaInfo,
        media: &MediaInfo,
        media_key: Option<&str>,
    ) -> SubscribeResult<SubscriptionSnapshot> {
        if subscribe.media_type.as_deref() != Some(TV)
            || flag(subscribe.manual_total_episode)
            || subscribe.season.is_none()
        {
            return Ok(subscribe);
        }
        let current = season_episode_count(media, subscribe.season);
        let Some(total) = self
            .refresh_total(&subscribe, meta, media, media_key, "precheck", current)
            .await
        else {
            return Ok(subscribe);
        };
        let now = format_local(self.service.now());
        let old_total = subscribe.total_episode.unwrap_or(0);
        let updated = self
            .apply_update(&subscribe, "episode_refresh", |current| {
                if current.total_episode != subscribe.total_episode
                    || flag(current.manual_total_episode)
                {
                    return None;
                }
                let mut fields = prepare_total_episode_change_fields(current, total, old_total);
                fields.insert("last_update".into(), Value::from(now));
                Some(fields)
            })
            .await?;
        let updated = updated.unwrap_or(subscribe);
        tracing::info!(
            "订阅 {} 第{}季 总集数更新为 {}，缺失集数更新为 {}",
            updated.name,
            shown(updated.season),
            shown(updated.total_episode),
            shown(updated.lack_episode)
        );
        Ok(updated)
    }

    /// 重试豆瓣、IMDb 订阅的 TMDB 身份转换；不适用、找不到对应条目或任何失败都沿用原订阅，下一轮再试。
    async fn retry_identity(
        &self,
        subscribe: &SubscriptionSnapshot,
        meta: &mut MetaInfo,
    ) -> Option<SubscriptionSnapshot> {
        let kind = Some(meta.media_type)
            .filter(|kind| matches!(kind, MediaType::Movie | MediaType::Tv))?;
        let (source, media_id) = resolve_explicit(
            subscribe.media_source.as_deref(),
            subscribe.media_id.as_deref(),
        )?;
        if !self.settings.tmdb_recognize_source || !matches!(source.as_str(), DOUBAN | "imdb") {
            return None;
        }
        let origin = format!("{source}:{media_id}");
        match self
            .convert_identity(subscribe, meta, kind, (source, media_id))
            .await
        {
            Ok(Some(updated)) => {
                tracing::info!(
                    "订阅身份巡检已将 {origin} 转换为 TMDB {}：{}",
                    updated.media_id.as_deref().unwrap_or_default(),
                    updated.name
                );
                Some(updated)
            }
            Ok(None) => {
                tracing::info!(
                    "订阅身份巡检未找到 TMDB 对应条目：{origin}，暂时沿用原身份：{}",
                    subscribe.name
                );
                None
            }
            Err(error) => {
                tracing::warn!(
                    "订阅身份巡检将 {origin} 转换为 TMDB 失败，暂时沿用原身份：{}，原因：{error}",
                    subscribe.name
                );
                None
            }
        }
    }

    async fn convert_identity(
        &self,
        subscribe: &SubscriptionSnapshot,
        meta: &mut MetaInfo,
        kind: MediaType,
        (media_source, media_id): (String, String),
    ) -> SubscribeResult<Option<SubscriptionSnapshot>> {
        let identity = SubscriptionIdentity {
            media_source,
            media_id,
            media_type: Some(kind.as_str().to_owned()),
            season: subscribe.season,
            episode_group: subscribe.episode_group.clone(),
        };
        let Some(projected) = self.project(&identity).await? else {
            return Ok(None);
        };
        let group = subscribe.episode_group.as_deref();
        let Some(converted) = self
            .recognize_projected(meta, Some(kind), &projected, group)
            .await?
        else {
            return Ok(None);
        };
        let mut fields = media_fields(&converted);
        fields.insert("media_source".into(), Value::from(TMDB));
        fields.insert("media_id".into(), Value::from(projected.media_id));
        let season = subscribe
            .season
            .or(projected.season.filter(|season| *season > 0));
        if season != subscribe.season {
            fields.insert("season".into(), Value::from(season));
        }
        let episodes = season_episode_count(&converted, season);
        if kind == MediaType::Tv && episodes != 0 {
            fields.insert("total_episode".into(), Value::from(episodes));
        }
        self.apply_update(subscribe, "identity_refresh", |_| Some(fields))
            .await
    }

    /// 在行锁内写入订阅链推导的字段；订阅已删除、目标身份已被改掉或 `build` 放弃时返回 `None`。
    async fn apply_update(
        &self,
        subscribe: &SubscriptionSnapshot,
        scene: &str,
        build: impl FnOnce(&SubscriptionSnapshot) -> Option<Map<String, Value>> + Send,
    ) -> SubscribeResult<Option<SubscriptionSnapshot>> {
        let actor = SubscriptionActor {
            name: "chain".to_owned(),
            is_superuser: true,
        };
        let outcome = self
            .service
            .update(subscribe.id, &actor, scene, |current| {
                if !same_target(current, subscribe) {
                    return Err(());
                }
                build(current).ok_or(())
            })
            .await?;
        if let UpdateOutcome::Updated(change) = outcome {
            return Ok(Some(change.snapshot));
        }
        tracing::info!("订阅 {} 在刷新期间已删除或修改，本轮跳过", subscribe.name);
        Ok(None)
    }
}
