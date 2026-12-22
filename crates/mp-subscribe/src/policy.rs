//! 提交下载前的复核、剧集范围与来源编码（Python `app/chain/subscribe/policy.py`）。
//!
//! 搜索（#82）与刷新匹配（#81）准备好候选后调用 [`SubscribeChain::submit_candidates`]：以当前订阅复核候选，重新核对
//! 媒体库，按洗版优先级筛选，全集优先，再交给批量下载。按集优先级规则见 [`crate::priority`]。
//!
//! 与 Python 的差异：缺集未知时返回错误（[`MissingError::is_unknown`]），不当作没有缺集；提交时使用总集数修正后的
//! 订阅，Python 仍用修正前的快照。

use std::collections::BTreeSet;

use mp_core::pyjson::{DumpOptions, dumps};
use mp_download::batch::{BatchOptions, NoExists};
use mp_download::records::pending::{build_pending_target_key, pending_blocks_tv_seasons};
use mp_download::submission::context::record_media;
use mp_download::submission::{BoxFuture, DownloadContext, SubscriptionGovernance};
use mp_meta::{MediaType, MetaInfo};
use serde_json::{Map, Value, json};

use crate::chain::{DownloadBatch, SubscribeChain, SubscriptionDownloads};
use crate::error::SubscribeError;
use crate::metadata::{flag, same_target};
use crate::missing::{MissingError, NO_SEASON};
use crate::model::SubscriptionSnapshot;
use crate::priority::{
    annotate_subscription_download, build_full_pack_first_no_exists,
    get_pending_best_version_episodes, is_full_best_version_enabled, is_full_season_resource,
    prepare_best_version_tv_candidate, should_prefer_full_pack_for_episode_best_version,
};
use crate::repository;

/// 一次候选提交。
pub struct CandidateRequest<'a> {
    /// 准备候选时的订阅快照；身份或筛选条件与当前行不同时候选作废。
    pub subscribe: &'a SubscriptionSnapshot,
    /// 候选资源；没有种子信息的忽略。
    pub contexts: Vec<DownloadContext>,
    /// 准备候选时的缺集。
    pub no_exists: NoExists,
    /// 缺集字典使用的媒体键。
    pub media_key: &'a str,
    /// 是否允许暂停的订阅提交下载；只有用户显式补搜时为真。
    pub allow_paused: bool,
    /// 本批已就绪的目标（`movie`、`{季}:season`、`{季}:{集}`）；`None` 不限制。
    pub eligible_targets: Option<&'a BTreeSet<String>>,
    /// 订阅执行的取消、开始与逐条结果；其中 `prepare_submission` 由本模块接管，不会调用。
    pub observer: Option<&'a dyn SubscriptionGovernance>,
}

/// 候选提交的结果。
#[derive(Debug, Clone)]
pub struct CandidateOutcome {
    /// 已下载的资源。
    pub downloads: Vec<DownloadContext>,
    /// 剩余缺集。
    pub no_exists: NoExists,
    /// 计算剩余缺集所用的订阅快照，供 [`SubscribeChain::finish_subscribe_or_not`] 使用。
    pub subscribe: SubscriptionSnapshot,
}

/// 订阅的提交治理：冻结下载来源，其余转给执行方。
struct Governance<'a> {
    subscribe: &'a SubscriptionSnapshot,
    observer: Option<&'a dyn SubscriptionGovernance>,
}

impl SubscriptionGovernance for Governance<'_> {
    fn report(&self, context: &DownloadContext, decision: &str, reason: Option<&str>) {
        if let Some(observer) = self.observer {
            observer.report(context, decision, reason);
        }
    }

    fn cancelled(&self) -> bool {
        self.observer.is_some_and(SubscriptionGovernance::cancelled)
    }

    fn prepare_submission(&self, context: &mut DownloadContext) {
        annotate_subscription_download(self.subscribe, context);
    }

    fn authorize(&self) -> BoxFuture<'_, bool> {
        match self.observer {
            Some(observer) => observer.authorize(),
            None => Box::pin(async { true }),
        }
    }

    fn mark_started(&self) {
        if let Some(observer) = self.observer {
            observer.mark_started();
        }
    }
}

/// 搜索时实际查询的状态：订阅中与待定一起搜索（Python `get_states_for_search`）。
#[must_use]
pub fn states_for_search(state: &str) -> &str {
    if matches!(state, "R" | "P") {
        "R,P"
    } else {
        state
    }
}

