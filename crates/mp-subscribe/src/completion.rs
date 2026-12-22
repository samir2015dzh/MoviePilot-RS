//! 订阅下载事实、待确认下载结算与完成判定（Python `app/chain/subscribe/completion.py` 与 `query.py` 的
//! `check_and_handle_existing_media`）。
//!
//! 搜索（#82）、刷新匹配（#81）、元数据检查与整理前核对共用同一套判定：
//!
//! - [`SubscribeChain::check_and_handle_existing_media`]：按媒体库、下载记录与优先级判断目标是否已齐，已齐即完成；
//! - [`SubscribeChain::finish_subscribe_or_not`]：记录本轮下载，更新进度，再判断是否完成；
//! - [`SubscribeChain::reconcile_pending_downloads`]：核对待确认下载并把确认的任务结算到订阅。
//!
//! # 与 Python 的有意差异
//!
//! 完成会删除订阅，因此“未知”不算完成：
//!
//! - 剩余缺集未知（媒体库查询失败、识别失败、媒体信息没有目标季、媒体类型或标识对不上）时，电视剧既不写进度也不完成。
//!   Python 在待确认结算遇到媒体库查询失败时把“未知”当作没有缺集，会直接完成订阅；媒体信息没有目标季、但其他季已入库
//!   时同样会完成。
//! - 完成在行锁内按当前行复核：判定期间目标、总集数、开始集、洗版方式被改，被设为暂停或待定，或下载记录被重置时放弃，
//!   留待下一轮。历史与完成事件取删除前的当前行，Python 取进度更新前的快照。
//! - 下载记录、优先级与进度在行锁内由当前行推导，期间被删除或换了目标的订阅不写入。Python 以旧快照覆盖。
//! - 待确认任务的媒体类型、目标季须与订阅一致才结算，Python 只比较来源与标识（TMDB 的电影与剧集编号会重叠）。
//! - 一条结算出错不影响同批其他任务，全部处理后返回首个错误；Python 立即中断，已从待确认表移除的任务不再结算。

use std::collections::BTreeSet;

use mp_download::batch::NoExists;
use mp_download::batch::selection::{update_no_exists_episodes, update_no_exists_seasons};
use mp_download::pending::{ConfirmedPendingDownload, PendingReconciliationResult};
use mp_download::submission::context::{media_title_year, message_image, poster_image};
use mp_download::submission::message::{
    CTYPE_SUBSCRIBE_COMPLETE, MTYPE_SUBSCRIBE, NotificationMessage, non_empty,
};
use mp_download::submission::{DownloadContext, NotificationContext};
use mp_meta::{MediaType, MetaInfo};
use mp_recognize::MediaInfo;
use mp_recognize::identity::resolve_explicit;
use mp_runtime::clock::format_local;
use mp_runtime::event::ChainEventType;
use mp_transfer::classification::effective_snapshot;
use mp_transfer::snapshot::{media_to_dict, meta_to_dict};
use serde_json::{Map, Value, json};

use crate::chain::{SubscribeChain, SubscriptionCompletion, shown};
use crate::error::{SubscribeError, SubscribeResult};
use crate::lookup::BoxFuture;
use crate::metadata::{flag, same_target};
use crate::missing::MissingError;
use crate::model::SubscriptionSnapshot;
use crate::priority::{
    MOVIE, TV, get_best_version_target_episodes, get_episode_priority, is_best_version_complete,
    is_full_best_version_enabled, priority_value, recorded_episodes, subscribe_media_key,
    subscribe_media_keys,
};
use crate::repository;
use crate::scope::subscription_log_scope;
use crate::service::{ClassificationSnapshot, CompletionFacts, SubscriptionActor, UpdateOutcome};

/// 一次完成判定的输入。
#[derive(Debug, Clone, Copy)]
pub struct CompletionCheck<'a> {
    /// 计算 `lefts` 时的订阅快照；写入前以当前行复核范围是否仍然一致。
    pub subscribe: &'a SubscriptionSnapshot,
    /// 识别元数据。
    pub meta: &'a MetaInfo,
    /// 媒体信息。
    pub media: &'a MediaInfo,
    /// 本轮下载的资源。
    pub downloads: &'a [DownloadContext],
    /// 扣除本轮下载后的缺集；`None` 表示未知。
    pub lefts: Option<&'a NoExists>,
    /// 目标已确认齐全，非洗版订阅直接完成。
    pub force: bool,
}