/// 下载来源关键字 `Subscribe|{...}`（Python `get_subscribe_source_keyword`）。
#[must_use]
pub fn source_keyword(subscribe: &SubscriptionSnapshot) -> String {
    let keyword = json!({
        "id": subscribe.id,
        "name": subscribe.name,
        "year": subscribe.year,
        "type": subscribe.media_type,
        "season": subscribe.season,
        "episode_group": subscribe.episode_group,
        "media_source": subscribe.media_source,
        "media_id": subscribe.media_id,
    });
    let options = DumpOptions {
        ensure_ascii: false,
        ..DumpOptions::default()
    };
    format!("Subscribe|{}", dumps(&keyword, &options))
}

/// 解析下载来源关键字；不是订阅来源或内容无效时为 `None`（Python `parse_subscribe_source_keyword`）。
#[must_use]
pub fn parse_source_keyword(source: &str) -> Option<Map<String, Value>> {
    let keyword = source.strip_prefix("Subscribe|")?;
    match serde_json::from_str(keyword) {
        Ok(Value::Object(keyword)) => Some(keyword),
        Ok(_) => None,
        Err(error) => {
            tracing::error!("解析订阅来源关键字失败: {error}");
            None
        }
    }
}

/// 准备候选后，身份或筛选条件是否被改过（Python `__candidate_contract_changed`）。
#[must_use]
pub fn candidate_contract_changed(
    prepared: &SubscriptionSnapshot,
    current: &SubscriptionSnapshot,
) -> bool {
    let filters = |s: &SubscriptionSnapshot| {
        [
            &s.keyword,
            &s.include,
            &s.exclude,
            &s.quality,
            &s.resolution,
            &s.effect,
            &s.custom_words,
        ]
        .map(Clone::clone)
    };
    !same_target(prepared, current)
        || filters(prepared) != filters(current)
        || prepared.sites != current.sites
        || prepared.filter_groups != current.filter_groups
}

/// 种子是否覆盖仍需洗版的剧集；没有集号按合集处理（Python `_is_episode_range_covered`）。
#[must_use]
pub fn covers_pending_episodes(meta: &MetaInfo, subscribe: &SubscriptionSnapshot) -> bool {
    let episodes = meta.episode_list();
    let pending = get_pending_best_version_episodes(subscribe, None, None);
    episodes.is_empty()
        || pending.is_empty()
        || episodes.iter().any(|episode| pending.contains(episode))
}

fn pri_order(context: &DownloadContext) -> i64 {
    let torrent = context.torrent.as_ref();
    torrent
        .and_then(|torrent| torrent.get("pri_order")?.as_i64())
        .unwrap_or(0)
}

/// 按当前洗版方式与优先级重新筛选候选，并为分集洗版限定允许的集；非洗版订阅不筛选
/// （Python `__revalidate_download_contexts`）。
#[must_use]
pub fn revalidate_candidates(
    subscribe: &SubscriptionSnapshot,
    contexts: Vec<DownloadContext>,
) -> Vec<DownloadContext> {
    if !flag(subscribe.best_version) {
        return contexts;
    }
    let accept = |context: &mut DownloadContext| {
        let (Some(media), Some(meta)) = (&context.media, &context.meta) else {
            return false;
        };
        let priority = pri_order(context);
        if media.media_type() == Some(MediaType::Tv) {
            let whole_season = !is_full_best_version_enabled(subscribe)
                || is_full_season_resource(meta, subscribe);
            return whole_season
                && covers_pending_episodes(meta, subscribe)
                && prepare_best_version_tv_candidate(subscribe, context, priority);
        }
        let current = subscribe.current_priority.filter(|current| *current != 0);
        current.is_none_or(|current| priority > current)
    };
    contexts
        .into_iter()
        .filter_map(|mut context| accept(&mut context).then_some(context))
        .collect()
}

/// 就绪目标里的季号写法；没有季号的条目与 Python 一样写作 `None`。
fn season_label(season: i64) -> String {
    if season == NO_SEASON {
        "None".to_owned()
    } else {
        season.to_string()
    }
}

/// 只有部分集就绪时把整季缺失展开成集号，以便拆包；全部就绪或要求整季的保持原样（Python `_prepare_batch_missing`）。
#[must_use]
pub fn expand_partial_seasons(
    mut no_exists: NoExists,
    media_key: &str,
    targets: &BTreeSet<String>,
) -> NoExists {
    for (season, info) in no_exists.get_mut(media_key).into_iter().flatten() {
        let season = season_label(*season);
        let Some(total) = info.total_episode.filter(|total| *total != 0) else {
            continue;
        };
        if !info.episodes.is_empty()
            || info.require_complete_coverage
            || targets.contains(&format!("{season}:season"))
        {
            continue;
        }
        let start = info.start_episode.unwrap_or(1).max(1);
        let episodes: Vec<i64> = (start..=total).collect();
        if episodes
            .iter()
            .any(|episode| !targets.contains(&format!("{season}:{episode}")))
        {
            info.episodes = episodes;
        }
    }
    no_exists
}

/// 本批允许下载的集；就绪目标覆盖全部剩余缺集、含整季或为电影时不限制（Python `_ready_episodes`）。
#[must_use]
pub fn ready_episodes(
    no_exists: &NoExists,
    media_key: &str,
    targets: Option<&BTreeSet<String>>,
) -> Option<BTreeSet<i64>> {
    let targets = targets?;
    let movie_only = targets.len() == 1 && targets.contains("movie");
    if movie_only || targets.iter().any(|target| target.ends_with(":season")) {
        return None;
    }
    let allowed: BTreeSet<i64> = targets
        .iter()
        .filter_map(|target| target.split(':').nth(1)?.parse().ok())
        .collect();
    let covered = no_exists
        .get(media_key)
        .into_iter()
        .flatten()
        .flat_map(|(_, info)| &info.episodes)
        .all(|episode| allowed.contains(episode));
    (!covered).then_some(allowed)
}

/// 整季优先未成功时，把批量下载对候选的改动（按种子文件修正的集号等）带回原列表；Python 两轮使用同一批对象。
fn carry_back(contexts: &mut [DownloadContext], tried: Vec<DownloadContext>) {
    let mut used = BTreeSet::new();
    for context in tried {
        let position = contexts.iter().enumerate().position(|(index, original)| {
            !used.contains(&index) && original.torrent == context.torrent
        });
        if let Some(index) = position {
            used.insert(index);
            contexts[index] = context;
        }
    }
}

impl SubscribeChain {
    /// 复核候选并提交下载（Python `__download_best_version_with_full_pack_first`）。
    ///
    /// 订阅已删除、已暂停、身份或筛选条件已变化时放弃本批，返回空下载与原缺集。分集洗版与首次下载先尝试覆盖整季的
    /// 资源；整季资源已被下载器受理但未确认时不再按集下载。
    ///
    /// # Errors
    ///
    /// 缺集未知（调用方跳过本轮）、下载结算失败，或数据库错误。
    pub async fn submit_candidates(
        &self,
        request: CandidateRequest<'_>,
    ) -> Result<CandidateOutcome, MissingError> {
        let prepared = request.subscribe;
        let mut contexts = request.contexts;
        contexts.retain(|context| context.torrent.is_some());
        let abandoned = |no_exists| CandidateOutcome {
            downloads: Vec::new(),
            no_exists,
            subscribe: prepared.clone(),
        };
        let Some((meta, media)) = contexts
            .first()
            .and_then(|first| first.meta.clone().zip(first.media.clone()))
        else {
            return Ok(abandoned(request.no_exists));
        };
        let mut conn = self
            .service
            .pool()
            .acquire()
            .await
            .map_err(SubscribeError::from)?;
        let current = repository::get(&mut conn, prepared.id).await?;
        drop(conn);
        let Some(current) = current else {
            tracing::info!("订阅 {} 已删除，放弃本轮下载提交", prepared.id);
            return Ok(abandoned(request.no_exists));
        };
        // 只有显式补搜可为暂停订阅提交下载，自动搜索不能沿用入队时的状态
        if current.state == "S" && !request.allow_paused {
            tracing::info!("订阅 {} 已暂停，放弃本轮下载提交", current.name);
            return Ok(abandoned(request.no_exists));
        }
        if candidate_contract_changed(prepared, &current) {
            tracing::info!(
                "订阅 {} 的筛选或媒体身份已变化，放弃旧候选并等待下一轮",
                current.name
            );
            return Ok(abandoned(request.no_exists));
        }
        let checked = self
            .check_and_handle_existing_media(&current, &meta, &media, Some(request.media_key))
            .await?;
        let subscribe = checked.subscribe;
        let mut no_exists = checked.no_exists;
        if !checked.satisfied {
            contexts = revalidate_candidates(&subscribe, contexts);
        }
        if checked.satisfied || contexts.is_empty() {
            return Ok(CandidateOutcome {
                downloads: Vec::new(),
                no_exists,
                subscribe,
            });
        }
        let downloads = self
            .downloads
            .as_deref()
            .ok_or_else(|| SubscribeError::Download("没有接入下载链".into()))?;
        if let Some(targets) = request.eligible_targets {
            no_exists = expand_partial_seasons(no_exists, request.media_key, targets);
        }
        let batch = CandidateBatch {
            downloads,
            subscribe: &subscribe,
            media_key: request.media_key,
            allowed_episodes: ready_episodes(
                &no_exists,
                request.media_key,
                request.eligible_targets,
            ),
            options: BatchOptions {
                save_path: subscribe.save_path.clone(),
                source: Some(source_keyword(&subscribe)),
                username: subscribe.username.clone(),
                downloader: subscribe.downloader.clone(),
                custom_words: subscribe.custom_words.clone(),
                ..BatchOptions::default()
            },
            governance: Governance {
                subscribe: &subscribe,
                observer: request.observer,
            },
        };
        let (downloads, no_exists) = batch.run(contexts, no_exists).await?;
        Ok(CandidateOutcome {
            downloads,
            no_exists,
            subscribe,
        })
    }
}