/// 现存媒体检查的结果。
#[derive(Debug, Clone)]
pub struct ExistingCheck {
    /// 目标是否已全部下载或入库。
    pub satisfied: bool,
    /// 缺集范围。
    pub no_exists: NoExists,
    /// 总集数修正后的订阅；后续完成判定以它为准。
    pub subscribe: SubscriptionSnapshot,
}

/// 判定范围是否一致：目标、集数范围与洗版方式都没有变化。
pub(crate) fn same_scope(left: &SubscriptionSnapshot, right: &SubscriptionSnapshot) -> bool {
    let scope = |s: &SubscriptionSnapshot| {
        (
            s.total_episode,
            s.start_episode,
            flag(s.manual_total_episode),
            flag(s.best_version),
            flag(s.best_version_full),
        )
    };
    same_target(left, right) && scope(left) == scope(right)
}

/// 订阅目标是否还有剩余：`Some(true)` 为没有剩余，`None` 为未知（没有结果，或结果里只有其他媒体）。
fn no_lefts(subscribe: &SubscriptionSnapshot, lefts: Option<&NoExists>) -> Option<bool> {
    let lefts = lefts?;
    if lefts.values().all(indexmap::IndexMap::is_empty) {
        return Some(true);
    }
    subscribe_media_keys(subscribe)
        .iter()
        .any(|key| lefts.get(key).is_some_and(|seasons| !seasons.is_empty()))
        .then_some(false)
}

/// 种子的资源优先级；非整数时为 `None`。
fn pri_order(context: &DownloadContext) -> Option<i64> {
    context.torrent.as_ref()?.get("pri_order")?.as_i64()
}

fn subscribe_identity(subscribe: &SubscriptionSnapshot) -> Option<(String, String)> {
    resolve_explicit(
        subscribe.media_source.as_deref(),
        subscribe.media_id.as_deref(),
    )
}

/// 一次下载覆盖的目标集（未按订阅范围裁剪）。
fn covered_by(subscribe: &SubscriptionSnapshot, context: &DownloadContext) -> Vec<i64> {
    let filled = |episodes: &Vec<i64>| !episodes.is_empty();
    let selected = context.selected_episodes.clone().filter(filled);
    let parsed = || context.meta.as_ref().map(MetaInfo::episode_list);
    selected
        .or_else(|| parsed().filter(filled))
        .or_else(|| {
            context
                .confirmed_full_coverage
                .then(|| get_best_version_target_episodes(subscribe, None))
        })
        .unwrap_or_default()
}

/// 本轮下载对应的订阅字段（Python `__record_subscribe_download_facts`）；没有覆盖目标集时为空。
fn download_facts(
    subscribe: &SubscriptionSnapshot,
    downloads: &[DownloadContext],
    now: &str,
) -> Map<String, Value> {
    let identity = subscribe_identity(subscribe);
    let targets: BTreeSet<i64> = get_best_version_target_episodes(subscribe, None)
        .into_iter()
        .collect();
    let is_tv = subscribe.media_type.as_deref() == Some(TV);
    let mut note = recorded_episodes(subscribe.note.as_ref());
    let mut known = get_episode_priority(subscribe, None);
    let mut fields = Map::new();
    let mut covered = false;
    for context in downloads {
        let Some(media) = context.media.as_ref().filter(|m| m.identity() == identity) else {
            continue;
        };
        if !is_tv {
            if subscribe.media_type.as_deref() == Some(MOVIE)
                && media.media_type() == Some(MediaType::Movie)
            {
                note.insert(1);
                covered = true;
            }
            continue;
        }
        if media.media_type() != Some(MediaType::Tv) {
            continue;
        }
        let mut episodes = covered_by(subscribe, context);
        episodes.retain(|episode| targets.contains(episode));
        if episodes.is_empty() {
            continue;
        }
        covered = true;
        let priority = pri_order(context);
        if let Some(priority) = priority
            && is_full_best_version_enabled(subscribe)
            && context.confirmed_full_coverage
            && priority > subscribe.current_priority.unwrap_or(0)
        {
            fields.insert("current_priority".into(), priority.into());
        }
        for episode in episodes {
            note.insert(episode);
            let key = episode.to_string();
            if let Some(priority) = priority
                && known.get(&key).is_none_or(|old| priority > *old)
            {
                known.insert(key, priority);
            }
        }
    }
    if covered {
        fields.insert("note".into(), json!(note));
        if is_tv {
            fields.insert("episode_priority".into(), priority_value(&known));
        }
        fields.insert("last_update".into(), now.into());
    }
    fields
}