/// 已复核的一批候选。
struct CandidateBatch<'a> {
    downloads: &'a dyn SubscriptionDownloads,
    subscribe: &'a SubscriptionSnapshot,
    media_key: &'a str,
    allowed_episodes: Option<BTreeSet<i64>>,
    options: BatchOptions,
    governance: Governance<'a>,
}

impl CandidateBatch<'_> {
    async fn run(
        &self,
        mut contexts: Vec<DownloadContext>,
        no_exists: NoExists,
    ) -> Result<(Vec<DownloadContext>, NoExists), SubscribeError> {
        let whole =
            build_full_pack_first_no_exists(self.subscribe, self.media_key, Some(&no_exists));
        if let Some(whole) = whole {
            let candidates = self.full_pack_candidates(&contexts);
            if !candidates.is_empty() {
                let name = &self.subscribe.name;
                tracing::info!(
                    "{name} 优先尝试全集资源，共匹配到 {} 个候选",
                    candidates.len()
                );
                let media = candidates.first().and_then(|c| c.media.clone());
                let outcome = self.download(candidates, whole).await?;
                if !outcome.downloaded.is_empty() {
                    let lefts = outcome.no_exists.unwrap_or_default();
                    return Ok((outcome.downloaded, lefts));
                }
                if self.season_is_pending(media.as_ref()).await {
                    tracing::warn!("{name} 全集资源已被下载器受理但暂未确认，不回退到按集下载");
                    return Ok((Vec::new(), no_exists));
                }
                tracing::info!("{name} 未下载到全集资源，回退到按集下载");
                carry_back(&mut contexts, outcome.contexts);
            }
        }
        let outcome = self.download(contexts, no_exists).await?;
        Ok((outcome.downloaded, outcome.no_exists.unwrap_or_default()))
    }

    async fn download(
        &self,
        contexts: Vec<DownloadContext>,
        no_exists: NoExists,
    ) -> Result<mp_download::batch::BatchOutcome, SubscribeError> {
        self.downloads
            .batch_download(DownloadBatch {
                contexts,
                no_exists,
                options: &self.options,
                governance: &self.governance,
                allowed_episodes: self.allowed_episodes.clone(),
            })
            .await
    }

    /// 覆盖整季、且优先级高于每个目标集的候选。
    fn full_pack_candidates(&self, contexts: &[DownloadContext]) -> Vec<DownloadContext> {
        let whole_season = |context: &&DownloadContext| {
            let tv = context
                .media
                .as_ref()
                .is_some_and(|media| media.media_type() == Some(MediaType::Tv));
            let meta = context.meta.as_ref();
            tv && meta.is_some_and(|meta| is_full_season_resource(meta, self.subscribe))
        };
        let mut rejected = 0;
        let mut accepted = Vec::new();
        for context in contexts.iter().filter(whole_season) {
            let priority = pri_order(context);
            let accept = should_prefer_full_pack_for_episode_best_version(self.subscribe, priority);
            tracing::info!(
                "{} 整包候选优先级判断：candidate_priority={priority}，decision={}",
                self.subscribe.name,
                if accept { "accept" } else { "reject" }
            );
            if accept {
                accepted.push(context.clone());
            } else {
                rejected += 1;
            }
        }
        if accepted.is_empty() && rejected > 0 {
            tracing::info!(
                "{} 全集候选优先级未高于全部目标集，回退到按集下载",
                self.subscribe.name
            );
        }
        accepted
    }

    /// 本季是否有待确认的提交（Python `_full_pack_target_is_pending`）。
    async fn season_is_pending(&self, media: Option<&mp_recognize::MediaInfo>) -> bool {
        let key = build_pending_target_key(media.map(record_media).as_ref());
        if key.is_empty() {
            return false;
        }
        let pending = self
            .downloads
            .list_pending(std::slice::from_ref(&key))
            .await;
        pending_blocks_tv_seasons(&pending, &key, &[self.subscribe.season.unwrap_or(1)])
    }
}