/// 非电视剧下载后的 `note`（Python `__update_subscribe_note`）；没有内容时为空。
fn download_note(
    subscribe: &SubscriptionSnapshot,
    downloads: &[DownloadContext],
) -> Map<String, Value> {
    let identity = subscribe_identity(subscribe);
    let known = subscribe.note.as_ref().and_then(Value::as_array);
    let mut note = known.cloned().unwrap_or_default();
    for context in downloads {
        let (Some(meta), Some(media)) = (&context.meta, &context.media) else {
            continue;
        };
        if identity.is_none() || media.identity() != identity {
            continue;
        }
        let items = match media.media_type() {
            Some(MediaType::Tv) => meta.episode_list(),
            Some(MediaType::Movie) => vec![1],
            _ => Vec::new(),
        };
        for item in items {
            if !note.contains(&json!(item)) {
                note.push(json!(item));
            }
        }
    }
    if note.iter().all(Value::is_i64) {
        note.sort_unstable_by_key(Value::as_i64);
        note.dedup();
    }
    let mut fields = Map::new();
    if !note.is_empty() {
        fields.insert("note".into(), Value::Array(note));
    }
    fields
}

/// 待确认任务是否仍属于这条订阅。
fn pending_matches(
    subscribe: &SubscriptionSnapshot,
    media: &MediaInfo,
    item: &ConfirmedPendingDownload,
) -> bool {
    let kind = media.media_type().map(MediaType::as_str);
    if kind != subscribe.media_type.as_deref() {
        return false;
    }
    let seasons = item.record.covered_seasons();
    if let Some(season) = subscribe.season
        && !seasons.is_empty()
        && !seasons.contains(&season)
    {
        return false;
    }
    let same = match (subscribe_identity(subscribe), media.identity()) {
        (Some(own), Some(other)) => own == other,
        _ => {
            !subscribe.name.is_empty()
                && media.title().and_then(Value::as_str) == Some(subscribe.name.as_str())
        }
    };
    // 已有同等或更高优先级的电影版本时，不再用旧任务覆写
    let outdated = subscribe.media_type.as_deref() == Some(MOVIE)
        && flag(subscribe.best_version)
        && item.context.torrent.is_some()
        && subscribe.current_priority.unwrap_or(0) >= pri_order(&item.context).unwrap_or(0);
    same && !outdated
}

/// 当前行是否仍支持完成判定：`decided` 为计算缺集时的快照，`recorded` 为写入本轮下载后的快照。
fn still_complete(
    decided: &SubscriptionSnapshot,
    recorded: &SubscriptionSnapshot,
    row: &SubscriptionSnapshot,
) -> bool {
    let held = row.state != recorded.state && matches!(row.state.as_str(), "P" | "S");
    if held || !same_scope(decided, row) || row.activity_key != recorded.activity_key {
        return false;
    }
    if flag(row.best_version) {
        return is_best_version_complete(row, None);
    }
    recorded_episodes(recorded.note.as_ref()).is_subset(&recorded_episodes(row.note.as_ref()))
}

impl SubscribeChain {
    /// 在行锁内按当前行写入字段并返回写入后的快照；`build` 返回空时不写。订阅已删除或换了目标时为 `None`。
    pub(crate) async fn write_facts(
        &self,
        subscribe: &SubscriptionSnapshot,
        scene: &str,
        build: impl FnOnce(&SubscriptionSnapshot) -> Map<String, Value> + Send,
    ) -> SubscribeResult<Option<SubscriptionSnapshot>> {
        let actor = SubscriptionActor {
            name: "chain".to_owned(),
            is_superuser: true,
        };
        let outcome = self
            .service
            .update(subscribe.id, &actor, scene, |current| {
                if !same_target(current, subscribe) {
                    return Err(None);
                }
                let fields = build(current);
                if fields.is_empty() {
                    return Err(Some(Box::new(current.clone())));
                }
                Ok(fields)
            })
            .await?;
        Ok(match outcome {
            UpdateOutcome::Updated(change) => Some(change.snapshot),
            UpdateOutcome::Rejected(Some(current)) => Some(*current),
            UpdateOutcome::Rejected(None) | UpdateOutcome::Missing => {
                tracing::info!("订阅 {} 已删除或换了目标，不再写入", subscribe.name);
                None
            }
        })
    }

    /// 记录本轮下载；订阅已删除或换了目标时为 `None`。
    async fn record_downloads(
        &self,
        check: &CompletionCheck<'_>,
    ) -> SubscribeResult<Option<SubscriptionSnapshot>> {
        let CompletionCheck {
            subscribe,
            meta,
            media,
            downloads,
            ..
        } = *check;
        let now = format_local(self.service.now());
        if meta.media_type == MediaType::Tv {
            let build = |row: &SubscriptionSnapshot| download_facts(row, downloads, &now);
            let updated = self.write_facts(subscribe, "progress", build).await?;
            if let Some(updated) = &updated {
                tracing::info!(
                    "{} 订阅 {} 第 {} 季记录下载事实：note={}",
                    media_title_year(media),
                    updated.id,
                    shown(updated.season),
                    shown(updated.note.as_ref())
                );
            }
            return Ok(updated);
        }
        let build = |row: &SubscriptionSnapshot| download_note(row, downloads);
        let updated = self.write_facts(subscribe, "download_note", build).await?;
        let (Some(recorded), MediaType::Movie) = (&updated, meta.media_type) else {
            return Ok(updated);
        };
        // 电影本轮的资源优先级，作为后续洗版的起点
        let priority = downloads.iter().filter_map(pri_order).max();
        let Some(priority) = priority.filter(|_| recorded.media_type.as_deref() == Some(MOVIE))
        else {
            return Ok(updated);
        };
        let build = |_: &SubscriptionSnapshot| {
            let mut fields = Map::new();
            fields.insert("current_priority".into(), priority.into());
            fields.insert("last_update".into(), now.into());
            fields
        };
        let updated = self.write_facts(recorded, "movie_download", build).await?;
        if flag(subscribe.best_version) && priority != 100 {
            let title = media_title_year(media);
            tracing::info!("{title} 正在洗版，更新资源优先级为 {priority}");
        }
        Ok(updated)
    }

    /// 记录本轮下载、更新进度并判断是否完成；返回订阅是否已完成（Python `finish_subscribe_or_not`）。
    ///
    /// 非洗版电视剧没有剩余缺集、电影有下载、或 `force` 时完成；洗版以优先级为准，不看 `force`。电视剧的
    /// `lefts` 未知且没有 `force` 时只记录下载。
    ///
    /// # Errors
    ///
    /// 订阅已被其他流程完成或删除（[`SubscribeError::CompletionConflict`]）、数据库错误，或提交后的通知、
    /// 发布失败（完成已提交）。
    pub async fn finish_subscribe_or_not(
        &self,
        check: CompletionCheck<'_>,
    ) -> SubscribeResult<bool> {
        let id = check.subscribe.id;
        let work = self.evaluate_completion(check);
        Box::pin(subscription_log_scope(id, "completion", None, work)).await
    }

    async fn evaluate_completion(&self, check: CompletionCheck<'_>) -> SubscribeResult<bool> {
        let decided = check.subscribe;
        let title = media_title_year(check.media);
        let has_downloads = !check.downloads.is_empty();
        let is_tv = check.meta.media_type == MediaType::Tv;
        let recorded = if has_downloads {
            let Some(recorded) = self.record_downloads(&check).await? else {
                return Ok(false);
            };
            recorded
        } else {
            decided.clone()
        };
        let best_version = flag(decided.best_version);
        let no_lefts = no_lefts(decided, check.lefts);
        if is_tv {
            if !best_version && !check.force && no_lefts.is_none() {
                tracing::warn!("{title} 剩余缺集未知，本轮不更新进度、不判断完成");
                return Ok(false);
            }
            self.refresh_progress(decided, check.lefts, has_downloads, "download")
                .await?;
        }
        let complete = if best_version {
            is_best_version_complete(&recorded, None)
        } else {
            let movie = check.meta.media_type == MediaType::Movie;
            check.force || (is_tv && no_lefts == Some(true)) || (movie && has_downloads)
        };
        if complete {
            return self.finish_subscribe(&check, &recorded).await;
        }
        if !best_version {
            tracing::info!("{title} 未下载完整，继续订阅 ...");
        } else if !has_downloads {
            tracing::info!("{title} 继续洗版 ...");
        }
        Ok(false)
    }

    /// `SubscribeCompletionCheck` 是否否决本次完成。
    async fn completion_vetoed(
        &self,
        subscribe: &SubscriptionSnapshot,
        meta: &MetaInfo,
        media: &MediaInfo,
    ) -> bool {
        let kind = ChainEventType::SubscribeCompletionCheck;
        let Some(bus) = self.bus.as_ref().filter(|bus| bus.check(kind)) else {
            return false;
        };
        let data = json!({
            "subscribe": subscribe.to_dict(),
            "mediainfo": media_to_dict(media),
            "meta": meta_to_dict(meta),
            "cancel": false,
            "source": "未知来源",
            "reason": "",
        });
        let Some(event) = bus.send_event(kind, Some(data), None).await else {
            return false;
        };
        let data = &event.event_data;
        let vetoed = data["cancel"].as_bool() == Some(true);
        if vetoed {
            tracing::info!(
                "{} 完成被 [{}] 否决：{}",
                media_title_year(media),
                data["source"].as_str().unwrap_or_default(),
                data["reason"].as_str().unwrap_or_default()
            );
        }
        vetoed
    }

    /// 写历史、删除订阅并通知（Python `__finish_subscribe`）；待定的订阅与被否决的不完成。
    async fn finish_subscribe(
        &self,
        check: &CompletionCheck<'_>,
        recorded: &SubscriptionSnapshot,
    ) -> SubscribeResult<bool> {
        let CompletionCheck {
            subscribe: decided,
            meta,
            media,
            ..
        } = *check;
        if recorded.state == "P" || self.completion_vetoed(recorded, meta, media).await {
            return Ok(false);
        }
        let title = media_title_year(media);
        let action = if flag(decided.best_version) {
            "洗版"
        } else {
            "订阅"
        };
        let mut extra = Map::new();
        extra.insert("msgstr".into(), Value::from(action));
        extra.insert("username".into(), Value::from(recorded.username.as_deref()));
        let rendering = NotificationContext {
            meta: Some(meta.clone()),
            media: Some(media.clone()),
            torrent: None,
            extra,
        };
        let message = self.completion_message(recorded, media);
        let snapshot = self.messenger.snapshot(message, rendering).await;
        let classification = effective_snapshot(Some(media));
        let classification = ClassificationSnapshot {
            path: classification.path(),
            category_id: classification.category_id,
            rule_id: classification.rule_id,
            policy_revision: classification.policy_revision,
            source: classification.source,
        };
        let facts = CompletionFacts {
            media: &media_to_dict(media),
            notification: Some(&snapshot),
            classification: Some(&classification),
        };
        let completed = self
            .service
            .complete_current(
                decided.id,
                |row| still_complete(decided, recorded, row),
                &facts,
                || async {
                    self.messenger.post_snapshot(&snapshot).await;
                    Ok(())
                },
            )
            .await?;
        if completed {
            tracing::info!("{title} 完成{action}");
        } else {
            tracing::info!("{title} 的订阅在判定期间被修改，本轮不完成");
        }
        Ok(completed)
    }

    /// 完成通知；标题与正文由通知模板渲染。
    fn completion_message(
        &self,
        subscribe: &SubscriptionSnapshot,
        media: &MediaInfo,
    ) -> NotificationMessage {
        let link = if media.media_type() == Some(MediaType::Tv) {
            &self.settings.tv_url
        } else {
            &self.settings.movie_url
        };
        NotificationMessage {
            mtype: Some(MTYPE_SUBSCRIBE.to_owned()),
            ctype: Some(CTYPE_SUBSCRIBE_COMPLETE.to_owned()),
            image: Some(message_image(media)),
            poster: non_empty(poster_image(media)),
            link: link.clone(),
            username: subscribe.username.clone(),
            ..NotificationMessage::default()
        }
    }

    /// 按最新识别结果修正总集数，再判断目标是否已齐：已齐时清理待确认记录并完成，否则把缺集同步到进度
    /// （Python `check_and_handle_existing_media`）。
    ///
    /// # Errors
    ///
    /// 缺集未知（[`MissingError::is_unknown`]，调用方应跳过本轮，不能当作没有缺集），或完成失败。
    pub async fn check_and_handle_existing_media(
        &self,
        subscribe: &SubscriptionSnapshot,
        meta: &MetaInfo,
        media: &MediaInfo,
        media_key: Option<&str>,
    ) -> Result<ExistingCheck, MissingError> {
        let subscribe = self
            .refresh_total_before_completion(subscribe.clone(), meta, media, media_key)
            .await?;
        let (satisfied, no_exists) = self
            .resolve_confirmed_missing(&subscribe, meta, media, media_key)
            .await?;
        if satisfied {
            tracing::info!("{} 已全部下载", media_title_year(media));
            if let Some(downloads) = &self.downloads {
                downloads.clear_pending(media).await;
            }
            self.finish_subscribe_or_not(CompletionCheck {
                subscribe: &subscribe,
                meta,
                media,
                downloads: &[],
                lefts: None,
                force: true,
            })
            .await?;
        } else if subscribe.media_type.as_deref() == Some(TV)
            && !flag(subscribe.best_version)
            && !no_exists.is_empty()
        {
            // 手动下载不写 note，部分入库时也要同步进度
            self.refresh_progress(&subscribe, Some(&no_exists), false, "existing_media")
                .await?;
        }
        Ok(ExistingCheck {
            satisfied,
            no_exists,
            subscribe,
        })
    }

    /// 用已取得的新鲜媒体信息对账一条订阅是否完成；缺集未知时不完成（Python `reconcile_subscription_completion`）。
    ///
    /// # Errors
    ///
    /// 同 [`Self::finish_subscribe_or_not`]。
    pub async fn reconcile_subscription_completion(
        &self,
        subscribe: &SubscriptionSnapshot,
        meta: &MetaInfo,
        media: &MediaInfo,
    ) -> SubscribeResult<bool> {
        let key = subscribe_media_key(subscribe);
        match self
            .check_and_handle_existing_media(subscribe, meta, media, key.as_deref())
            .await
        {
            Ok(checked) => Ok(checked.satisfied),
            Err(MissingError::Subscribe(error)) => Err(error),
            Err(error) => {
                tracing::warn!(
                    "订阅 {} 缺集未知，本轮不对账完成状态：{error}",
                    subscribe.name
                );
                Ok(false)
            }
        }
    }

    /// 向下载器核对待确认的提交，并把确认的任务结算到所属订阅（Python `reconcile_pending_downloads`）。
    ///
    /// # Errors
    ///
    /// 核对或结算失败；已确认的任务仍会全部尝试结算。
    pub async fn reconcile_pending_downloads(
        &self,
        target_keys: Option<&[String]>,
        subscription_id: Option<i64>,
    ) -> SubscribeResult<PendingReconciliationResult> {
        let Some(downloads) = &self.downloads else {
            return Ok(PendingReconciliationResult::default());
        };
        let result = downloads
            .reconcile_pending(target_keys, subscription_id)
            .await?;
        self.settle_confirmed_pending_downloads(&result.confirmed)
            .await?;
        Ok(result)
    }

    /// 按确认的待确认任务更新订阅的下载记录、缺集与完成状态，返回结算的条数。
    ///
    /// # Errors
    ///
    /// 全部处理后返回首个错误；订阅已被其他流程完成的任务跳过，不算错误。
    pub async fn settle_confirmed_pending_downloads(
        &self,
        confirmed: &[ConfirmedPendingDownload],
    ) -> SubscribeResult<usize> {
        let mut settled = 0;
        let mut failure = None;
        for item in confirmed {
            match self.settle_confirmed(item).await {
                Ok(done) => settled += usize::from(done),
                Err(SubscribeError::CompletionConflict(id)) => {
                    tracing::info!("订阅 {id} 已由其他流程完成，跳过待确认任务结算");
                }
                Err(error) => {
                    tracing::error!(
                        "结算待确认任务失败：{} - {error}",
                        shown(item.record.torrent_name.as_deref())
                    );
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(settled), Err)
    }

    async fn settle_confirmed(&self, item: &ConfirmedPendingDownload) -> SubscribeResult<bool> {
        let (Some(id), Some(meta), Some(media)) = (
            item.record.subscription_id,
            &item.context.meta,
            &item.context.media,
        ) else {
            return Ok(false);
        };
        let mut conn = self.service.pool().acquire().await?;
        let current = repository::get(&mut conn, id).await?;
        drop(conn);
        let Some(subscribe) = current.filter(|row| pending_matches(row, media, item)) else {
            return Ok(false);
        };
        let lefts = self.pending_lefts(&subscribe, meta, media, item).await?;
        self.finish_subscribe_or_not(CompletionCheck {
            subscribe: &subscribe,
            meta,
            media,
            downloads: std::slice::from_ref(&item.context),
            lefts: lefts.as_ref(),
            force: false,
        })
        .await?;
        Ok(true)
    }

    /// 扣除确认任务后的剩余缺集；非电视剧或缺集未知时为 `None`。
    async fn pending_lefts(
        &self,
        subscribe: &SubscriptionSnapshot,
        meta: &MetaInfo,
        media: &MediaInfo,
        item: &ConfirmedPendingDownload,
    ) -> SubscribeResult<Option<NoExists>> {
        let Some(key) = subscribe_media_key(subscribe) else {
            return Ok(None);
        };
        if subscribe.media_type.as_deref() != Some(TV) {
            return Ok(None);
        }
        let mut missing = match self
            .resolve_confirmed_missing(subscribe, meta, media, Some(&key))
            .await
        {
            Ok((_, missing)) => missing,
            Err(MissingError::Subscribe(error)) => return Err(error),
            Err(error) => {
                tracing::warn!(
                    "核对待确认任务时无法确定订阅 {} 的缺集，暂不判断完成：{error}",
                    subscribe.name
                );
                return Ok(None);
            }
        };
        let Some(seasons) = missing.get(&key).filter(|seasons| !seasons.is_empty()) else {
            return Ok(Some(missing));
        };
        let listed: Vec<i64> = seasons.keys().copied().collect();
        let mut covered = item.record.covered_seasons();
        if covered.is_empty() {
            covered.clone_from(&listed);
        }
        let downloaded = item.record.episodes.as_deref().unwrap_or_default();
        if downloaded.is_empty() {
            update_no_exists_seasons(&mut missing, &key, &listed, &covered);
            return Ok(Some(missing));
        }
        let downloaded: BTreeSet<i64> = downloaded.iter().copied().collect();
        for season in covered {
            let info = missing.get(&key).and_then(|seasons| seasons.get(&season));
            if let Some(needed) = info.map(mp_download::batch::NotExistMediaInfo::needed_episodes) {
                update_no_exists_episodes(&mut missing, &key, season, &needed, &downloaded);
            }
        }
        Ok(Some(missing))
    }
}

impl SubscriptionCompletion for SubscribeChain {
    fn reconcile_pending(&self) -> BoxFuture<'_, SubscribeResult<()>> {
        Box::pin(async move {
            self.reconcile_pending_downloads(None, None).await?;
            Ok(())
        })
    }

    fn reconcile<'a>(
        &'a self,
        subscribe: &'a SubscriptionSnapshot,
        meta: &'a MetaInfo,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, SubscribeResult<bool>> {
        Box::pin(self.reconcile_subscription_completion(subscribe, meta, media))
    }
}
